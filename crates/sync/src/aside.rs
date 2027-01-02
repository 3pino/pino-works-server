//! The files which changes took off the share. What they held is known, but a program which had
//! one open may still write to it, and a stop may have left a change half done: each is looked at
//! again for a day, and what the index does not know is kept.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use pinohub_sync_protocol::{Author, Content, Via};
use server_kit::error::AppResult;

use crate::db::{self, Aside};
use crate::share::{self, Held, Stat};
use crate::{State, error, objects};

/// How long a file taken off the share stays.
const KEEP_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// The author of what was written to the share itself.
pub(crate) fn share_author() -> Author {
    Author {
        device: String::new(),
        device_id: String::new(),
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
    if let Some(temp) = root
        .as_deref()
        .map(|r| share::temp_path(r, &aside.path, &aside.id))
    {
        // a file which was not written to its end is nobody's content
        match fs::remove_file(share::part_path(&temp)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(error::io(e)),
            _ => {}
        }
        places.push(temp);
    }
    let expired = db::now_ms().saturating_sub(aside.at_ms)
        >= i64::try_from(KEEP_FOR.as_millis()).unwrap_or(0);
    let mut done = true;
    for place in places {
        let looks = match fs::symlink_metadata(&place) {
            Ok(meta) if meta.is_file() => Stat::of(&meta),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(error::io(e)),
            _ => continue,
        };
        // what it holds now, once the index has that
        let known = if aside.disk.as_deref() == Some(looks.signature.as_str()) {
            aside.hash.clone()
        } else {
            let found = share::hash_file(&place).map_err(error::io)?;
            if found != aside.hash && !holds(target.as_deref(), &found) {
                // Something which the index does not know. Where nothing took its place, it goes
                // back.
                if let Some(target) = &target {
                    match share::rename_no_replace(&place, target) {
                        Ok(()) => {
                            tracing::info!("sync: put back a file written to while replaced");
                            continue;
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => tracing::warn!("sync: cannot put a file back: {e}"),
                    }
                }
                // still being written: looked at again
                let Some((hash, stat)) = objects::store(&sync_dir, &place).map_err(error::io)?
                else {
                    done = false;
                    continue;
                };
                let content = Content {
                    hash,
                    size: stat.size,
                    executable: stat.executable,
                    mode: None,
                    modified_ms: stat.modified_ms,
                    edited_ms: None,
                };
                db::add_conflict(conn, &aside.folder, &aside.path, &content, &share_author())
                    .await?;
                tracing::info!("sync: kept a write to a replaced file as a conflict");
                content.hash
            } else {
                found
            }
        };
        if expired {
            fs::remove_file(&place).map_err(error::io)?;
        } else {
            db::saw_aside(conn, &aside.id, &known, &looks.signature).await?;
            done = false;
        }
    }
    Ok(done)
}

fn holds(target: Option<&Path>, hash: &str) -> bool {
    target.is_some_and(|t| share::hash_file(t).is_ok_and(|h| h == hash))
}
