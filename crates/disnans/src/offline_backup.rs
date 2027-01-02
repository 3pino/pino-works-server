//! Copy one complete generation while both Disnans and SMB writers are stopped.

use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::path::Path;

use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::config::{APP_DATA_DIR, ATTACHMENTS_STORE, PUBLIC_DIR};
use crate::noreplace::rename_no_replace;
use crate::safe_fs::{checked_dir, regular, same_file, sync_dir};
use crate::shared_storage::SharedStorage;
use crate::webdav::names::{is_internal, valid_name};

type BackupError = Box<dyn std::error::Error + Send + Sync>;
/// `thumbs/` is left out: it is made again when asked, and one thumbnail made or removed while it is copied would
/// fail the whole backup
const FOLDERS: [&str; 3] = ["files", "avatars", "plugins"];

/// `output` must not exist. Its parent must be private and outside both source trees.
/// No automatic pruning or publication to the share is performed.
pub async fn create(data: &Path, output: &Path) -> Result<(), BackupError> {
    let storage = SharedStorage::from_vars(
        std::env::var("DISNANS_SHARED_DIR").ok(),
        std::env::var("DISNANS_SHARED_ID").ok(),
    )?
    .ok_or("Set DISNANS_SHARED_DIR and DISNANS_SHARED_ID")?;
    create_generation(data, output, storage).await
}

