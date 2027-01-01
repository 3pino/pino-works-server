//! Edit an external attachment without changing its ID. A committed intent is replayable
//! across the filesystem/SQLite boundary. Only the verified old body of a same-name PUT
//! can be overwritten. A MOVE never overwrites an unrelated file: the attachment which it
//! replaces is part of the same intent, and its body is kept until the database has changed.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use crate::attachment_names::{name_key, portable};
use crate::attachments::{exists, path_of};
use crate::error::{AppError, AppResult};
use crate::files::Stored;
use crate::noreplace::rename_no_replace;
use crate::safe_fs::{regular, sync_dir};
use crate::shared_storage::{SharedStorage, require_ready, unavailable};
use crate::state::AppState;
use crate::store::files::{self as store, Content};

#[derive(Deserialize, Serialize)]
struct Edit {
    work: String,
    from: String,
    to: String,
    old: [u8; 32],
    replacement: Option<Replacement>,
    /// The attachment which held `to`. An intent written without this replaces nothing.
    #[serde(default)]
    replaced: Option<Replaced>,
}

#[derive(Deserialize, Serialize)]
struct Replaced {
    id: String,
    /// Name and digest of its body on the share, if it has one there
    body: Option<(String, [u8; 32])>,
}

#[derive(Deserialize, Serialize)]
struct Replacement {
    mime: String,
    size: i64,
    width: Option<i64>,
    height: Option<i64>,
    has_thumb: bool,
    digest: [u8; 32],
}

/// The caller holds the server's write lock. Pending edits must be replayed before changing
/// another attachment or reusing one of the two names in a different operation.
pub(crate) async fn ensure_idle(conn: &mut SqliteConnection) -> AppResult<()> {
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM attachment_change)")
        .fetch_one(conn)
        .await?;
    if pending { Err(unavailable()) } else { Ok(()) }
}

/// `replacing` is the other attachment which holds `name`, and is removed by this edit.
pub(crate) async fn edit(
    state: &AppState,
    id: &str,
    name: Option<&str>,
    input: Option<(PathBuf, Stored)>,
    replacing: Option<&str>,
) -> AppResult<()> {
    require_ready(&state.config).await?;
    let mut conn = state.pool.acquire().await?;
    ensure_idle(&mut conn).await?;
    let (relative, size): (Option<String>, i64) =
        sqlx::query_as("SELECT path, size FROM files WHERE id = ? AND deleted_at IS NULL")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    let from = relative
        .as_deref()
        .and_then(|path| path.strip_prefix("attachments/"))
        .filter(|name| portable(name) == *name)
        .ok_or_else(unavailable)?;
    let to = name.unwrap_or(from);
    if portable(to) != to {
        return Err(AppError::bad_request_with(
            "invalid_name",
            "この名前は使用できません",
        ));
    }
    if from == to && input.is_none() {
        return Ok(());
    }
    let others: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT file_name, path FROM files WHERE deleted_at IS NULL AND id <> ? AND id IS NOT ?",
    )
    .bind(id)
    .bind(replacing)
    .fetch_all(&mut *conn)
    .await?;
    let key = name_key(to);
    if others.iter().any(|(alias, path)| {
        name_key(alias) == key
            || path
                .as_deref()
                .and_then(|p| p.strip_prefix("attachments/"))
                .is_some_and(|name| name_key(name) == key)
    }) {
        return Err(exists());
    }
    let from = from.to_owned();
    let to = to.to_owned();
    let replaced = match replacing {
        Some(other) => Some(Replaced {
            id: other.to_owned(),
            body: crate::attachment_removal::locate(state, &mut conn, other)
                .await?
                .map(|body| (body.name, body.digest)),
        }),
        None => None,
    };
    let storage = state.config.storage();
    let io_guard = state.publication_io().await;
    let (edit, io_guard) = tokio::task::spawn_blocking(move || {
        prepare(&storage, from, to, size, input, replaced).map(|edit| (edit, io_guard))
    })
    .await
    .map_err(AppError::internal)??;
    require_ready(&state.config).await?;
    let plan = serde_json::to_string(&edit).map_err(AppError::internal)?;
    sqlx::query("INSERT INTO attachment_change (slot, file_id, plan) VALUES (1, ?, ?)")
        .bind(id)
        .bind(plan)
        .execute(&mut *conn)
        .await?;
    drop(conn);
    // The intent is durable. If interrupted, keep the journal and all remaining bodies.
    finish(state, id, edit, io_guard).await
}

