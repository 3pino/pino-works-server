//! Delete bodies on the share after their rows are gone (a deleted message). The intent commits
//! with the deletion; the file is removed afterwards, only if it still has the same contents.

use std::fs;
use std::io;

use sqlx::SqliteConnection;

use crate::attachment_change::digest;
use crate::attachment_names::portable;
use crate::attachments::path_of;
use crate::error::{AppError, AppResult};
use crate::files;
use crate::safe_fs::sync_dir;
use crate::state::AppState;

/// A body that may exist on the share, read before its row is deleted.
pub(crate) struct Body {
    pub(crate) name: String,
    pub(crate) digest: [u8; 32],
}

/// `None` when nothing of this attachment can be on the share. A pending publication counts: the
/// copy may have finished without the database commit.
///
/// Refused while an edit is pending: the names in the database may not hold their own contents.
pub(crate) async fn locate(
    state: &AppState,
    conn: &mut SqliteConnection,
    id: &str,
) -> AppResult<Option<Body>> {
    crate::attachment_change::ensure_idle(&mut *conn).await?;
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT f.path, j.name FROM files f
         LEFT JOIN attachment_publication j ON j.file_id = f.id WHERE f.id = ?",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    let (name, source) = match row {
        Some((Some(path), _)) => {
            let name = path
                .strip_prefix("attachments/")
                .filter(|name| portable(name) == *name)
                .ok_or_else(|| AppError::internal("Invalid attachment path in database"))?
                .to_owned();
            crate::shared_storage::require_ready(&state.config).await?;
            let source = state.config.attachments_dir().join(&name);
            (name, source)
        }
        Some((None, Some(name))) => (name, files::file_path(&state.config, id)),
        _ => return Ok(None),
    };
    let found = tokio::task::spawn_blocking(move || digest(&source, None))
        .await
        .map_err(AppError::internal)?;
    match found {
        Ok(digest) => Ok(Some(Body { name, digest })),
        // Nothing to delete. The row can still go.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(AppError::internal(e)),
    }
}

/// Call in the transaction that deletes the row.
pub(crate) async fn record(conn: &mut SqliteConnection, body: &Body) -> sqlx::Result<()> {
    // A name can only be reused after its earlier removal finished.
    sqlx::query("INSERT INTO attachment_removal (name, digest) VALUES (?, ?)")
        .bind(&body.name)
        .bind(body.digest.as_slice())
        .execute(conn)
        .await?;
    Ok(())
}

