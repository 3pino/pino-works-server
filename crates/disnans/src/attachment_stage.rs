//! Stage public attachments from an offline snapshot without changing the source or live paths.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use unicode_normalization::UnicodeNormalization;

use crate::attachment_names::{name_key, portable, portable_name, portable_numbered};
use crate::config::ATTACHMENTS_STORE;
use crate::noreplace::rename_no_replace;

pub(crate) const MANIFEST: &str = "attachment-paths.json";

type StageError = Box<dyn std::error::Error + Send + Sync>;
type SourceRow = (String, String, i64);
const PUBLIC_ROWS: &str = "SELECT id, file_name, size FROM files
    WHERE deleted_at IS NULL AND (message_id IS NOT NULL OR library = 1)
    ORDER BY COALESCE(first_posted_at, created_at), id";

#[derive(Serialize)]
struct Entry {
    id: String,
    path: String,
    size: u64,
}

/// Read `<snapshot>/disnans.db` and `<snapshot>/files/`. Copy the visible attachments to
/// `<stage>/attachments/`, then publish the ID-to-path manifest. Both roots must exist and must be
/// disjoint. The snapshot must be a consistent, offline copy. Keep the staging directory private.
pub async fn stage(snapshot: &Path, stage: &Path) -> Result<usize, StageError> {
    let snapshot = checked_dir(snapshot)?;
    let stage = checked_dir(stage)?;
    if stage.starts_with(&snapshot) || snapshot.starts_with(&stage) {
        return Err("Snapshot and staging directories must be disjoint".into());
    }
    let files = checked_dir(&snapshot.join("files"))?;
    let mut conn = open_snapshot(&snapshot).await?;
    let rows = sqlx::query_as(PUBLIC_ROWS).fetch_all(&mut conn).await?;
    conn.close().await?;

    tokio::task::spawn_blocking(move || copy_all(&files, &stage, rows)).await?
}

pub(crate) async fn open_snapshot(snapshot: &Path) -> Result<SqliteConnection, StageError> {
    let db = snapshot.join("disnans.db");
    regular(&db)?;
    for sidecar in ["disnans.db-wal", "disnans.db-journal"] {
        match regular(&snapshot.join(sidecar)) {
            Ok(meta) if meta.len() == 0 => {}
            Ok(_) => return Err("Use a checkpointed database snapshot without a journal".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(db)
            .read_only(true)
            .immutable(true),
    )
    .await?)
}

/// Check, then bind the prepared files to the disposable rehearsal DB. Never write to the share.
pub(crate) async fn bind_manifest(
    pool: &sqlx::SqlitePool,
    data: &Path,
    root: &Path,
    shared_id: &str,
) -> Result<(), StageError> {
    let mut tx = pool.begin().await?;
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM attachment_publication)
             OR EXISTS(SELECT 1 FROM attachment_change)
             OR EXISTS(SELECT 1 FROM attachment_removal)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if pending {
        return Err("The rehearsal snapshot contains pending attachment operations".into());
    }
    let rows = sqlx::query_as(PUBLIC_ROWS).fetch_all(&mut *tx).await?;
    let data = data.to_owned();
    let root = root.to_owned();
    let entries = tokio::task::spawn_blocking(move || -> Result<_, StageError> {
        let data = checked_dir(&data)?;
        let root = checked_dir(&root)?;
        if data.starts_with(&root) || root.starts_with(&data) {
            return Err("Rehearsal data and share must be disjoint".into());
        }
        let entries = plan(rows)?;
        let manifest = data.join(MANIFEST);
        let expected = serde_json::to_vec_pretty(&entries)?;
        if regular(&manifest)?.len() != expected.len() as u64 || fs::read(&manifest)? != expected {
            return Err("Rehearsal manifest does not match its database".into());
        }
        let attachments = checked_dir(&root.join(ATTACHMENTS_STORE))?;
        let old = checked_dir(&data.join("files"))?;
        check_attachments_dir(&attachments, &entries)?;
        for e in &entries {
            let src = old.join(&e.id);
            let dest = attachments.join(basename(e));
            if regular(&src)?.len() != e.size || !same_file(&src, &dest, e.size)? {
                return Err(format!("Rehearsal attachment differs from snapshot: {}", e.id).into());
            }
        }
        Ok(entries)
    })
    .await??;
    let mapped: HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>("SELECT id, path FROM files WHERE path IS NOT NULL")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    if !mapped.is_empty() {
        if mapped.len() != entries.len()
            || entries
                .iter()
                .any(|entry| mapped.get(&entry.id) != Some(&entry.path))
        {
            return Err("The database already has a different attachment mapping".into());
        }
    } else {
        for e in entries {
            sqlx::query("UPDATE files SET path = ? WHERE id = ?")
                .bind(e.path)
                .bind(e.id)
                .execute(&mut *tx)
                .await?;
        }
    }
    sqlx::query("INSERT OR IGNORE INTO shared_layout (slot, shared_id) VALUES (1, ?)")
        .bind(shared_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) fn checked_dir(path: &Path) -> io::Result<PathBuf> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other(format!(
            "Not a directory: {}",
            path.display()
        )));
    }
    path.canonicalize()
}

