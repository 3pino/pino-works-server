//! Copy one complete generation while both Disnans and SMB writers are stopped.

use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::path::Path;

use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::attachment_stage::{MANIFEST, checked_dir, regular, same_file, sync_dir};
use crate::config::{APP_DATA_DIR, ATTACHMENTS_STORE, PUBLIC_DIR};
use crate::noreplace::rename_no_replace;
use crate::shared_storage::SharedStorage;
use crate::webdav::names::{is_internal, valid_name};

type BackupError = Box<dyn std::error::Error + Send + Sync>;
const FOLDERS: [&str; 5] = ["files", "trash", "avatars", "plugins", "thumbs"];

/// `output` must not exist. Its parent must be private and outside both source trees.
/// No automatic pruning or publication to the share is performed.
pub async fn create(data: &Path, output: &Path) -> Result<(), BackupError> {
    let storage = SharedStorage::from_vars(
        std::env::var("DISNANS_SHARED_DIR").ok(),
        std::env::var("DISNANS_SHARED_ID").ok(),
    )?
    .ok_or("Set DISNANS_SHARED_DIR and DISNANS_SHARED_ID")?;
    create_generation(data, output, Some(storage)).await
}

/// Take an independent pre-cutover snapshot of the internal layout, including the latest WAL
/// commits. The server must already be stopped. The result can be passed to `stage-disnans-share`.
pub async fn create_legacy(data: &Path, output: &Path) -> Result<(), BackupError> {
    create_generation(data, output, None).await
}

