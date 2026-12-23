//! Prepare the complete external share from one offline legacy generation.

use std::collections::HashSet;
use std::fs::{self, File, FileTimes};
use std::io;
use std::path::Path;

use sqlx::Connection;

use crate::attachment_stage::{
    MANIFEST, checked_dir, open_snapshot, publish, regular, same_file, sync_dir,
};
use crate::config::PUBLIC_DIR;
use crate::shared_storage::MARKER;
use crate::trash::NAMESPACE;
use crate::webdav::names::{is_internal, valid_name};
use crate::webdav::tree::ATTACHMENTS_DIR;

type StageError = Box<dyn std::error::Error + Send + Sync>;
const SPECIAL: [&str; 3] = [ATTACHMENTS_DIR, NAMESPACE, MANIFEST];
const TRASH_ROWS: &str = "SELECT id, kind, state, size FROM shared_trash";

/// `snapshot` contains `disnans.db`, `files/`, `shared/`, and `trash/`. It must be offline.
/// `output` is an existing, private directory on the target disk. This never marks it ready or
/// removes any source. Rerun with the same snapshot to verify and reuse completed copies.
pub async fn stage(snapshot: &Path, output: &Path) -> Result<usize, StageError> {
    let snapshot = checked_dir(snapshot)?;
    let output = checked_dir(output)?;
    if snapshot.starts_with(&output) || output.starts_with(&snapshot) {
        return Err("Snapshot and share must be disjoint".into());
    }
    let shared = checked_dir(&snapshot.join("shared"))?;
    let trash = checked_dir(&snapshot.join("trash"))?;
    check_unpublished(&output)?;
    let mut conn = open_snapshot(&snapshot).await?;
    let check: String = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_one(&mut conn)
        .await?;
    if check != "ok" {
        return Err("Snapshot database check failed".into());
    }
    let rows: Vec<TrashRow> = sqlx::query_as(TRASH_ROWS).fetch_all(&mut conn).await?;
    conn.close().await?;
    let into = output.clone();
    tokio::task::spawn_blocking(move || -> Result<(), StageError> {
        check_trash(&trash, &rows)?;
        check_shared_names(&shared, true)?;
        let public = into.join(PUBLIC_DIR);
        ensure_dir(&public)?;
        copy_children(&shared, &public, &into)?;
        sync_dir(&into)?;
        let target = into.join(NAMESPACE);
        ensure_dir(&target)?;
        copy_children(&trash, &target, &into)?;
        check_trash(&target, &rows)?;
        Ok(())
    })
    .await??;
    crate::attachment_stage::stage(&snapshot, &output).await
}

pub(crate) async fn verify_staged_trash(
    pool: &sqlx::SqlitePool,
    trash: std::path::PathBuf,
) -> Result<(), StageError> {
    let rows = sqlx::query_as(TRASH_ROWS).fetch_all(pool).await?;
    tokio::task::spawn_blocking(move || check_trash(&trash, &rows)).await?
}

fn check_unpublished(output: &Path) -> io::Result<()> {
    for item in fs::read_dir(output)? {
        if item?.file_name().eq_ignore_ascii_case(MARKER) {
            return Err(io::Error::other("Refusing to stage into a marked share"));
        }
    }
    Ok(())
}