/// Called at startup with no routes open, or with the write lock held.
pub async fn recover(state: &AppState) -> AppResult<()> {
    let entry: Option<(String, String)> =
        sqlx::query_as("SELECT file_id, plan FROM attachment_change WHERE slot = 1")
            .fetch_optional(&state.pool)
            .await?;
    if let Some((id, plan)) = entry {
        let io_guard = state.publication_io().await;
        let edit = serde_json::from_str(&plan).map_err(AppError::internal)?;
        finish(state, &id, edit, io_guard).await?;
    }
    Ok(())
}

async fn finish(
    state: &AppState,
    id: &str,
    edit: Edit,
    io_guard: tokio::sync::OwnedMutexGuard<()>,
) -> AppResult<()> {
    require_ready(&state.config).await?;
    let storage = state.config.storage();
    if ulid::Ulid::from_string(&edit.work).is_err()
        || portable(&edit.from) != edit.from
        || portable(&edit.to) != edit.to
    {
        return Err(AppError::internal("Invalid attachment edit plan"));
    }
    let current: Option<String> =
        sqlx::query_scalar("SELECT path FROM files WHERE id = ? AND deleted_at IS NULL")
            .bind(id)
            .fetch_one(&state.pool)
            .await?;
    if current.as_deref() != Some(&path_of(&edit.from)) {
        return Err(AppError::internal(
            "Attachment edit no longer matches the database",
        ));
    }
    let (edit, storage, _io_guard) = tokio::task::spawn_blocking(move || {
        apply(&storage, &edit).map(|()| (edit, storage, io_guard))
    })
    .await
    .map_err(AppError::internal)??;
    require_ready(&state.config).await?;
    if edit.replacement.is_some() {
        // Do this before the commit, so restarting after a power loss cannot use stale bytes.
        let thumb = crate::files::thumb_path(&state.config, id);
        match tokio::fs::remove_file(thumb).await {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(AppError::internal(err)),
        }
    }
    let mut tx = state.pool.begin().await?;
    // First, as its name has to be free for this attachment
    if let Some(replaced) = &edit.replaced {
        crate::attachments::remove_row(&mut tx, &replaced.id).await?;
    }
    if let Some(new) = &edit.replacement {
        store::set_content(
            &mut tx,
            id,
            &Content {
                file_name: &edit.to,
                mime: &new.mime,
                size: new.size,
                width: new.width,
                height: new.height,
                has_thumb: new.has_thumb,
            },
        )
        .await?;
    } else {
        store::set_name(&mut tx, id, &edit.to).await?;
    }
    let path = path_of(&edit.to);
    sqlx::query("UPDATE files SET path = ? WHERE id = ?")
        .bind(&path)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM attachment_change WHERE slot = 1 AND file_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Some(replaced) = edit.replaced {
        crate::files::remove_stored(&state.config, &[replaced.id]).await;
    }
    let work = edit.work;
    let cleanup = tokio::task::spawn_blocking(move || -> AppResult<()> {
        let (root, _) = storage.pin_attachments()?;
        fs::remove_dir_all(scratch(root.path(), &work)).map_err(AppError::internal)
    })
    .await;
    if !matches!(cleanup, Ok(Ok(()))) {
        tracing::warn!(file = %id, "Attachment edit completed; scratch cleanup was deferred");
    }
    for name in std::iter::once(&edit.from).chain((edit.to != edit.from).then_some(&edit.to)) {
        state
            .hub
            .broadcast(&disnans_shared::ServerEvent::FilesChanged {
                path: path_of(name),
            });
    }
    Ok(())
}

fn scratch(root: &Path, id: &str) -> PathBuf {
    root.join(format!(".disnans-edit-{id}"))
}

