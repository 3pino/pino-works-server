//! Move a stopped server's library to the share: take the rollback generation, stage from it,
//! check the live database against the staged files, then mark the share ready.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::attachment_stage::{self, MANIFEST, checked_dir, regular, sync_dir};
use crate::config::{ATTACHMENTS_STORE, PUBLIC_DIR};
use crate::shared_storage::{MARKER, SharedStorage};
use crate::trash::NAMESPACE;

type CutoverError = Box<dyn std::error::Error + Send + Sync>;

/// `generation` must not exist; it keeps the original layout for a rollback. If it stopped after
/// the database was committed, running it again only restores the marker. If it stopped before,
/// run it again with a new `generation`. No attachment or shared file in `data` is removed.
pub async fn cutover(data: &Path, generation: &Path) -> Result<usize, CutoverError> {
    let storage = SharedStorage::from_vars(
        std::env::var("DISNANS_SHARED_DIR").ok(),
        std::env::var("DISNANS_SHARED_ID").ok(),
    )?
    .ok_or("Set DISNANS_SHARED_DIR and DISNANS_SHARED_ID")?;
    run(data, generation, &storage).await
}

pub(crate) async fn run(
    data: &Path,
    generation: &Path,
    storage: &SharedStorage,
) -> Result<usize, CutoverError> {
    let data = checked_dir(data)?;
    let share = checked_dir(storage.dir())?;
    if data.starts_with(&share) || share.starts_with(&data) {
        return Err("The data folder and the share must be disjoint".into());
    }
    let database = data.join("disnans.db");
    regular(&database)?;
    match committed_id(&database).await? {
        // The database is already bound; only the marker may be missing.
        Some(id) if id == storage.id() => {
            checked_dir(&share.join(ATTACHMENTS_STORE))?;
            checked_dir(&share.join(PUBLIC_DIR))?;
            checked_dir(&share.join(NAMESPACE))?;
            mark(storage, &share)?;
            return mapped_count(&database).await;
        }
        Some(_) => return Err("This database belongs to a different shared folder".into()),
        None => {}
    }

    crate::offline_backup::create_legacy(&data, generation).await?;
    let count = crate::share_stage::stage(generation, &share).await?;
    private_dir(&share.join(NAMESPACE))?;
    let staged = share.join(MANIFEST);
    let manifest = data.join(MANIFEST);
    fs::copy(&staged, &manifest)?;
    OpenOptions::new().write(true).open(&manifest)?.sync_all()?;
    sync_dir(&data)?;

    let pool = crate::db::connect_mapped(&database).await?;
    let bound = async {
        crate::share_stage::verify_staged_trash(&pool, share.join(NAMESPACE)).await?;
        attachment_stage::bind_manifest(&pool, &data, &share, storage.id()).await
    }
    .await;
    pool.close().await;
    bound?;
    mark(storage, &share)?;
    fs::remove_file(staged)?;
    sync_dir(&share)?;
    Ok(count)
}

async fn read_only(database: &Path) -> Result<SqliteConnection, sqlx::Error> {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(database)
            .read_only(true),
    )
    .await
}

async fn committed_id(database: &Path) -> Result<Option<String>, sqlx::Error> {
    let mut conn = read_only(database).await?;
    let table: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'shared_layout')",
    )
    .fetch_one(&mut conn)
    .await?;
    let id = if table {
        sqlx::query_scalar("SELECT shared_id FROM shared_layout WHERE slot = 1")
            .fetch_optional(&mut conn)
            .await?
    } else {
        None
    };
    conn.close().await?;
    Ok(id)
}

async fn mapped_count(database: &Path) -> Result<usize, CutoverError> {
    let mut conn = read_only(database).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM files WHERE path IS NOT NULL")
        .fetch_one(&mut conn)
        .await?;
    conn.close().await?;
    Ok(usize::try_from(count)?)
}