// Abort instead of hiding existing data behind a name which a client cannot open unambiguously.
// The old share and any independent snapshots are left intact for the administrator.
fn check_shared_names(dir: &Path, root: bool) -> io::Result<()> {
    let mut names = HashSet::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            return Err(io::Error::other(format!(
                "Non-UTF-8 shared name: {}",
                path.display()
            )));
        };
        if !valid_name(name)
            || name.to_ascii_lowercase().starts_with(".disnans-")
            || (root && reserved(name))
        {
            return Err(io::Error::other(format!(
                "Reserved or unsupported shared name: {}",
                path.display()
            )));
        }
        if !names.insert(crate::attachment_names::name_key(name)) {
            return Err(io::Error::other(format!(
                "Names collide in shared directory: {}",
                dir.display()
            )));
        }
        let kind = item.file_type()?;
        if kind.is_dir() {
            check_shared_names(&path, false)?;
        } else if !kind.is_file() {
            return Err(io::Error::other(format!(
                "Not a regular shared file or directory: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn reserved(name: &str) -> bool {
    SPECIAL.iter().any(|n| n.eq_ignore_ascii_case(name)) || is_internal(name)
}

type TrashRow = (String, String, String, i64);

fn check_trash(trash: &Path, rows: &[TrashRow]) -> Result<(), StageError> {
    let mut expected = HashSet::new();
    for (id, kind, state, size) in rows {
        if state != "ready" || ulid::Ulid::from_string(id).is_err() {
            return Err("Finish or inspect pending trash operations before staging".into());
        }
        expected.insert(id.as_str());
        let dir = checked_dir(&trash.join(id))?;
        match kind.as_str() {
            "dir" => {
                checked_dir(&dir.join("item"))?;
            }
            "file" | "attachment" => {
                let item = if kind == "file" { "item" } else { "blob" };
                if regular(&dir.join(item))?.len() != u64::try_from(*size)? {
                    return Err(format!("Trash payload does not match its row: {id}").into());
                }
            }
            _ => return Err("Unrecognized trash entry".into()),
        }
    }
    for item in fs::read_dir(trash)? {
        let item = item?;
        if !item
            .file_name()
            .to_str()
            .is_some_and(|n| expected.contains(n))
        {
            return Err(
                "Untracked trash data; keep the snapshot and inspect it before staging".into(),
            );
        }
    }
    Ok(())
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => checked_dir(path).map(|_| ()),
        Err(e) => Err(e),
    }
}

fn copy_children(source: &Path, dest: &Path, work: &Path) -> io::Result<()> {
    let mut expected = HashSet::new();
    for item in fs::read_dir(source)? {
        let item = item?;
        let name = item.file_name();
        let from = item.path();
        let to = dest.join(&name);
        let kind = item.file_type()?;
        if kind.is_dir() {
            ensure_dir(&to)?;
            copy_children(&from, &to, work)?;
        } else if kind.is_file() {
            copy_file(&from, &to, work)?;
        } else {
            return Err(io::Error::other(format!(
                "Not a regular file or directory: {}",
                from.display()
            )));
        }
        expected.insert(name);
    }
    for item in fs::read_dir(dest)? {
        let item = item?;
        let name = item.file_name();
        if expected.contains(&name) {
            continue;
        }
        // Only the share root can contain staging controls and the other prepared subtrees.
        if dest == work
            && name
                .to_str()
                .is_some_and(|n| SPECIAL.contains(&n) || n.starts_with(".disnans-stage-"))
        {
            continue;
        }
        return Err(io::Error::other(format!(
            "Unexpected entry in staged copy: {}",
            item.path().display()
        )));
    }
    sync_dir(dest)
}

fn copy_file(source: &Path, dest: &Path, work: &Path) -> io::Result<()> {
    let before = regular(source)?;
    let mtime = before.modified()?;
    match regular(dest) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            publish(work, dest, |out, _| {
                io::copy(&mut File::open(source)?, out)?;
                out.set_times(FileTimes::new().set_modified(mtime))?;
                Ok(())
            })?;
        }
        Err(e) => return Err(e),
    }
    if !same_file(source, dest, before.len())? || regular(source)?.modified()? != mtime {
        return Err(io::Error::other(format!(
            "Staged file differs from source: {}",
            dest.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_ambiguous_legacy_names_without_changing_either_file() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("が.txt");
        let second = tmp.path().join("か\u{3099}.TXT");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();
        assert!(check_shared_names(tmp.path(), true).is_err());
        assert_eq!(fs::read(first).unwrap(), b"one");
        assert_eq!(fs::read(second).unwrap(), b"two");
    }

    #[tokio::test]
    async fn copies_trash_with_distinct_ids_and_resumes_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let snapshot = tmp.path().join("snapshot");
        let dest = tmp.path().join("stage");
        fs::create_dir(&dest).unwrap();
        for name in ["files", "shared", "trash"] {
            fs::create_dir_all(snapshot.join(name)).unwrap();
        }
        let db = crate::db::connect(&snapshot.join("disnans.db"))
            .await
            .unwrap();
        let mut ids = Vec::new();
        for value in [b"v1", b"v2"] {
            let id = crate::db::new_id();
            let trash_dir = snapshot.join("trash").join(&id);
            fs::create_dir(&trash_dir).unwrap();
            fs::write(trash_dir.join("item"), value).unwrap();
            sqlx::query("INSERT INTO shared_trash (id, kind, state, original_path, size, deleted_at) VALUES (?, 'file', 'ready', 'docs/note.txt', 2, 1)")
                .bind(&id).execute(&db).await.unwrap();
            ids.push(id);
        }
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&db)
            .await
            .unwrap();
        db.close().await;
        let ordinary = snapshot.join("shared/docs");
        fs::create_dir(&ordinary).unwrap();
        fs::write(ordinary.join("first.txt"), b"first").unwrap();
        fs::write(ordinary.join("second.txt"), b"second").unwrap();
        fs::create_dir_all(dest.join("public/docs")).unwrap();
        fs::write(dest.join("public/docs/first.txt"), b"first").unwrap();
        assert_eq!(stage(&snapshot, &dest).await.unwrap(), 0);
        assert_eq!(stage(&snapshot, &dest).await.unwrap(), 0);
        assert_eq!(
            fs::read(dest.join("public/docs/second.txt")).unwrap(),
            b"second"
        );
        assert_eq!(
            fs::read(dest.join(NAMESPACE).join(&ids[0]).join("item")).unwrap(),
            b"v1"
        );
        assert_eq!(
            fs::read(dest.join(NAMESPACE).join(&ids[1]).join("item")).unwrap(),
            b"v2"
        );
        assert!(!dest.join(MARKER).exists());
        fs::write(dest.join("public/docs/first.txt"), b"wrong").unwrap();
        assert!(stage(&snapshot, &dest).await.is_err());
        assert_eq!(
            fs::read(dest.join("public/docs/first.txt")).unwrap(),
            b"wrong"
        );

        let data = tmp.path().join("data");
        fs::create_dir_all(data.join("files")).unwrap();
        fs::copy(snapshot.join("disnans.db"), data.join("disnans.db")).unwrap();
        fs::copy(dest.join(MANIFEST), data.join(MANIFEST)).unwrap();
        fs::write(dest.join(MARKER), "disk-test\n").unwrap();
        let shared_storage = crate::shared_storage::SharedStorage::from_vars(
            Some(dest.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap();
        let config = crate::config::Config {
            data_dir: data,
            dev: true,
            image_max_edge: crate::image_proc::DEFAULT_MAX_EDGE,
            shared_storage,
            shared_mode: crate::config::SharedMode::ReadRehearsal,
            smb_group: None,
        };
        let (_, state) = crate::build(config, None).await.unwrap();
        let restored = dest.join("public/docs/note.txt");
        assert_eq!(
            crate::trash::restore(&state, &ids[0]).await.unwrap(),
            "docs/note.txt"
        );
        assert_eq!(fs::read(&restored).unwrap(), b"v1");
        let conflict = crate::trash::restore(&state, &ids[1]).await.unwrap_err();
        assert_eq!(conflict.status, 409);
        assert_eq!(fs::read(&restored).unwrap(), b"v1");
        fs::rename(&restored, dest.join("public/docs/first-version.txt")).unwrap();
        assert_eq!(
            crate::trash::restore(&state, &ids[1]).await.unwrap(),
            "docs/note.txt"
        );
        assert_eq!(fs::read(&restored).unwrap(), b"v2");
    }
}
