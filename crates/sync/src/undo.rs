//! Undoing a large change of the share ("元に戻す"). Its paths are recorded before the first file
//! changes. Until the share is as the index says again, nothing of the folder is read into the
//! index ([`crate::scan`]); after a stop or a failure the undo goes on.

use std::collections::HashSet;

use pinohub_sync_protocol::api::code;
use pinohub_sync_protocol::path as names;
use pinohub_sync_protocol::{Content, EntryKind};
use server_kit::error::{AppError, AppResult};
use sqlx::SqliteConnection;

use crate::commit::Changing;
use crate::share::{self, Disk, Removal, Stat};
use crate::{State, blocking, db, error};

/// What the index says belongs at a path.
enum Wanted {
    File(Content),
    Dir,
    Nothing,
}

struct Item {
    path: String,
    /// What the file there held when the person chose.
    found: Option<String>,
    wanted: Wanted,
}

/// What concerns one path only does not stop the others. A path written to since the person chose
/// stays recorded; so does one which cannot be written, and the first such error is kept.
fn one(result: AppResult<()>, failure: &mut Option<AppError>) -> AppResult<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.code == code::STALE => Ok(false),
        Err(e) if e.status.is_server_error() && e.code != code::STORAGE_UNAVAILABLE => {
            failure.get_or_insert(e);
            Ok(false)
        }
        // the storage or the folder is gone
        Err(e) => Err(e),
    }
}

async fn items(conn: &mut SqliteConnection, folder: &str) -> AppResult<Vec<Item>> {
    let mut items = Vec::new();
    for (path, found) in db::undos(conn, folder).await? {
        let known = db::entry(conn, folder, &path).await?.map(|i| i.entry);
        let wanted = match known.map(|e| (e.kind, e.content)) {
            Some((EntryKind::File, Some(content))) => Wanted::File(content),
            Some((EntryKind::Dir, _)) => Wanted::Dir,
            _ => Wanted::Nothing,
        };
        items.push(Item {
            path,
            found,
            wanted,
        });
    }
    Ok(items)
}

/// Puts the share back as the index says at the recorded paths. Nothing is replaced but what the
/// person saw when they chose. True: all of it is back.
pub(crate) async fn run(
    changing: &mut Changing<'_>,
    conn: &mut SqliteConnection,
) -> AppResult<bool> {
    let folder = changing.folder.id.clone();
    let mut items = items(conn, &folder).await?;
    let mut failure = None;

    // files where the index has none
    for item in &items {
        if let Some(found) = &item.found
            && !matches!(item.wanted, Wanted::File(_))
            && matches!(look(changing, &item.path)?, Disk::File)
        {
            one(
                changing.take_added(conn, &item.path, found).await,
                &mut failure,
            )?;
        }
    }
    // folders where the index has none, the deepest first
    items.sort_by_key(|item| std::cmp::Reverse(names::depth(&item.path)));
    let mut kept: HashSet<String> = db::kept(conn, &folder).await?;
    for item in &items {
        if matches!(item.wanted, Wanted::Dir) || !matches!(look(changing, &item.path)?, Disk::Dir) {
            continue;
        }
        let root = changing.root()?;
        match share::remove_folder(&root, &item.path, &changing.excludes, &kept) {
            // one which holds files that are not synchronised stays
            Ok(Removal::Leftovers) if matches!(item.wanted, Wanted::Nothing) => {
                db::keep_folder(conn, &folder, &item.path).await?;
                kept.insert(item.path.clone());
            }
            Ok(_) => {}
            Err(e) => {
                one(Err(error::io(e)), &mut failure)?;
            }
        }
    }
    // folders which were deleted, parents first
    for item in items.iter().rev() {
        if matches!(item.wanted, Wanted::Dir)
            && matches!(look(changing, &item.path)?, Disk::Missing)
        {
            let root = changing.root()?;
            let made = share::make_dirs(&root, &item.path).map_err(error::io);
            one(made, &mut failure)?;
        }
    }
    // files which were changed or deleted
    for item in &items {
        let Wanted::File(content) = &item.wanted else {
            continue;
        };
        if !matches!(look(changing, &item.path)?, Disk::File | Disk::Missing) {
            continue;
        }
        let file = share::join(&changing.root()?, &item.path);
        let wanted = content.hash.clone();
        let there = blocking(move || {
            let meta = std::fs::symlink_metadata(&file).ok()?;
            let right = share::hash_file(&file).is_ok_and(|h| h == wanted);
            right.then(|| Stat::of(&meta))
        })
        .await?;
        let back = match there {
            Some(stat) => {
                db::seen(conn, &folder, &item.path, &stat, db::now_ms()).await?;
                true
            }
            None => one(
                changing
                    .put_back(conn, &item.path, content, item.found.clone())
                    .await,
                &mut failure,
            )?,
        };
        if back {
            db::remove_undo(conn, &folder, &item.path).await?;
        }
    }

    for item in &items {
        let done = match (&item.wanted, look(changing, &item.path)?) {
            (Wanted::Dir, Disk::Dir) => true,
            (Wanted::Nothing, Disk::Missing | Disk::Blocked) => true,
            (Wanted::Nothing, Disk::Dir) => kept.contains(&item.path),
            _ => false,
        };
        if done {
            db::remove_undo(conn, &folder, &item.path).await?;
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(db::undos(conn, &folder).await?.is_empty()),
    }
}

fn look(changing: &Changing<'_>, path: &str) -> AppResult<Disk> {
    share::look(&changing.root()?, path).map_err(error::io)
}

/// Goes on with an undo which did not finish; the caller holds the folder's lock. True: something
/// of it is still to be done.
pub(crate) async fn resume(state: &State, id: &str) -> AppResult<bool> {
    if db::undos(&mut *state.pool.acquire().await?, id)
        .await?
        .is_empty()
    {
        return Ok(false);
    }
    let done = async {
        let mut changing = Changing::held(state, id).await?;
        let _share = state.config.share.lock.clone().lock_owned().await;
        let mut conn = state.pool.acquire().await?;
        run(&mut changing, &mut conn).await
    };
    Ok(match done.await {
        Ok(done) => !done,
        Err(e) => {
            tracing::warn!("sync: an undo could not be finished: {}", e.message);
            true
        }
    })
}