fn prepare(
    storage: &SharedStorage,
    from: String,
    to: String,
    size: i64,
    input: Option<(PathBuf, Stored)>,
    mut replaced: Option<Replaced>,
) -> AppResult<Edit> {
    let (root, bodies) = storage.pin_attachments()?;
    // Only a file which still is the body of the replaced attachment gets out of the way
    if let Some(replaced) = &mut replaced
        && let Some((name, expected)) = &replaced.body
    {
        let ours = match digest(&bodies.path().join(name), None) {
            Ok(found) => &found == expected,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(AppError::internal(err)),
        };
        if !ours {
            replaced.body = None;
        }
    }
    let leaving = replaced
        .as_ref()
        .and_then(|replaced| replaced.body.as_ref())
        .map(|(name, _)| name.as_str());
    let entries = names(bodies.path(), &from, &to, leaving).map_err(edit_error)?;
    if !entries.from {
        return Err(unavailable());
    }
    if from != to && entries.to {
        return Err(exists());
    }
    let old = digest(&bodies.path().join(&from), Some(size)).map_err(AppError::internal)?;
    let work = crate::db::new_id();
    let dir = scratch(root.path(), &work);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(AppError::internal)?;
    let replacement = match input {
        Some((source, stored)) => {
            let next = dir.join("next");
            crate::attachment_publication::copy_verified(&source, &dir, &next, stored.size)
                .map_err(AppError::internal)?;
            let size = i64::try_from(stored.size).map_err(AppError::internal)?;
            Some(Replacement {
                mime: stored.mime,
                size,
                width: stored.width.map(i64::from),
                height: stored.height.map(i64::from),
                has_thumb: stored.has_thumb,
                digest: digest(&next, Some(size)).map_err(AppError::internal)?,
            })
        }
        None => None,
    };
    sync_dir(root.path()).map_err(AppError::internal)?;
    Ok(Edit {
        work,
        from,
        to,
        old,
        replacement,
        replaced,
    })
}

fn apply(storage: &SharedStorage, edit: &Edit) -> AppResult<()> {
    let (root, bodies) = storage.pin_attachments()?;
    let dir = crate::shared_storage::PinnedDirectory::open(&scratch(root.path(), &edit.work))
        .map_err(AppError::internal)?;
    apply_at(bodies.path(), dir.path(), edit).map_err(edit_error)
}

fn edit_error(err: io::Error) -> AppError {
    if err.kind() == io::ErrorKind::AlreadyExists {
        exists()
    } else {
        AppError::internal(err)
    }
}

fn apply_at(bodies: &Path, work: &Path, edit: &Edit) -> io::Result<()> {
    if let Some((name, expected)) = edit.replaced.as_ref().and_then(|r| r.body.as_ref()) {
        let kept = work.join("replaced");
        // This moves before anything else, so the source is untouched while it is still to do
        if !has_file(&kept)? {
            let current = bodies.join(name);
            check(&current, expected)?;
            rename_no_replace(&current, &kept)?;
            sync_dir(work)?;
            sync_dir(bodies)?;
        }
    }
    let listed = names(bodies, &edit.from, &edit.to, None)?;
    let from = bodies.join(&edit.from);
    let to = bodies.join(&edit.to);
    let next = work.join("next");
    let previous = work.join("previous");
    let expected = edit
        .replacement
        .as_ref()
        .map_or(&edit.old, |new| &new.digest);
    let next_here = has_file(&next)?;
    let saved = has_file(&previous)?;
    if let Some(new) = &edit.replacement
        && next_here
    {
        check(&next, &new.digest)?;
    }
    if edit.from == edit.to {
        if !listed.from || saved || edit.replacement.is_none() {
            return Err(io::Error::other("Invalid same-name attachment edit state"));
        }
        if next_here {
            check(&from, &edit.old)?;
            fs::rename(&next, &from)?;
        }
    } else {
        if listed.from {
            if listed.to || saved || next_here != edit.replacement.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Attachment edit collision",
                ));
            }
            check(&from, &edit.old)?;
            rename_no_replace(&from, &previous)?;
            // Support case-only changes on case-insensitive filesystems. If interrupted at this
            // point, the saved old body is authoritative and neither public name exists.
            sync_dir(work)?;
            sync_dir(bodies)?;
        }
        if !listed.to {
            check(&previous, &edit.old)?;
            if edit.replacement.is_some() && !next_here {
                return Err(io::Error::other("Replacement body is missing"));
            }
            let source = if edit.replacement.is_some() {
                &next
            } else {
                &previous
            };
            rename_no_replace(source, &to)?;
        } else if next_here || saved != edit.replacement.is_some() {
            return Err(io::Error::other("Ambiguous attachment edit state"));
        }
    }
    check(&to, expected)?;
    sync_dir(bodies)?;
    sync_dir(work)
}

#[derive(Default)]
struct Names {
    from: bool,
    to: bool,
}

/// Inspect exact spelling, even on Windows. Reject a third name with the same portable key.
/// `leaving` is not looked at: it moves away before the edit.
fn names(dir: &Path, from: &str, to: &str, leaving: Option<&str>) -> io::Result<Names> {
    let mut names = Names::default();
    let key = name_key(to);
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if leaving.is_some_and(|leaving| name == leaving) {
            continue;
        }
        if name == from {
            names.from = true;
        } else if name == to {
            names.to = true;
        } else if name.to_str().is_some_and(|other| name_key(other) == key) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Attachment name collision",
            ));
        }
    }
    Ok(names)
}