pub(crate) async fn create_generation(
    data: &Path,
    output: &Path,
    storage: SharedStorage,
) -> Result<(), BackupError> {
    let data = checked_dir(data)?;
    let share = checked_dir(storage.dir())?;
    let name = output.file_name().ok_or("Missing backup directory name")?;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = checked_dir(parent.unwrap_or(Path::new(".")))?;
    let output = parent.join(name);
    // The server keeps its own generations inside `data/backup/`, which no generation copies.
    let inside_backup = output.starts_with(data.join("backup"));
    // The data may live in the share's own folder for it, which no generation copies as share. A
    // local share is inside the data, which is copied folder by folder.
    let in_share = data.starts_with(share.join(APP_DATA_DIR));
    let local = share == data.join(crate::config::LOCAL_SHARE);
    if (overlaps(&data, &share) && !in_share && !local)
        || (overlaps(&output, &data) && !inside_backup)
        || (overlaps(&output, &share) && !(in_share && inside_backup))
    {
        return Err("Backup locations must be disjoint".into());
    }
    match fs::symlink_metadata(&output) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(_) => return Err("Backup output already exists".into()),
    }
    check_storage(&storage)?;
    checked_dir(&data.join("files"))?;
    for folder in [ATTACHMENTS_STORE, PUBLIC_DIR, crate::trash::NAMESPACE] {
        checked_dir(&share.join(folder))?;
    }
    let source_db = data.join("disnans.db");
    regular(&source_db)?;
    let scratch = parent.join(format!(".disnans-backup-{}", crate::db::new_id()));
    create_private_dir(&scratch)?;
    let result = async {
        let data_copy = scratch.join("data");
        fs::create_dir(&data_copy)?;
        let share_copy = scratch.join("share");
        let db_copy = data_copy.join("disnans.db");
        copy_database(&source_db, &db_copy).await?;
        verify_db(&db_copy, &data, &share).await?;
        let verify_data = data_copy.clone();
        let verify_share = share_copy.clone();
        let disk_check = storage.clone();
        tokio::task::spawn_blocking(move || -> Result<(), BackupError> {
            for folder in FOLDERS {
                let source = data.join(folder);
                let dest = data_copy.join(folder);
                match fs::symlink_metadata(&source) {
                    Ok(_) => copy_tree(&source, &dest, false, None)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound && folder != "files" => {
                        fs::create_dir(&dest)?;
                        sync_dir(&dest)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            check_storage(&disk_check)?;
            let app_data = share.join(APP_DATA_DIR);
            copy_tree(&share, &share_copy, true, Some(&app_data))?;
            sync_dir(&data_copy)?;
            Ok(())
        })
        .await??;
        verify_db(&db_copy, &verify_data, &verify_share).await?;
        check_storage(&storage)?;
        sync_dir(&scratch)?;
        rename_no_replace(&scratch, &output)?;
        sync_dir(&parent)?;
        Ok(())
    }
    .await;
    if result.is_err() {
        // Before the final rename this removes only our incomplete copy.
        let _ = fs::remove_dir_all(&scratch);
    }
    result
}

fn check_storage(storage: &SharedStorage) -> Result<(), BackupError> {
    if !storage.check() {
        return Err("Shared storage marker is unavailable".into());
    }
    Ok(())
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

async fn copy_database(src: &Path, dest: &Path) -> Result<(), BackupError> {
    // Do not use immutable for the source: a stopped server may have left committed data in WAL.
    let mut db =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(src).read_only(true))
            .await?;
    sqlx::query("VACUUM INTO ?")
        .bind(dest.to_str().ok_or("Backup database path must be UTF-8")?)
        .execute(&mut db)
        .await?;
    db.close().await?;
    OpenOptions::new().write(true).open(dest)?.sync_all()?;
    Ok(())
}

async fn verify_db(db: &Path, data: &Path, share: &Path) -> Result<(), BackupError> {
    let mut conn = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(db)
            .read_only(true)
            .immutable(true),
    )
    .await?;
    let check: Vec<String> = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_all(&mut conn)
        .await?;
    if check != ["ok"] {
        return Err("Backup database check failed".into());
    }
    let has_publication: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'attachment_publication')",
    )
    .fetch_one(&mut conn)
    .await?;
    if has_publication {
        let pending: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM attachment_publication)")
                .fetch_one(&mut conn)
                .await?;
        if pending {
            return Err("Finish pending attachment publication before creating this backup".into());
        }
    }
    let has_edit_journal: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'attachment_change')",
    )
    .fetch_one(&mut conn)
    .await?;
    if has_edit_journal {
        crate::attachment_change::ensure_idle(&mut conn)
            .await
            .map_err(|_| "Finish pending attachment edits before creating this backup")?;
    }
    let rows: Vec<(String, Option<String>, i64)> =
        sqlx::query_as("SELECT id, path, size FROM files WHERE deleted_at IS NULL")
            .fetch_all(&mut conn)
            .await?;
    conn.close().await?;
    let private = checked_dir(&data.join("files"))?;
    let bodies = checked_dir(&share.join(ATTACHMENTS_STORE))?;
    for (id, path, size) in rows {
        if ulid::Ulid::from_string(&id).is_err() {
            return Err("Invalid attachment ID in backup database".into());
        }
        let path = match path {
            None => private.join(&id),
            Some(relative) => {
                let name = relative
                    .strip_prefix("attachments/")
                    .filter(|name| valid_name(name))
                    .ok_or("Invalid attachment path in backup database")?;
                bodies.join(name)
            }
        };
        if regular(&path)?.len() != u64::try_from(size)? {
            return Err(format!("Attachment does not match backup database: {id}").into());
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dest: &Path, skip_internal: bool, skip: Option<&Path>) -> io::Result<()> {
    if !fs::symlink_metadata(src)?.is_dir() {
        return Err(io::Error::other(format!(
            "Not a real directory: {}",
            src.display()
        )));
    }
    fs::create_dir(dest)?;
    let before = fs::metadata(src)?.modified()?;
    for item in fs::read_dir(src)? {
        let item = item?;
        if skip_internal && is_internal(&item.file_name().to_string_lossy()) {
            continue;
        }
        let from = item.path();
        if skip == Some(from.as_path()) {
            continue;
        }
        let to = dest.join(item.file_name());
        let kind = item.file_type()?;
        if kind.is_dir() {
            copy_tree(&from, &to, skip_internal, skip)?;
        } else if kind.is_file() {
            copy_file(&from, &to)?;
        } else {
            return Err(io::Error::other(format!("Cannot copy: {}", from.display())));
        }
    }
    if fs::metadata(src)?.modified()? != before {
        return Err(io::Error::other("Source directory changed during backup"));
    }
    #[cfg(unix)]
    {
        let dir = File::open(dest)?;
        dir.set_times(FileTimes::new().set_modified(before))?;
        dir.sync_all()?;
    }
    Ok(())
}

fn copy_file(src: &Path, dest: &Path) -> io::Result<()> {
    let before = regular(src)?;
    let mut from = File::open(src)?;
    let mut to = OpenOptions::new().write(true).create_new(true).open(dest)?;
    io::copy(&mut from, &mut to)?;
    to.set_times(FileTimes::new().set_modified(before.modified()?))?;
    to.sync_all()?;
    if !same_file(src, dest, before.len())? || regular(src)?.modified()? != before.modified()? {
        return Err(io::Error::other(format!(
            "File changed during backup: {}",
            src.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn copies_commits_still_in_the_wal_and_refuses_a_missing_body() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        fs::create_dir_all(data.join("files")).unwrap();
        let share = SharedStorage::local(data.join(crate::config::LOCAL_SHARE));
        share.create_local().unwrap();
        let db = crate::db::connect(&data.join("disnans.db")).await.unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&db)
            .await
            .unwrap();
        let user = crate::db::new_id();
        sqlx::query("INSERT INTO users (id, login_name, display_name, created_at) VALUES (?, 'test', 'Test', 1)")
            .bind(&user).execute(&db).await.unwrap();
        let id = crate::db::new_id();
        sqlx::query("INSERT INTO files (id, uploader_id, file_name, mime, size, created_at, library, alias_key) VALUES (?, ?, 'a.txt', 'text/plain', 3, 1, 0, 'a.txt')")
            .bind(&id).bind(&user).execute(&db).await.unwrap();
        fs::write(data.join("files").join(&id), b"abc").unwrap();
        fs::write(share.dir().join("public/note.txt"), b"old").unwrap();
        assert!(fs::metadata(data.join("disnans.db-wal")).unwrap().len() > 0);

        // The local share is inside the data folder.
        let dest = temp.path().join("snapshot");
        create_generation(&data, &dest, share.clone())
            .await
            .unwrap();
        fs::write(share.dir().join("public/note.txt"), b"new").unwrap();
        assert_eq!(
            fs::read(dest.join("share/public/note.txt")).unwrap(),
            b"old"
        );
        assert!(!dest.join("data/share").exists());
        assert!(!dest.join("data/disnans.db-wal").exists());
        let copy = crate::db::connect(&dest.join("data/disnans.db"))
            .await
            .unwrap();
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(&copy)
            .await
            .unwrap();
        assert_eq!(users, 1);
        copy.close().await;
        db.close().await;

        fs::remove_file(data.join("files").join(&id)).unwrap();
        let missing_body = temp.path().join("missing-body");
        assert!(
            create_generation(&data, &missing_body, share)
                .await
                .is_err()
        );
        assert!(!missing_body.exists());
    }

    #[tokio::test]
    async fn backs_up_data_that_lives_in_the_share() {
        let temp = tempfile::tempdir().unwrap();
        let share = temp.path().join("share");
        let data = share.join(APP_DATA_DIR).join("disnans");
        for dir in [
            data.join("files"),
            data.join("backup/generations"),
            share.join(ATTACHMENTS_STORE),
            share.join("public").join(APP_DATA_DIR),
            share.join(".trash"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let db = crate::db::connect(&data.join("disnans.db")).await.unwrap();
        db.close().await;
        fs::write(share.join(".pino-shared-id"), "disk-test").unwrap();
        // Only the folder at the top of the share holds data; a user's folder of that name stays.
        fs::write(share.join("public").join(APP_DATA_DIR).join("a.txt"), b"a").unwrap();
        let st = SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap()
        .unwrap();
        let dest = data.join("backup/generations/one");
        create_generation(&data, &dest, st.clone())
            .await
            .unwrap();
        assert!(dest.join("data/disnans.db").is_file());
        assert!(!dest.join("share").join(APP_DATA_DIR).exists());
        assert!(
            dest.join("share/public")
                .join(APP_DATA_DIR)
                .join("a.txt")
                .is_file()
        );

        // Elsewhere in the share the data would be copied as share content.
        let misplaced = share.join("public/disnans");
        fs::create_dir_all(misplaced.join("files")).unwrap();

        let db = crate::db::connect(&misplaced.join("disnans.db"))
            .await
            .unwrap();
        db.close().await;
        let outside = temp.path().join("generation");
        assert!(
            create_generation(&misplaced, &outside, st)
                .await
                .is_err()
        );
        assert!(!outside.exists());
    }

    #[tokio::test]
    async fn backs_up_a_generation_without_linking_or_copying_the_marker() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let share = temp.path().join("share");
        for dir in [
            data.join("files"),
            share.join(crate::trash::NAMESPACE),
            share.join(ATTACHMENTS_STORE),
            share.join(PUBLIC_DIR),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let db = crate::db::connect(&data.join("disnans.db")).await.unwrap();
        db.close().await;
        fs::write(share.join(".pino-shared-id"), "disk-test").unwrap();
        let ordinary = share.join("public/notes.txt");
        fs::write(&ordinary, b"old").unwrap();
        fs::create_dir(data.join("thumbs")).unwrap();
        fs::write(data.join("thumbs/a-1.webp"), b"made again").unwrap();
        let st = SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap()
        .unwrap();
        let dest = temp.path().join("generation");
        create_generation(&data, &dest, st.clone())
            .await
            .unwrap();
        assert!(dest.join("data/disnans.db").is_file());
        assert!(dest.join("share/.trash").is_dir());
        assert!(!dest.join("data/thumbs").exists());
        assert!(!dest.join("share/.pino-shared-id").exists());
        fs::write(&ordinary, b"new").unwrap();
        assert_eq!(
            fs::read(dest.join("share/public/notes.txt")).unwrap(),
            b"old"
        );
        assert!(
            create_generation(&data, &dest, st.clone())
                .await
                .is_err()
        );
        fs::remove_file(share.join(".pino-shared-id")).unwrap();
        let unavailable = temp.path().join("not-published");
        assert!(
            create_generation(&data, &unavailable, st)
                .await
                .is_err()
        );
        assert!(!unavailable.exists());
    }
}
