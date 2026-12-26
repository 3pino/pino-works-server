//! The files which changes took off the share. What they held is known, but a program which had
//! one open may still write to it, and a stop may have left a change half done: each is looked at
//! once more before it is dropped, and what the index does not know is kept.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use pinohub_sync_protocol::{Author, Content, Via};
use server_kit::error::AppResult;

use crate::db::{self, Aside};
use crate::share::{self, Held};
use crate::{State, error, objects};

/// The author of what was written to the share itself.
pub(crate) fn share_author() -> Author {
    Author {
        device: String::new(),
        user: String::new(),
        via: Via::Share,
    }
}

/// Looks at the files put aside at least `older_than` ago.
pub(crate) async fn check(state: &State, older_than: Duration) -> AppResult<()> {
    let Some(held) = state.config.share.hold() else {
        return Ok(());
    };
    objects::prepare(&held.sync_dir()).map_err(error::io)?;
    let older_than = i64::try_from(older_than.as_millis()).unwrap_or(i64::MAX);
    let until = db::now_ms().saturating_sub(older_than);
    let found = db::asides(&mut *state.pool.acquire().await?, until).await?;
    for aside in found {
        // the locks first, then a connection: as everywhere, so that neither waits for the other
        let _folder = state.lock_folder(&aside.folder).await;
        let _share = state.config.share.lock.clone().lock_owned().await;
        if state.config.share.hold().is_none() {
            break;
        }
        let mut conn = state.pool.acquire().await?;
        match check_one(&mut conn, &held, &aside).await {
            Ok(true) => db::remove_aside(&mut conn, &aside.id).await?,
            Ok(false) => {}
            Err(e) => tracing::warn!("sync: cannot look at a file kept aside: {}", e.message),
        }
    }
    Ok(())
}

/// Whether nothing of it is left to look at.
async fn check_one(
    conn: &mut sqlx::SqliteConnection,
    held: &Held,
    aside: &Aside,
) -> AppResult<bool> {
    let sync_dir = held.sync_dir();
    let root = match db::folder(conn, &aside.folder).await? {
        Some(folder) => held.folder(&folder.path),
        None => None,
    };
    let target = root.as_deref().map(|r| share::join(r, &aside.path));
    // where a change left it: aside, or beside its target when the change did not finish
    let mut places = vec![objects::asides(&sync_dir).join(&aside.id)];
    places.extend(
        root.as_deref()
            .map(|r| share::temp_path(r, &aside.path, &aside.id)),
    );
    let mut done = true;
    for place in places {
        match fs::symlink_metadata(&place) {
            Ok(meta) if meta.is_file() => {}
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(error::io(e)),
            _ => continue,
        }
        let found = share::hash_file(&place).map_err(error::io)?;
        if found == aside.hash || holds(target.as_deref(), &found) {
            fs::remove_file(&place).map_err(error::io)?;
            continue;
        }
        // Something which the index does not know. Where nothing took its place, it goes back.
        if let Some(target) = &target {
            match share::rename_no_replace(&place, target) {
                Ok(()) => {
                    tracing::info!("sync: put back a file which was written to while replaced");
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => tracing::warn!("sync: cannot put a file back: {e}"),
            }
        }
        match objects::store(&sync_dir, &place).map_err(error::io)? {
            Some((hash, stat)) => {
                let content = Content {
                    hash,
                    size: stat.size,
                    executable: stat.executable,
                    modified_ms: stat.modified_ms,
                    edited_ms: None,
                };
                db::add_conflict(conn, &aside.folder, &aside.path, &content, &share_author())
                    .await?;
                fs::remove_file(&place).map_err(error::io)?;
                tracing::info!("sync: kept a write to a replaced file as a conflict");
            }
            // still being written
            None => done = false,
        }
    }
    Ok(done)
}

fn holds(target: Option<&Path>, hash: &str) -> bool {
    target.is_some_and(|t| share::hash_file(t).is_ok_and(|h| h == hash))
}
