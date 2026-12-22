//! Copy one complete generation while both Disnans and SMB writers are stopped.

use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::path::Path;

use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::attachment_stage::{MANIFEST, checked_dir, regular, same_file, sync_dir};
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
    create_with_storage(data, output, storage).await
}

async fn create_with_storage(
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
    if overlaps(&data, &share) || overlaps(&output, &data) || overlaps(&output, &share) {
        return Err("Backup locations must be disjoint".into());
    }
    match fs::symlink_metadata(&output) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(_) => return Err("Backup output already exists".into()),
    }
    if !storage.check() {
        return Err("Shared storage marker is unavailable".into());
    }
    checked_dir(&data.join("files"))?;
    checked_dir(&share.join("attachments"))?;
    let trash = share.join(crate::trash::NAMESPACE);
    let external_trash = match fs::symlink_metadata(&trash) {
        Ok(_) => {
            checked_dir(&trash)?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            checked_dir(&data.join("trash"))?;
            false
        }
        Err(e) => return Err(e.into()),
    };
    let source_db = data.join("disnans.db");
    regular(&source_db)?;
    let scratch = parent.join(format!(".disnans-backup-{}", crate::db::new_id()));
    create_private_dir(&scratch)?;
    let result = async {
        let data_copy = scratch.join("data");
        let share_copy = scratch.join("share");
        fs::create_dir(&data_copy)?;
        let db_copy = data_copy.join("disnans.db");
        copy_database(&source_db, &db_copy).await?;
        verify_db(&db_copy, &data, &share).await?;
        let disk_check = storage.clone();
        tokio::task::spawn_blocking(move || -> Result<(), BackupError> {
            for folder in FOLDERS {
                if external_trash && folder == "trash" {
                    continue;
                }
                let source = data.join(folder);
                let dest = data_copy.join(folder);
                match fs::symlink_metadata(&source) {
                    Ok(_) => copy_tree(&source, &dest)?,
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
            if !disk_check.check() {
                return Err("Shared storage marker is unavailable".into());
            }
            copy_tree(&share, &share_copy)?;
            sync_dir(&data_copy)?;
            Ok(())
        })
        .await??;
        verify_db(&db_copy, &scratch.join("data"), &scratch.join("share")).await?;
        if !storage.check() {
            return Err("Shared storage marker is unavailable".into());
        }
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
    let rows: Vec<(String, Option<String>, i64)> =
        sqlx::query_as("SELECT id, path, size FROM files WHERE deleted_at IS NULL")
            .fetch_all(&mut conn)
            .await?;
    conn.close().await?;
    let private = checked_dir(&data.join("files"))?;
    let public = checked_dir(&share.join("attachments"))?;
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
                public.join(name)
            }
        };
        if regular(&path)?.len() != u64::try_from(size)? {
            return Err(format!("Attachment does not match backup database: {id}").into());
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dest: &Path) -> io::Result<()> {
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
        if is_internal(&item.file_name().to_string_lossy()) {
            continue;
        }
        let from = item.path();
        let to = dest.join(item.file_name());
        let kind = item.file_type()?;
        if kind.is_dir() {
            copy_tree(&from, &to)?;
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
    async fn backs_up_a_generation_without_linking_or_copying_the_marker() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let share = temp.path().join("share");
        for dir in [
            data.join("files"),
            data.join("trash"),
            share.join("attachments"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let db = crate::db::connect(&data.join("disnans.db")).await.unwrap();
        db.close().await;
        fs::write(share.join(".pino-shared-id"), "disk-test").unwrap();
        let ordinary = share.join("notes.txt");
        fs::write(&ordinary, b"old").unwrap();
        let st = SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap()
        .unwrap();
        let dest = temp.path().join("generation");
        create_with_storage(&data, &dest, st.clone()).await.unwrap();
        assert!(dest.join("data/disnans.db").is_file());
        assert!(dest.join("data/trash").is_dir());
        assert!(!dest.join("share/.pino-shared-id").exists());
        fs::write(&ordinary, b"new").unwrap();
        assert_eq!(fs::read(dest.join("share/notes.txt")).unwrap(), b"old");
        assert!(create_with_storage(&data, &dest, st.clone()).await.is_err());
        fs::remove_file(share.join(".pino-shared-id")).unwrap();
        let unavailable = temp.path().join("not-published");
        assert!(create_with_storage(&data, &unavailable, st).await.is_err());
        assert!(!unavailable.exists());
    }
}