pub(crate) fn regular(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "Not a regular file: {}",
            path.display()
        )));
    }
    Ok(meta)
}

fn copy_all(files: &Path, stage: &Path, rows: Vec<SourceRow>) -> Result<usize, StageError> {
    let entries = plan(rows)?;
    let dir = stage.join(ATTACHMENTS_STORE);
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    checked_dir(&dir)?;
    let manifest = stage.join(MANIFEST);
    let data = serde_json::to_vec_pretty(&entries)?;
    match regular(&manifest) {
        Ok(meta) => {
            if meta.len() != data.len() as u64 || fs::read(&manifest)? != data {
                return Err("Existing staging manifest does not match this snapshot".into());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    check_attachments_dir(&dir, &entries)?;
    for e in &entries {
        let src = files.join(&e.id);
        if regular(&src)?.len() != e.size {
            return Err(format!("Attachment size does not match database: {}", e.id).into());
        }
        let dest = dir.join(basename(e));
        match regular(&dest) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                publish(stage, &dest, |out, tmp| {
                    io::copy(&mut File::open(&src)?, out)?;
                    if same_file(&src, tmp, e.size)? {
                        Ok(())
                    } else {
                        Err(io::Error::other("Attachment copy did not match the source"))
                    }
                })?;
            }
            Err(err) => return Err(err.into()),
        }
        if !same_file(&src, &dest, e.size)? {
            return Err(format!("Staged attachment differs from snapshot: {}", e.id).into());
        }
    }
    sync_dir(&dir)?;
    publish(stage, &manifest, |out, _| out.write_all(&data))?;
    if regular(&manifest)?.len() != data.len() as u64 || fs::read(&manifest)? != data {
        return Err("Staging manifest does not match this snapshot".into());
    }
    sync_dir(stage)?;
    Ok(entries.len())
}

fn check_attachments_dir(dir: &Path, entries: &[Entry]) -> Result<(), StageError> {
    let expected: HashSet<&str> = entries.iter().map(basename).collect();
    for item in fs::read_dir(dir)? {
        let item = item?;
        if !item
            .file_name()
            .to_str()
            .is_some_and(|name| expected.contains(name))
            || !item.file_type()?.is_file()
        {
            return Err(format!("Unexpected entry in staging: {}", item.path().display()).into());
        }
    }
    Ok(())
}

fn basename(entry: &Entry) -> &str {
    entry.path.strip_prefix("attachments/").unwrap()
}

pub(crate) fn publish(
    stage: &Path,
    dest: &Path,
    write: impl FnOnce(&mut File, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Keep unfinished writes out of the attachments directory. Never replace a published file.
    let tmp = stage.join(format!(".disnans-stage-{}", crate::db::new_id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = (|| {
        write(&mut file, &tmp)?;
        file.sync_all()?;
        drop(file);
        match rename_no_replace(&tmp, dest) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    })();
    let _ = fs::remove_file(&tmp);
    result
}

#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn same_file(src: &Path, dest: &Path, mut size: u64) -> io::Result<bool> {
    if regular(dest)?.len() != size {
        return Ok(false);
    }
    let mut a = BufReader::new(File::open(src)?);
    let mut b = BufReader::new(File::open(dest)?);
    let mut left = [0; 8192];
    let mut right = [0; 8192];
    while size > 0 {
        let n = size.min(left.len() as u64) as usize;
        a.read_exact(&mut left[..n])?;
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
        size -= n as u64;
    }
    Ok(a.read(&mut left[..1])? == 0 && b.read(&mut right[..1])? == 0)
}

fn plan(rows: Vec<SourceRow>) -> Result<Vec<Entry>, StageError> {
    // Reserve unchanged names before assigning normalized names, so a rewrite cannot take an
    // existing valid name that happens to come later in the database.
    let mut preserved = HashMap::new();
    let mut used = HashSet::new();
    for (id, name, _) in &rows {
        if portable_name(name)
            && crate::attachment_names::is_clean(name)
            && name.nfc().eq(name.chars())
            && used.insert(name_key(name))
        {
            preserved.insert(id.clone(), name.clone());
        }
    }
    rows.into_iter()
        .map(|(id, original, size)| {
            if ulid::Ulid::from_string(&id).is_err() {
                return Err(format!("Invalid attachment ID: {id}").into());
            }
            let name = preserved.remove(&id).unwrap_or_else(|| {
                let base = portable(&original);
                let mut candidate = base.clone();
                let mut n = 2;
                while !used.insert(name_key(&candidate)) {
                    candidate = portable_numbered(&base, n);
                    n += 1;
                }
                candidate
            });
            Ok(Entry {
                id,
                path: format!("attachments/{name}"),
                size: u64::try_from(size)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment_names::MAX_BYTES;

    fn row(name: &str) -> SourceRow {
        (crate::db::new_id(), name.into(), 3)
    }

    #[test]
    fn staging_names_reserve_existing_names_and_fit_on_ext4() {
        let long = format!("{}.pdf", "あ".repeat(120));
        let entries = plan(vec![
            row("[x].txt"),
            row("_x_.txt"),
            row("か\u{3099}.txt"),
            row("が.txt"),
            row("CON.txt"),
            row(".DISNANS-here"),
            row(&long),
            row(&long),
        ])
        .unwrap();
        let names: Vec<_> = entries.iter().map(basename).collect();
        assert_eq!(
            &names[..6],
            &[
                "_x_ (2).txt",
                "_x_.txt",
                "が (2).txt",
                "が.txt",
                "_CON.txt",
                "_.DISNANS-here"
            ]
        );
        assert!(names[6].ends_with(".pdf"));
        assert!(names[7].ends_with(" (2).pdf"));
        assert!(
            names
                .iter()
                .all(|name| portable_name(name) && name.len() <= MAX_BYTES)
        );
    }

    #[tokio::test]
    async fn resumes_a_partial_snapshot_and_preserves_ids_and_private_files() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("snapshot");
        let files = source.join("files");
        let dest = temp.path().join("stage");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir(&dest).unwrap();
        let live = crate::db::connect(&temp.path().join("live.db"))
            .await
            .unwrap();
        let library = crate::db::new_id();
        let posted = crate::db::new_id();
        let private = crate::db::new_id();
        let deleted = crate::db::new_id();
        let body = format!("[添付](disnans:file/{posted})");
        sqlx::query("INSERT INTO users (id, login_name, display_name, created_at) VALUES ('u', 'u', 'u', 0)")
            .execute(&live).await.unwrap();
        sqlx::query(
            "INSERT INTO messages (id, author_id, body, created_at) VALUES ('m', 'u', ?, 0)",
        )
        .bind(&body)
        .execute(&live)
        .await
        .unwrap();
        for (id, name, message, is_library, deleted_at, created) in [
            (&library, "library.txt", None, true, None, 1),
            (&posted, "posted[1].txt", Some("m"), false, None, 2),
            (&private, "private.txt", None, false, None, 3),
            (&deleted, "deleted.txt", None, true, Some(1_i64), 4),
        ] {
            sqlx::query("INSERT INTO files (id, uploader_id, file_name, mime, size, created_at, message_id, library, deleted_at) VALUES (?, 'u', ?, 'text/plain', 3, ?, ?, ?, ?)")
                .bind(id).bind(name).bind(created).bind(message).bind(is_library).bind(deleted_at)
                .execute(&live).await.unwrap();
        }
        let img = image::DynamicImage::new_rgb8(8, 8);
        let webp = crate::image_proc::thumbnail(&img).unwrap().data;
        sqlx::query("UPDATE files SET mime = 'image/webp', has_thumb = 1, size = ? WHERE id = ?")
            .bind(webp.len() as i64)
            .bind(&library)
            .execute(&live)
            .await
            .unwrap();
        let snapshot = source.join("disnans.db");
        sqlx::query("VACUUM INTO ?")
            .bind(snapshot.to_str().unwrap())
            .execute(&live)
            .await
            .unwrap();
        let db_before = fs::read(&snapshot).unwrap();
        fs::write(files.join(&library), &webp).unwrap();
        fs::write(files.join(&private), b"pvt").unwrap();
        // A missing file after a successful first copy leaves no manifest.
        assert!(stage(&source, &dest).await.is_err());
        assert_eq!(
            fs::read(dest.join("disnans-attachments/library.txt")).unwrap(),
            webp
        );
        assert!(!dest.join(MANIFEST).exists());
        fs::write(files.join(&posted), b"msg").unwrap();
        assert_eq!(stage(&source, &dest).await.unwrap(), 2);
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(dest.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(manifest[0]["id"], library);
        assert_eq!(manifest[1]["id"], posted);
        assert_eq!(manifest[1]["path"], "attachments/posted_1_.txt");
        assert!(!dest.join("disnans-attachments/private.txt").exists());
        assert!(!dest.join("disnans-attachments/deleted.txt").exists());
        assert_eq!(stage(&source, &dest).await.unwrap(), 2);
        assert_eq!(fs::read(&snapshot).unwrap(), db_before);
        assert_eq!(fs::read(files.join(&private)).unwrap(), b"pvt");
        // Same-sized corruption is detected, not overwritten.
        fs::write(dest.join("disnans-attachments/posted_1_.txt"), b"bad").unwrap();
        assert!(stage(&source, &dest).await.is_err());
        assert_eq!(
            fs::read(dest.join("disnans-attachments/posted_1_.txt")).unwrap(),
            b"bad"
        );

        fs::write(dest.join("disnans-attachments/posted_1_.txt"), b"msg").unwrap();
        fs::copy(dest.join(MANIFEST), source.join(MANIFEST)).unwrap();
        live.close().await;
        check_http_rehearsal(source, &dest, &posted, &library).await;
    }

    async fn check_http_rehearsal(data_dir: PathBuf, share: &Path, posted: &str, image: &str) {
        use axum::body::{Body, to_bytes};
        use axum::extract::ConnectInfo;
        use axum::http::Request;
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let marker = share.join(crate::shared_storage::MARKER);
        fs::write(&marker, "disk-test\n").unwrap();
        fs::create_dir(share.join(crate::trash::NAMESPACE)).unwrap();
        fs::create_dir(share.join(crate::config::PUBLIC_DIR)).unwrap();
        let shared_storage = crate::shared_storage::SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap();
        let config = crate::config::Config {
            data_dir: data_dir.clone(),
            dev: true,
            image_max_edge: crate::image_proc::DEFAULT_MAX_EDGE,
            shared_storage,
            shared_mode: crate::config::SharedMode::ReadRehearsal,
            smb_group: None,
        };
        let (app, state) = crate::build(config, None).await.unwrap();
        assert!(
            crate::db::connect(&data_dir.join("disnans.db"))
                .await
                .is_err()
        );
        bind_manifest(&state.pool, &data_dir, share, "disk-test")
            .await
            .unwrap();
        sqlx::query("UPDATE files SET path = 'attachments/other.txt' WHERE id = ?")
            .bind(posted)
            .execute(&state.pool)
            .await
            .unwrap();
        let again = bind_manifest(&state.pool, &data_dir, share, "disk-test").await;
        assert!(again.is_err());
        let unchanged: String = sqlx::query_scalar("SELECT path FROM files WHERE id = ?")
            .bind(posted)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(unchanged, "attachments/other.txt");
        sqlx::query("UPDATE files SET path = 'attachments/posted_1_.txt' WHERE id = ?")
            .bind(posted)
            .execute(&state.pool)
            .await
            .unwrap();
        fs::remove_file(data_dir.join("files").join(posted)).unwrap();
        let get = |method: &'static str, uri: String| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let id_endpoint = format!("/api/files/{posted}");
        for uri in [
            id_endpoint.clone(),
            "/api/shared/attachments/posted_1_.txt".into(),
            "/dav/attachments/posted_1_.txt".into(),
        ] {
            let response = get("GET", uri).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(to_bytes(response.into_body(), 32).await.unwrap(), "msg");
        }
        let root = get("GET", "/api/shared".into()).await.unwrap();
        assert_eq!(root.status(), 200);
        let body = to_bytes(root.into_body(), 8192).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains(crate::shared_storage::MARKER));
        assert_eq!(
            get("POST", "/api/shared".into()).await.unwrap().status(),
            503
        );
        assert_eq!(
            get("PUT", "/dav/attachments/posted_1_.txt".into())
                .await
                .unwrap()
                .status(),
            405
        );
        let thumb_endpoint = format!("/api/files/{image}/thumb");
        let thumb = get("GET", thumb_endpoint.clone()).await.unwrap();
        assert_eq!(thumb.status(), 200);
        assert_eq!(thumb.headers()["content-type"], "image/webp");
        let thumb = to_bytes(thumb.into_body(), 4096).await.unwrap();
        let shared_thumb = get("GET", "/api/shared/attachments/library.txt?thumb=1".into())
            .await
            .unwrap();
        assert_eq!(shared_thumb.status(), 200);
        assert_eq!(
            to_bytes(shared_thumb.into_body(), 4096).await.unwrap(),
            thumb
        );
        assert_eq!(fs::read_dir(data_dir.join("thumbs")).unwrap().count(), 1);
        fs::remove_file(&marker).unwrap();
        for uri in [
            id_endpoint,
            thumb_endpoint,
            "/api/shared".into(),
            "/dav/".into(),
        ] {
            assert_eq!(get("GET", uri).await.unwrap().status(), 503);
        }
        fs::write(&marker, "disk-test\n").unwrap();
        check_mapped_trash(&state, &marker, share, posted).await;
        state.pool.close().await;
    }

    async fn check_mapped_trash(
        state: &crate::state::SharedState,
        marker: &Path,
        share: &Path,
        id: &str,
    ) {
        // The apps know the attachment as `attachments/`; its body is in `disnans-attachments/`.
        let relative = "attachments/posted_1_.txt";
        let body = share.join("disnans-attachments/posted_1_.txt");
        let entry = crate::trash::trash_attachment(state, id).await.unwrap();
        let blob = share
            .join(crate::trash::NAMESPACE)
            .join(&entry.id)
            .join("blob");
        assert!(!body.exists());
        assert_eq!(fs::read(&blob).unwrap(), b"msg");
        let mapped: Option<String> = sqlx::query_scalar("SELECT path FROM files WHERE id = ?")
            .bind(id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(mapped, None);

        fs::write(&body, b"new").unwrap();
        assert_eq!(
            crate::trash::restore(state, &entry.id)
                .await
                .unwrap_err()
                .status,
            409
        );
        assert_eq!(fs::read(&body).unwrap(), b"new");
        assert_eq!(fs::read(&blob).unwrap(), b"msg");
        fs::remove_file(&body).unwrap();
        assert_eq!(
            crate::trash::restore(state, &entry.id).await.unwrap(),
            relative
        );
        assert_eq!(crate::files::read_path(state, id).await.unwrap(), body);
        assert_eq!(fs::read(&body).unwrap(), b"msg");

        let interrupted = crate::trash::trash_attachment(state, id).await.unwrap();
        let blob = share
            .join(crate::trash::NAMESPACE)
            .join(&interrupted.id)
            .join("blob");
        sqlx::query("UPDATE shared_trash SET state = 'restoring' WHERE id = ?")
            .bind(&interrupted.id)
            .execute(&state.pool)
            .await
            .unwrap();
        crate::noreplace::rename_no_replace(&blob, &body).unwrap();
        fs::remove_file(marker).unwrap();
        assert!(crate::trash::recover(state).await.is_err());
        let pending: String = sqlx::query_scalar("SELECT state FROM shared_trash WHERE id = ?")
            .bind(&interrupted.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(pending, "restoring");
        fs::write(marker, "disk-test\n").unwrap();
        crate::trash::recover(state).await.unwrap();
        assert!(crate::trash::list(state).await.unwrap().is_empty());
        assert_eq!(crate::files::read_path(state, id).await.unwrap(), body);
        assert_eq!(fs::read(&body).unwrap(), b"msg");
        let purged = crate::trash::trash_attachment(state, id).await.unwrap();
        crate::trash::purge(state, &purged.id).await.unwrap();
        assert!(!body.exists());
        assert!(
            crate::store::files::get(&state.pool, id)
                .await
                .unwrap()
                .unwrap()
                .deleted_at
                .is_some()
        );
    }
}