pub(crate) async fn create_generation(
    data: &Path,
    output: &Path,
    storage: Option<SharedStorage>,
) -> Result<(), BackupError> {
    let data = checked_dir(data)?;
    let external = storage.is_some();
    let share = match &storage {
        Some(storage) => checked_dir(storage.dir())?,
        None => checked_dir(&data.join("shared"))?,
    };
    let name = output.file_name().ok_or("Missing backup directory name")?;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = checked_dir(parent.unwrap_or(Path::new(".")))?;
    let output = parent.join(name);
    // The server keeps its own generations inside `data/backup/`, which no generation copies.
    let inside_backup = output.starts_with(data.join("backup"));
    // The data may live in the share's own folder for it, which no generation copies as share.
    let in_share = external && data.starts_with(share.join(APP_DATA_DIR));
    if (external && overlaps(&data, &share) && !in_share)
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
    check_storage(storage.as_ref())?;
    checked_dir(&data.join("files"))?;
    let external_trash = if external {
        checked_dir(&share.join(ATTACHMENTS_STORE))?;
        checked_dir(&share.join(PUBLIC_DIR))?;
        let trash = share.join(crate::trash::NAMESPACE);
        match fs::symlink_metadata(&trash) {
            Ok(_) => {
                checked_dir(&trash)?;
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        }
    } else {
        false
    };
    if !external_trash {
        checked_dir(&data.join("trash"))?;
    }
    let source_db = data.join("disnans.db");
    regular(&source_db)?;
    let scratch = parent.join(format!(".disnans-backup-{}", crate::db::new_id()));
    create_private_dir(&scratch)?;
    let result = async {
        let (data_copy, share_copy) = if external {
            let data_copy = scratch.join("data");
            fs::create_dir(&data_copy)?;
            (data_copy, scratch.join("share"))
        } else {
            (scratch.clone(), scratch.join("shared"))
        };
        let db_copy = data_copy.join("disnans.db");
        copy_database(&source_db, &db_copy).await?;
        verify_db(&db_copy, &data, external.then_some(share.as_path())).await?;
        let verify_data = data_copy.clone();
        let verify_share = share_copy.clone();
        let disk_check = storage.clone();
        tokio::task::spawn_blocking(move || -> Result<(), BackupError> {
            for folder in FOLDERS {
                if external_trash && folder == "trash" {
                    continue;
                }
                let source = data.join(folder);
                let dest = data_copy.join(folder);
                match fs::symlink_metadata(&source) {
                    Ok(_) => copy_tree(&source, &dest, false, None)?,
                    Err(e)
                        if e.kind() == io::ErrorKind::NotFound
                            && !matches!(folder, "files" | "trash") =>
                    {
                        fs::create_dir(&dest)?;
                        sync_dir(&dest)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            // Needed when restoring a read-only rehearsal. Production need not retain it.
            let manifest = data.join(MANIFEST);
            match fs::symlink_metadata(&manifest) {
                Ok(_) => copy_file(&manifest, &data_copy.join(MANIFEST))?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            check_storage(disk_check.as_ref())?;
            let app_data = external.then(|| share.join(APP_DATA_DIR));
            copy_tree(&share, &share_copy, external, app_data.as_deref())?;
            sync_dir(&data_copy)?;
            Ok(())
        })
        .await??;
        verify_db(
            &db_copy,
            &verify_data,
            external.then_some(verify_share.as_path()),
        )
        .await?;
        check_storage(storage.as_ref())?;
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

fn check_storage(storage: Option<&SharedStorage>) -> Result<(), BackupError> {
    if storage.is_some_and(|storage| !storage.check()) {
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

async fn verify_db(db: &Path, data: &Path, share: Option<&Path>) -> Result<(), BackupError> {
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
    let has_path: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('files') WHERE name = 'path')",
    )
    .fetch_one(&mut conn)
    .await?;
    let rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(if has_path {
        "SELECT id, path, size FROM files WHERE deleted_at IS NULL"
    } else {
        "SELECT id, NULL, size FROM files WHERE deleted_at IS NULL"
    })
    .fetch_all(&mut conn)
    .await?;
    conn.close().await?;
    let private = checked_dir(&data.join("files"))?;
    let bodies = share
        .map(|root| checked_dir(&root.join(ATTACHMENTS_STORE)))
        .transpose()?;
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
                bodies
                    .as_ref()
                    .ok_or("Mapped attachment in legacy snapshot")?
                    .join(name)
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
    async fn copies_legacy_layout_with_committed_wal_and_no_attachment_path_column() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        for folder in ["files", "shared", "trash"] {
            fs::create_dir_all(data.join(folder)).unwrap();
        }
        let db = crate::db::connect(&data.join("disnans.db")).await.unwrap();
        sqlx::query("DROP INDEX files_storage_path")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE files DROP COLUMN path")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&db)
            .await
            .unwrap();
        let user = crate::db::new_id();
        sqlx::query("INSERT INTO users (id, login_name, display_name, created_at) VALUES (?, 'test', 'Test', 1)")
            .bind(&user).execute(&db).await.unwrap();
        let id = crate::db::new_id();
        sqlx::query("INSERT INTO files (id, uploader_id, file_name, mime, size, created_at, library, alias_key) VALUES (?, ?, 'a.txt', 'text/plain', 3, 1, 1, 'a.txt')")
            .bind(&id).bind(&user).execute(&db).await.unwrap();
        fs::write(data.join("files").join(&id), b"abc").unwrap();
        fs::write(data.join("shared/note.txt"), b"old").unwrap();
        assert!(fs::metadata(data.join("disnans.db-wal")).unwrap().len() > 0);

        let dest = temp.path().join("snapshot");
        create_legacy(&data, &dest).await.unwrap();
        db.close().await;
        fs::write(data.join("shared/note.txt"), b"new").unwrap();
        assert_eq!(fs::read(dest.join("shared/note.txt")).unwrap(), b"old");
        assert!(!dest.join("disnans.db-wal").exists());
        let stage = temp.path().join("stage");
        fs::create_dir(&stage).unwrap();
        assert_eq!(crate::share_stage::stage(&dest, &stage).await.unwrap(), 1);
        assert_eq!(
            fs::read(stage.join("disnans-attachments/a.txt")).unwrap(),
            b"abc"
        );
        assert!(create_legacy(&data, &dest).await.is_err());
        fs::remove_file(data.join("files").join(&id)).unwrap();
        let missing_body = temp.path().join("missing-body");
        assert!(create_legacy(&data, &missing_body).await.is_err());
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
        create_generation(&data, &dest, Some(st.clone()))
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
            create_generation(&misplaced, &outside, Some(st))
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
            data.join("trash"),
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
        let st = SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap()
        .unwrap();
        let dest = temp.path().join("generation");
        create_generation(&data, &dest, Some(st.clone()))
            .await
            .unwrap();
        assert!(dest.join("data/disnans.db").is_file());
        assert!(dest.join("data/trash").is_dir());
        assert!(!dest.join("share/.pino-shared-id").exists());
        fs::write(&ordinary, b"new").unwrap();
        assert_eq!(
            fs::read(dest.join("share/public/notes.txt")).unwrap(),
            b"old"
        );
        assert!(
            create_generation(&data, &dest, Some(st.clone()))
                .await
                .is_err()
        );
        fs::remove_file(share.join(".pino-shared-id")).unwrap();
        let unavailable = temp.path().join("not-published");
        assert!(
            create_generation(&data, &unavailable, Some(st))
                .await
                .is_err()
        );
        assert!(!unavailable.exists());
    }
}