fn has_file(path: &Path) -> io::Result<bool> {
    match regular(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn check(path: &Path, expected: &[u8; 32]) -> io::Result<()> {
    if &digest(path, None)? == expected {
        Ok(())
    } else {
        Err(io::Error::other(
            "Attachment contents do not match the edit plan",
        ))
    }
}

pub(crate) fn digest(path: &Path, size: Option<i64>) -> io::Result<[u8; 32]> {
    let meta = regular(path)?;
    if size.is_some_and(|size| u64::try_from(size) != Ok(meta.len())) {
        return Err(io::Error::other("Attachment size does not match"));
    }
    let mut f = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 32 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment_publication::tests::prepare as test_storage;
    use crate::attachments::{Naming, create, rename, replace};
    use crate::chat::{self, Actor, SendMessage};
    use crate::state::SharedState;
    use crate::store::users;

    #[tokio::test]
    async fn edit_preserves_id_and_replays_the_two_disk_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let (state, share) = test_storage(temp.path()).await;
        let (person, _) = users::get_or_create(&state.pool, "edit@test", "Edit", None)
            .await
            .unwrap();
        let upload = state.config.tmp_dir().join("input");
        fs::write(&upload, b"abc").unwrap();
        let row = create(
            &state,
            &person.id,
            upload.clone(),
            "One.txt",
            "text/plain".into(),
            Naming::Exact,
            true,
        )
        .await
        .unwrap();
        let bodies = share.join("disnans-attachments");
        let from = bodies.join("One.txt");
        let occupied = bodies.join("Occupied.txt");
        fs::write(&occupied, b"bad").unwrap();
        let err = rename(&state, &row.id, "occupied.txt", true)
            .await
            .unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(fs::read(occupied).unwrap(), b"bad");
        assert_eq!(fs::read(&from).unwrap(), b"abc");

        let storage = state.config.shared_storage.as_ref().unwrap();
        let edit = prepare(storage, "One.txt".into(), "one.txt".into(), 3, None, None).unwrap();
        record(&state, &row.id, &edit).await;
        // Stop while the case-only rename is between its two no-replace moves.
        let work = scratch(&share, &edit.work);
        rename_no_replace(&from, &work.join("previous")).unwrap();
        assert_eq!(
            crate::files::read_path(&state, &row.id)
                .await
                .unwrap_err()
                .status,
            503
        );
        let marker = share.join(crate::shared_storage::MARKER);
        fs::remove_file(&marker).unwrap();
        assert!(recover(&state).await.is_err());
        assert_eq!(fs::read(work.join("previous")).unwrap(), b"abc");
        fs::write(&marker, "disk-test\n").unwrap();
        recover(&state).await.unwrap();
        assert!(!work.exists());
        let now = crate::files::read_path(&state, &row.id).await.unwrap();
        assert_eq!(now, bodies.join("one.txt"));
        assert_eq!(fs::read(now).unwrap(), b"abc");

        fs::write(&upload, b"replacement").unwrap();
        let updated = replace(&state, &row.id, upload.clone(), None, "text/plain".into())
            .await
            .unwrap();
        assert_eq!(updated.id, row.id);
        assert_eq!(updated.size, 11);
        assert_eq!(fs::read(bodies.join("one.txt")).unwrap(), b"replacement");

        let content = Stored {
            file_name: "次.txt".into(),
            mime: "text/plain".into(),
            size: 3,
            width: None,
            height: None,
            has_thumb: false,
        };
        fs::write(&upload, b"new").unwrap();
        let edit = prepare(
            storage,
            "one.txt".into(),
            "次.txt".into(),
            11,
            Some((upload, content)),
            None,
        )
        .unwrap();
        record(&state, &row.id, &edit).await;
        // Stop after the new file reaches disk but before file metadata is committed.
        apply(storage, &edit).unwrap();
        let work = scratch(&share, &edit.work);
        assert_eq!(fs::read(work.join("previous")).unwrap(), b"replacement");
        assert_eq!(fs::read(bodies.join("次.txt")).unwrap(), b"new");
        recover(&state).await.unwrap();
        recover(&state).await.unwrap();
        assert!(!work.exists());
        assert!(!bodies.join("one.txt").exists());
        let updated = store::get(&state.pool, &row.id).await.unwrap().unwrap();
        assert_eq!(updated.file_name, "次.txt");
        assert_eq!(updated.size, 3);
        assert_eq!(
            crate::files::read_path(&state, &row.id).await.unwrap(),
            bodies.join("次.txt")
        );
        state.pool.close().await;
    }

    #[tokio::test]
    async fn a_replacing_rename_replays_after_a_stop() {
        // Stopped after the replaced body made way, or after both bodies moved
        for moved in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (state, share) = test_storage(temp.path()).await;
            let (person, _) = users::get_or_create(&state.pool, "edit@test", "Edit", None)
                .await
                .unwrap();
            let mut ids = Vec::new();
            for (name, body) in [("One.txt", "abc"), ("Two.txt", "other")] {
                let upload = state.config.tmp_dir().join("input");
                fs::write(&upload, body).unwrap();
                let row = create(
                    &state,
                    &person.id,
                    upload,
                    name,
                    "text/plain".into(),
                    Naming::Exact,
                    true,
                )
                .await
                .unwrap();
                ids.push(row.id);
            }
            let (one, two) = (&ids[0], &ids[1]);
            let bodies = share.join("disnans-attachments");
            let storage = state.config.shared_storage.as_ref().unwrap();
            let replaced = Replaced {
                id: two.clone(),
                body: Some((
                    "Two.txt".into(),
                    digest(&bodies.join("Two.txt"), None).unwrap(),
                )),
            };
            let edit = prepare(
                storage,
                "One.txt".into(),
                "Two.txt".into(),
                3,
                None,
                Some(replaced),
            )
            .unwrap();
            record(&state, one, &edit).await;
            let work = scratch(&share, &edit.work);
            if moved {
                apply(storage, &edit).unwrap();
            } else {
                rename_no_replace(&bodies.join("Two.txt"), &work.join("replaced")).unwrap();
            }
            // Both contents are still on the share
            assert_eq!(fs::read(work.join("replaced")).unwrap(), b"other");
            recover(&state).await.unwrap();
            assert!(!work.exists());
            assert!(!bodies.join("One.txt").exists());
            assert_eq!(fs::read(bodies.join("Two.txt")).unwrap(), b"abc");
            assert!(store::get(&state.pool, two).await.unwrap().is_none());
            assert_eq!(
                crate::files::read_path(&state, one).await.unwrap(),
                bodies.join("Two.txt")
            );
            state.pool.close().await;
        }
    }

    async fn record(state: &AppState, id: &str, edit: &Edit) {
        sqlx::query("INSERT INTO attachment_change (slot, file_id, plan) VALUES (1, ?, ?)")
            .bind(id)
            .bind(serde_json::to_string(edit).unwrap())
            .execute(&state.pool)
            .await
            .unwrap();
    }

    struct Stopped {
        state: SharedState,
        bodies: PathBuf,
        user: disnans_shared::User,
        source: String,
        replaced: String,
        message: String,
    }

    /// A rename of "One.txt" (abc) over the posted "Two.txt" (other), stopped after the replaced
    /// body made way, or (`moved`) after both bodies moved. Without `published`, the copy of
    /// "Two.txt" is on the share but its publication is not committed yet.
    async fn stopped_replacing_rename(root: &Path, published: bool, moved: bool) -> Stopped {
        let (state, share) = test_storage(root).await;
        let (user, _) = users::get_or_create(&state.pool, "edit@test", "Edit", None)
            .await
            .unwrap();
        let bodies = share.join("disnans-attachments");
        let mut ids = Vec::new();
        for (name, body, library) in [("One.txt", "abc", true), ("Two.txt", "other", false)] {
            let upload = state.config.tmp_dir().join("input");
            fs::write(&upload, body).unwrap();
            let row = create(
                &state,
                &user.id,
                upload,
                name,
                "text/plain".into(),
                Naming::Exact,
                library,
            )
            .await
            .unwrap();
            ids.push(row.id);
        }
        let [source, replaced]: [String; 2] = ids.try_into().unwrap();
        if !published {
            // Another file in the way keeps the publication pending
            fs::write(bodies.join("Two.txt"), "bad").unwrap();
        }
        let actor = Actor {
            user: &user,
            conn: None,
        };
        let post = SendMessage {
            client_id: "1".into(),
            body: "post".into(),
            attachment_ids: vec![replaced.clone()],
            reply_to: None,
            silent: true,
        };
        chat::send_message(&state, &actor, post).await.unwrap();
        if !published {
            fs::write(bodies.join("Two.txt"), "other").unwrap();
        }
        let message: String = sqlx::query_scalar("SELECT message_id FROM files WHERE id = ?")
            .bind(&replaced)
            .fetch_one(&state.pool)
            .await
            .unwrap();

        let storage = state.config.shared_storage.as_ref().unwrap();
        let body = digest(&bodies.join("Two.txt"), None).unwrap();
        let plan = Replaced {
            id: replaced.clone(),
            body: Some(("Two.txt".into(), body)),
        };
        let edit = prepare(
            storage,
            "One.txt".into(),
            "Two.txt".into(),
            3,
            None,
            Some(plan),
        )
        .unwrap();
        record(&state, &source, &edit).await;
        if moved {
            apply(storage, &edit).unwrap();
        } else {
            let kept = scratch(&share, &edit.work).join("replaced");
            rename_no_replace(&bodies.join("Two.txt"), &kept).unwrap();
        }
        Stopped {
            state,
            bodies,
            user,
            source,
            replaced,
            message,
        }
    }

    #[tokio::test]
    async fn the_replaced_message_cannot_be_deleted_in_the_middle_of_an_edit() {
        let temp = tempfile::tempdir().unwrap();
        let stopped = stopped_replacing_rename(temp.path(), true, true).await;
        let actor = Actor {
            user: &stopped.user,
            conn: None,
        };
        let to = stopped.bodies.join("Two.txt");
        let deleted = chat::delete_message(&stopped.state, &actor, &stopped.message).await;
        assert_eq!(fs::read(&to).unwrap(), b"abc");
        assert_eq!(deleted.unwrap_err().status, 503);
        recover(&stopped.state).await.unwrap();
        chat::delete_message(&stopped.state, &actor, &stopped.message)
            .await
            .unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"abc");
        assert_eq!(
            crate::files::read_path(&stopped.state, &stopped.source)
                .await
                .unwrap(),
            to
        );
        stopped.state.pool.close().await;
    }

    #[tokio::test]
    async fn the_replaced_attachment_is_not_served_in_the_middle_of_an_edit() {
        let temp = tempfile::tempdir().unwrap();
        let stopped = stopped_replacing_rename(temp.path(), true, true).await;
        // Its name already holds the source's content
        let read = crate::files::read_path(&stopped.state, &stopped.replaced).await;
        assert_eq!(read.unwrap_err().status, 503);
        stopped.state.pool.close().await;
    }

    #[tokio::test]
    async fn a_pending_publication_waits_for_the_edit() {
        let temp = tempfile::tempdir().unwrap();
        let stopped = stopped_replacing_rename(temp.path(), false, false).await;
        let to = stopped.bodies.join("Two.txt");
        let retried = crate::attachment_publication::recover(&stopped.state).await;
        assert!(!to.exists());
        assert!(retried.is_err());
        recover(&stopped.state).await.unwrap();
        crate::attachment_publication::recover(&stopped.state)
            .await
            .unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"abc");
        stopped.state.pool.close().await;
    }

    #[tokio::test]
    async fn a_removal_waits_for_the_edit() {
        let temp = tempfile::tempdir().unwrap();
        let (state, share) = test_storage(temp.path()).await;
        let (user, _) = users::get_or_create(&state.pool, "edit@test", "Edit", None)
            .await
            .unwrap();
        let upload = state.config.tmp_dir().join("input");
        fs::write(&upload, b"abc").unwrap();
        let row = create(
            &state,
            &user.id,
            upload,
            "One.txt",
            "text/plain".into(),
            Naming::Exact,
            true,
        )
        .await
        .unwrap();
        let storage = state.config.shared_storage.as_ref().unwrap();
        let edit = prepare(storage, "One.txt".into(), "New.txt".into(), 3, None, None).unwrap();
        record(&state, &row.id, &edit).await;
        apply(storage, &edit).unwrap();
        // A removal of an earlier file of that name, which was not cleared
        let to = share.join("disnans-attachments/New.txt");
        sqlx::query("INSERT INTO attachment_removal (name, digest) VALUES ('New.txt', ?)")
            .bind(digest(&to, None).unwrap().as_slice())
            .execute(&state.pool)
            .await
            .unwrap();
        let removed = crate::attachment_removal::recover(&state).await;
        assert!(to.exists());
        assert!(removed.is_err());
        recover(&state).await.unwrap();
        crate::attachment_removal::recover(&state).await.unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"abc");
        state.pool.close().await;
    }
}