/// Delete the recorded bodies. The caller holds the write lock, or no route is open yet.
pub(crate) async fn recover(state: &AppState) -> AppResult<()> {
    // A rename or a restore can take a name once its file is gone: nothing is left to delete there
    sqlx::query(
        "DELETE FROM attachment_removal WHERE EXISTS(SELECT 1 FROM files
         WHERE path = 'attachments/' || attachment_removal.name AND deleted_at IS NULL)",
    )
    .execute(&state.pool)
    .await?;
    let entries: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT name, digest FROM attachment_removal ORDER BY name")
            .fetch_all(&state.pool)
            .await?;
    if entries.is_empty() {
        return Ok(());
    }
    // A pending edit has put files on the share which the database does not show yet
    crate::attachment_change::ensure_idle(&mut *state.pool.acquire().await?).await?;
    crate::shared_storage::require_ready(&state.config).await?;
    let storage = state.config.storage();
    for (name, expected) in entries {
        if portable(&name) != name {
            return Err(AppError::internal("Invalid attachment removal entry"));
        }
        let io_guard = state.publication_io().await;
        let (storage_for, target) = (storage.clone(), name.clone());
        let removed = tokio::task::spawn_blocking(move || -> AppResult<bool> {
            let _io_guard = io_guard;
            let (_root, bodies) = storage_for.pin_attachments()?;
            let path = bodies.path().join(&target);
            match digest(&path, None) {
                Ok(found) if found.as_slice() == expected => {
                    fs::remove_file(&path).map_err(AppError::internal)?;
                    sync_dir(bodies.path()).map_err(AppError::internal)?;
                    Ok(true)
                }
                Ok(_) => Ok(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(e) => Err(AppError::internal(e)),
            }
        })
        .await
        .map_err(AppError::internal)??;
        crate::shared_storage::require_ready(&state.config).await?;
        if !removed {
            tracing::warn!(name = %name, "Kept a file that differs from the deleted attachment");
        }
        sqlx::query("DELETE FROM attachment_removal WHERE name = ?")
            .bind(&name)
            .execute(&state.pool)
            .await?;
        state
            .hub
            .broadcast(&disnans_shared::ServerEvent::FilesChanged {
                path: path_of(&name),
            });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::attachment_publication::tests::prepare;
    use crate::attachments::{Naming, create};
    use crate::chat::{self, Actor, SendMessage};
    use crate::state::SharedState;
    use crate::store::users;

    async fn post(
        state: &SharedState,
        user: &disnans_shared::User,
        name: &str,
    ) -> (String, String) {
        let upload = state.config.tmp_dir().join("upload");
        fs::write(&upload, b"abc").unwrap();
        let row = create(
            state,
            &user.id,
            upload,
            name,
            "text/plain".into(),
            Naming::Unique,
            false,
        )
        .await
        .unwrap();
        let actor = Actor { user, conn: None };
        let message = SendMessage {
            client_id: name.into(),
            body: "upload".into(),
            attachment_ids: vec![row.id.clone()],
            reply_to: None,
            silent: true,
        };
        chat::send_message(state, &actor, message).await.unwrap();
        let message: String = sqlx::query_scalar("SELECT message_id FROM files WHERE id = ?")
            .bind(&row.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        (row.id, message)
    }

    async fn journaled(state: &SharedState) -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM attachment_removal)
                  + (SELECT count(*) FROM attachment_publication)",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_removal_left_over_does_not_delete_a_name_in_use() {
        let temp = tempfile::tempdir().unwrap();
        let (state, share) = prepare(temp.path()).await;
        let (user, _) = users::get_or_create(&state.pool, "del@test", "Del", None)
            .await
            .unwrap();
        post(&state, &user, "kept.txt").await;
        let path = share.join("disnans-attachments/kept.txt");
        // A removal of an earlier file of that name, which was not cleared
        let left = super::Body {
            name: "kept.txt".into(),
            digest: digest(&path, None).unwrap(),
        };
        record(&mut state.pool.acquire().await.unwrap(), &left)
            .await
            .unwrap();
        recover(&state).await.unwrap();
        assert!(path.is_file());
        assert_eq!(journaled(&state).await, 0);
        state.pool.close().await;
    }

    #[tokio::test]
    async fn deleting_a_message_removes_only_its_own_body_and_writes_survive_a_restart() {
        let temp = tempfile::tempdir().unwrap();
        let (state, share) = prepare(temp.path()).await;
        let (user, _) = users::get_or_create(&state.pool, "del@test", "Del", None)
            .await
            .unwrap();
        let actor = Actor {
            user: &user,
            conn: None,
        };
        let bodies = share.join("disnans-attachments");
        let marker = share.join(crate::shared_storage::MARKER);

        let (_, message) = post(&state, &user, "gone.txt").await;
        assert!(bodies.join("gone.txt").is_file());
        fs::remove_file(&marker).unwrap();
        let err = chat::delete_message(&state, &actor, &message)
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert!(bodies.join("gone.txt").is_file());
        fs::write(&marker, "disk-test\n").unwrap();
        chat::delete_message(&state, &actor, &message)
            .await
            .unwrap();
        assert!(!bodies.join("gone.txt").exists());
        assert_eq!(journaled(&state).await, 0);

        // A publication that collided with another file: deleting the post keeps that file.
        fs::write(bodies.join("taken.txt"), b"not ours").unwrap();
        let (id, message) = post(&state, &user, "taken.txt").await;
        assert_eq!(journaled(&state).await, 1);
        chat::delete_message(&state, &actor, &message)
            .await
            .unwrap();
        assert_eq!(fs::read(bodies.join("taken.txt")).unwrap(), b"not ours");
        assert_eq!(journaled(&state).await, 0);
        assert!(!crate::files::file_path(&state.config, &id).exists());

        // Writes through HTTP. A partial PUT, which would change the current body on the share, is refused.
        let app = crate::routes::router(state.clone());
        let send = |method: &'static str, range: Option<&'static str>, body: &'static str| {
            let mut request = Request::builder()
                .method(method)
                .uri("/dav/attachments/lib.txt")
                .header("content-length", body.len());
            if let Some(range) = range {
                request = request.header("content-range", range);
            }
            app.clone().oneshot(
                request
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        assert_eq!(send("PUT", None, "library").await.unwrap().status(), 201);
        let partial = send("PUT", Some("bytes 0-1/7"), "LI").await.unwrap();
        assert_eq!(partial.status(), 409);
        assert_eq!(fs::read(bodies.join("lib.txt")).unwrap(), b"library");
        let read = send("GET", None, "").await.unwrap();
        assert_eq!(to_bytes(read.into_body(), 32).await.unwrap(), "library");

        // A move does not replace its target, and DELETE keeps the body in the trash.
        post(&state, &user, "other.txt").await;
        let response = app.clone().oneshot(
            Request::builder()
                .method("MOVE")
                .uri("/dav/attachments/other.txt")
                .header("destination", "/dav/attachments/lib.txt")
                .header("overwrite", "T")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
                .body(Body::empty())
                .unwrap(),
        );
        let moved = response.await.unwrap();
        assert_eq!(moved.status(), 409);
        assert_eq!(fs::read(bodies.join("lib.txt")).unwrap(), b"library");
        assert_eq!(fs::read(bodies.join("other.txt")).unwrap(), b"abc");
        assert_eq!(send("DELETE", None, "").await.unwrap().status(), 204);
        assert!(!bodies.join("lib.txt").exists());
        let trashed = crate::trash::list(&state).await.unwrap();
        assert_eq!(trashed[0].original_path, "attachments/lib.txt");
        assert_eq!(journaled(&state).await, 0);
        assert_eq!(send("PUT", None, "LIbrary").await.unwrap().status(), 201);

        // The bound database does not start without its shared folder.
        let config = state.config.clone();
        state.pool.close().await;
        let unconfigured = crate::config::Config {
            shared_storage: None,
            ..config.clone()
        };
        assert!(crate::build(unconfigured, None).await.is_err());
        let (_, again) = crate::build(config, None).await.unwrap();
        assert_eq!(journaled(&again).await, 0);
        assert_eq!(fs::read(bodies.join("lib.txt")).unwrap(), b"LIbrary");
        again.pool.close().await;
    }
}