fn mark(storage: &SharedStorage, share: &Path) -> Result<(), CutoverError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(share.join(MARKER))
    {
        Ok(mut file) => {
            writeln!(file, "{}", storage.id())?;
            file.sync_all()?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    if !storage.check_marker(share) {
        return Err("The marker on the share has a different value".into());
    }
    sync_dir(share)?;
    Ok(())
}

/// Only the server reads the trash. On Linux this also masks any inherited ACL entry.
fn private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::attachments::{Naming, create};
    use crate::config::{Config, SharedMode};
    use crate::state::SharedState;
    use crate::store::users;

    async fn add(state: &SharedState, user: &str, name: &str, content: &[u8]) -> String {
        let upload = state.config.tmp_dir().join("upload");
        fs::write(&upload, content).unwrap();
        create(
            state,
            user,
            upload,
            name,
            "text/plain".into(),
            Naming::Exact,
            true,
        )
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    async fn cutover_keeps_a_rollback_and_the_server_starts_without_the_disk() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let share = temp.path().join("share");
        let generation = temp.path().join("rollback");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&share).unwrap();
        let storage = SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-test".into()),
        )
        .unwrap();
        let legacy = Config {
            data_dir: data.clone(),
            dev: true,
            image_max_edge: crate::image_proc::DEFAULT_MAX_EDGE,
            shared_storage: storage.clone(),
            shared_mode: SharedMode::Legacy,
            smb_group: None,
        };
        let external = Config {
            shared_mode: SharedMode::External,
            ..legacy.clone()
        };
        let storage = storage.unwrap();

        let (_, state) = crate::build(legacy.clone(), None).await.unwrap();
        let (user, _) = users::get_or_create(&state.pool, "cut@test", "Cut", None)
            .await
            .unwrap();
        let id = add(&state, &user.id, "old.txt", b"before").await;
        fs::write(state.config.shared_dir().join("note.txt"), b"note").unwrap();
        state.pool.close().await;

        // External mode is refused until the cutover ran.
        assert!(crate::build(external.clone(), None).await.is_err());

        assert_eq!(run(&data, &generation, &storage).await.unwrap(), 1);
        assert_eq!(
            fs::read(share.join("disnans-attachments/old.txt")).unwrap(),
            b"before"
        );
        assert_eq!(fs::read(share.join("public/note.txt")).unwrap(), b"note");
        assert!(!share.join(MANIFEST).exists());
        assert_eq!(
            fs::read(generation.join("files").join(&id)).unwrap(),
            b"before"
        );
        assert!(crate::db::connect(&data.join("disnans.db")).await.is_err());
        // Interrupted after the commit: the same command only restores the marker.
        fs::remove_file(share.join(MARKER)).unwrap();
        assert_eq!(run(&data, &generation, &storage).await.unwrap(), 1);
        assert!(storage.check_marker(&share));

        let (app, state) = crate::build(external.clone(), None).await.unwrap();
        let body = crate::files::read_path(&state, &id).await.unwrap();
        assert_eq!(body, share.join("disnans-attachments/old.txt"));
        // The root of the API is `public/`, where files may be made. The share root stays fixed.
        let put = Request::builder()
            .method("PUT")
            .uri("/api/shared/top.txt")
            .header("x-dev-user", "cut@test")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
            .body(Body::from("top"))
            .unwrap();
        assert_eq!(app.oneshot(put).await.unwrap().status(), 200);
        assert_eq!(fs::read(share.join("public/top.txt")).unwrap(), b"top");
        assert!(!share.join("top.txt").exists());
        crate::trash::trash_shared(&state, &user.id, &["top.txt".to_owned()])
            .await
            .unwrap();
        let row = crate::trash::ready_rows(&state).await.unwrap().remove(0);
        assert_eq!(
            crate::trash::restore(&state, &row.id).await.unwrap(),
            "top.txt"
        );
        assert!(share.join("public/top.txt").is_file());
        add(&state, &user.id, "new.txt", b"after").await;
        let ts = crate::backup::run(&state).await.unwrap();
        let copy = data.join("backup/generations").join(ts);
        assert_eq!(
            fs::read(copy.join("share/disnans-attachments/new.txt")).unwrap(),
            b"after"
        );
        assert_eq!(
            fs::read(copy.join("share/public/note.txt")).unwrap(),
            b"note"
        );
        assert!(copy.join("data/disnans.db").is_file());
        state.pool.close().await;

        // The disk is gone: the server starts, and only the shared routes are unavailable.
        fs::rename(&share, temp.path().join("unplugged")).unwrap();
        let (app, state) = crate::build(external, None).await.unwrap();
        let get = |uri: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .uri(uri)
                    .header("x-dev-user", "cut@test")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(get("/api/shared").await.unwrap().status(), 503);
        assert!(!share.exists());
        state.pool.close().await;
    }
}
