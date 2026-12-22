//! First publication of an upload. SQLite records the intent with the message before the share
//! can see any bytes. A failed copy leaves the private body and the intent for another attempt.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use disnans_shared::ServerEvent;
use sqlx::SqliteConnection;

use crate::attachment_names::{key, name_key, portable, portable_numbered};
use crate::attachment_stage::{publish, regular, same_file, sync_dir};
use crate::error::{AppError, AppResult};
use crate::files;
use crate::state::AppState;

pub(crate) async fn queue_message(
    state: &AppState,
    conn: &mut SqliteConnection,
    message: &str,
) -> AppResult<Vec<String>> {
    if !state.config.shared_read_only {
        return Ok(Vec::new());
    }
    let candidates: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM files WHERE message_id = ? AND deleted_at IS NULL AND path IS NULL ORDER BY id",
    )
    .bind(message)
    .fetch_all(&mut *conn)
    .await?;
    if !candidates.is_empty() {
        crate::shared_storage::require_ready(&state.config).await?;
    }
    for id in &candidates {
        queue(conn, id, false).await?;
    }
    Ok(candidates)
}

/// Called inside the same transaction as the message or library entry, holding the write lock.
/// A requested REST path is exact; names from earlier chat uploads can be normalized on posting.
pub(crate) async fn queue(conn: &mut SqliteConnection, id: &str, exact: bool) -> AppResult<String> {
    if let Some(name) =
        sqlx::query_scalar("SELECT name FROM attachment_publication WHERE file_id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
    {
        return Ok(name);
    }
    let original: String = sqlx::query_scalar(
        "SELECT file_name FROM files WHERE id = ? AND deleted_at IS NULL AND path IS NULL
         AND (message_id IS NOT NULL OR library = 1)",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let others: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT file_name, path FROM files WHERE deleted_at IS NULL AND id <> ?")
            .bind(id)
            .fetch_all(&mut *conn)
            .await?;
    let mut taken = HashSet::new();
    for (name, mapped) in others {
        taken.insert(name_key(&name));
        if let Some(name) = mapped
            .as_deref()
            .and_then(|p| p.strip_prefix("attachments/"))
        {
            taken.insert(name_key(name));
        }
    }
    let base = portable(&original);
    let mut name = base.clone();
    if exact {
        if base != original {
            return Err(AppError::bad_request_with(
                "invalid_name",
                "この名前は使えません",
            ));
        }
        if taken.contains(&name_key(&name)) {
            return Err(crate::attachments::exists());
        }
    } else {
        let mut n = 2;
        while taken.contains(&name_key(&name)) {
            name = portable_numbered(&base, n);
            n += 1;
        }
    }
    crate::store::files::set_name(conn, id, &name).await?;
    sqlx::query("INSERT INTO attachment_publication (file_id, name) VALUES (?, ?)")
        .bind(id)
        .bind(&name)
        .execute(conn)
        .await?;
    Ok(name)
}

/// A failure here must not claim that an already committed post failed. Leave its source and
/// journal entry in place. The caller already holds the write lock.
pub(crate) async fn try_publish(state: &AppState, ids: &[String]) {
    for id in ids {
        if let Err(err) = finish(state, id).await {
            tracing::warn!(file = %id, "Attachment publication is pending: {err:?}");
        }
    }
}

/// Replay committed jobs. Do not run periodically against the read-only rehearsal.
pub async fn recover(state: &AppState) -> AppResult<()> {
    if !state.config.shared_read_only {
        return Err(crate::shared_storage::unavailable());
    }
    let _guard = state.write_lock().await;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT file_id FROM attachment_publication ORDER BY file_id")
            .fetch_all(&state.pool)
            .await?;
    let mut result = Ok(());
    for id in ids {
        if let Err(err) = finish(state, &id).await {
            tracing::warn!(file = %id, "Attachment publication is pending: {err:?}");
            if result.is_ok() {
                result = Err(err);
            }
        }
    }
    result
}

async fn finish(state: &AppState, id: &str) -> AppResult<()> {
    if !state.config.shared_read_only {
        return Err(crate::shared_storage::unavailable());
    }
    let io_guard = state.publication_io().await;
    #[derive(sqlx::FromRow)]
    struct Job {
        name: String,
        size: i64,
        file_name: String,
        path: Option<String>,
        public: bool,
    }
    let Some(job): Option<Job> = sqlx::query_as(
        "SELECT j.name, f.size, f.file_name, f.path,
                f.deleted_at IS NULL AND (f.message_id IS NOT NULL OR f.library = 1) AS public
         FROM attachment_publication j JOIN files f ON f.id = j.file_id WHERE j.file_id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?
    else {
        return Ok(());
    };
    let name = job.name;
    if name != job.file_name
        || job.path.is_some()
        || !job.public
        || portable(&name) != name
        || ulid::Ulid::from_string(id).is_err()
    {
        return Err(AppError::internal(
            "Attachment publication metadata does not match",
        ));
    }
    let size = u64::try_from(job.size).map_err(AppError::internal)?;
    crate::shared_storage::require_ready(&state.config).await?;
    let storage = state
        .config
        .shared_storage
        .clone()
        .ok_or_else(crate::shared_storage::unavailable)?;
    let source = files::file_path(&state.config, id);
    let dest_name = name.clone();
    let _io_guard = tokio::task::spawn_blocking(move || {
        copy_to_share(&storage, &source, &dest_name, size).map(|()| io_guard)
    })
    .await
    .map_err(AppError::internal)??;
    crate::shared_storage::require_ready(&state.config).await?;
    let path = crate::attachments::path_of(&name);
    let mut tx = state.pool.begin().await?;
    let changed =
        sqlx::query("UPDATE files SET path = ?, alias_key = ? WHERE id = ? AND path IS NULL")
            .bind(&path)
            .bind(key(&name))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    if changed.rows_affected() != 1 {
        return Err(AppError::internal("Attachment publication row changed"));
    }
    sqlx::query("DELETE FROM attachment_publication WHERE file_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    files::remove_stored(&state.config, &[id.to_owned()]).await;
    state.hub.broadcast(&ServerEvent::FilesChanged { path });
    Ok(())
}

fn copy_to_share(
    storage: &crate::shared_storage::SharedStorage,
    source: &Path,
    name: &str,
    size: u64,
) -> AppResult<()> {
    let pinned =
        PinnedDirectory::open(storage.dir()).map_err(|_| crate::shared_storage::unavailable())?;
    if !storage.check_marker(pinned.path()) {
        return Err(crate::shared_storage::unavailable());
    }
    let attachments = PinnedDirectory::open(&pinned.path().join("attachments"))
        .map_err(|_| crate::shared_storage::unavailable())?;
    let dest = attachments.path().join(name);
    copy_verified(source, pinned.path(), &dest, size).map_err(AppError::internal)?;
    Ok(())
}

fn copy_verified(source: &Path, work: &Path, dest: &Path, size: u64) -> io::Result<()> {
    if regular(source)?.len() != size {
        return Err(io::Error::other("Private attachment size does not match"));
    }
    match regular(dest) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            publish(work, dest, |out, tmp| {
                io::copy(&mut File::open(source)?, out)?;
                if !same_file(source, tmp, size)? {
                    return Err(io::Error::other("Attachment changed during publication"));
                }
                Ok(())
            })?;
        }
        Err(err) => return Err(err),
    }
    if !same_file(source, dest, size)? {
        return Err(io::Error::other(
            "Will not overwrite a different attachment",
        ));
    }
    sync_dir(
        dest.parent()
            .ok_or_else(|| io::Error::other("No attachment directory"))?,
    )?;
    sync_dir(work)
}

/// On the Linux server, pin the mount while copying and publishing. A lazy unmount cannot
/// redirect a rename to the directory under the mount. Recheck the configured path afterwards.
struct PinnedDirectory {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _dir: std::os::fd::OwnedFd,
}

impl PinnedDirectory {
    fn open(path: &Path) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Mode, OFlags, open};
            use std::os::fd::AsRawFd;
            let dir = open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(Self {
                path: PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())),
                _dir: dir,
            })
        }
        #[cfg(not(target_os = "linux"))]
        Ok(Self {
            path: crate::attachment_stage::checked_dir(path)?,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::attachments::{Naming, create};
    use crate::chat::{self, Actor, SendMessage};
    use crate::state::SharedState;
    use crate::store::{files as store, users};

    async fn prepare(root: &Path) -> (SharedState, PathBuf) {
        let data_dir = root.join("data");
        let share = root.join("share");
        fs::create_dir(&data_dir).unwrap();
        fs::create_dir_all(share.join("attachments")).unwrap();
        fs::create_dir(share.join(crate::trash::NAMESPACE)).unwrap();
        fs::write(share.join(crate::shared_storage::MARKER), "disk-test\n").unwrap();
        fs::write(data_dir.join(crate::attachment_stage::MANIFEST), "[]").unwrap();
        let config = crate::config::Config {
            data_dir,
            dev: true,
            image_max_edge: crate::image_proc::DEFAULT_MAX_EDGE,
            shared_storage: crate::shared_storage::SharedStorage::from_vars(
                Some(share.to_str().unwrap().into()),
                Some("disk-test".into()),
            )
            .unwrap(),
            shared_read_only: true,
        };
        let (_, state) = crate::build(config, None).await.unwrap();
        (state, share)
    }

    #[tokio::test]
    async fn post_is_the_boundary_and_publication_recovers_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, share) = prepare(tmp.path()).await;
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(synchronous, 2); // FULL
        let (user, _) = users::get_or_create(&state.pool, "alice@test", "Alice", None)
            .await
            .unwrap();
        let actor = Actor {
            user: &user,
            conn: None,
        };
        let upload = state.config.tmp_dir().join("upload");
        fs::write(&upload, b"abc").unwrap();
        let row = create(
            &state,
            &user.id,
            upload,
            "新規.txt",
            "text/plain".into(),
            Naming::Unique,
            false,
        )
        .await
        .unwrap();
        let private = files::file_path(&state.config, &row.id);
        let published = share.join("attachments/新規.txt");
        let marker = share.join(crate::shared_storage::MARKER);
        assert!(private.is_file());
        assert!(!published.exists());
        let post = || SendMessage {
            client_id: "1".into(),
            body: "upload".into(),
            attachment_ids: vec![row.id.clone()],
            reply_to: None,
            silent: true,
        };

        fs::remove_file(&marker).unwrap();
        let err = chat::send_message(&state, &actor, post())
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        let unposted = store::get(&state.pool, &row.id).await.unwrap().unwrap();
        assert!(unposted.message_id.is_none());
        fs::write(&marker, "disk-test\n").unwrap();
        // Same size, different bytes. The message commits, but the copy must stay pending.
        fs::write(&published, b"bad").unwrap();
        chat::send_message(&state, &actor, post()).await.unwrap();
        let stored = store::get(&state.pool, &row.id).await.unwrap().unwrap();
        let body: String = sqlx::query_scalar("SELECT body FROM messages WHERE id = ?")
            .bind(stored.message_id.unwrap())
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(crate::links::ids_in(&body), vec![row.id.clone()]);
        let listed = store::attachment_items(&state.pool).await.unwrap();
        assert!(listed.is_empty());
        assert!(recover(&state).await.is_err());
        let generation = tmp.path().join("generation");
        let err = crate::offline_backup::create_generation(
            &state.config.data_dir,
            &generation,
            state.config.shared_storage.clone(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("pending attachment publication"));
        assert!(!generation.exists());
        assert_eq!(fs::read(&private).unwrap(), b"abc");
        assert_eq!(fs::read(&published).unwrap(), b"bad");
        // Exact bytes already visible simulates a stop after the rename but before SQLite commit.
        fs::remove_file(&published).unwrap();
        {
            let _guard = state.write_lock().await;
            copy_to_share(
                state.config.shared_storage.as_ref().unwrap(),
                &private,
                "新規.txt",
                3,
            )
            .unwrap();
        }
        recover(&state).await.unwrap();
        recover(&state).await.unwrap();
        assert_eq!(files::read_path(&state, &row.id).await.unwrap(), published);
        assert_eq!(fs::read(&published).unwrap(), b"abc");
        assert!(!private.exists());
        let listed = store::attachment_items(&state.pool).await.unwrap();
        assert_eq!(listed[0].file_id, row.id);

        let local = state.config.tmp_dir().join("library");
        fs::write(&local, b"library").unwrap();
        let row = create(
            &state,
            &user.id,
            local,
            "note.txt",
            "text/plain".into(),
            Naming::Exact,
            true,
        )
        .await
        .unwrap();
        let location = files::read_path(&state, &row.id).await.unwrap();
        assert_eq!(location, share.join("attachments/note.txt"));
        assert_eq!(fs::read(location).unwrap(), b"library");
        assert!(!files::file_path(&state.config, &row.id).exists());
        state.pool.close().await;
    }
}
