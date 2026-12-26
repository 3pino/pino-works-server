//! Registering folders, and what is said about them.

use std::fs;
use std::io;

use axum::http::StatusCode;
use pinohub_sync_protocol::api::{CreateFolder, code};
use pinohub_sync_protocol::exclude::Excludes;
use pinohub_sync_protocol::path as names;
use pinohub_sync_protocol::{
    ConflictPolicy, FolderInfo, FolderSettings, FolderState, ShareSummary,
};
use server_kit::error::{AppError, AppResult};
use sqlx::SqliteConnection;

use crate::db::{self, Folder};
use crate::share::{self, Disk, Held};
use crate::{State, blocking, error, lock, objects, scan};

pub(crate) async fn info(
    state: &State,
    conn: &mut SqliteConnection,
    folder: &Folder,
) -> AppResult<FolderInfo> {
    let (files, bytes) = db::totals(conn, &folder.id).await?;
    let conflicts = db::conflict_count(conn, &folder.id).await?;
    let missing = state
        .config
        .share
        .hold()
        .is_some_and(|held| held.folder(&folder.path).is_none());
    let status = if missing {
        FolderState::Missing
    } else {
        match lock(&state.waiting).get(&folder.id) {
            Some(waiting) => FolderState::NeedsConfirm {
                counts: waiting.counts,
                token: waiting.token.clone(),
            },
            None => FolderState::Ok,
        }
    };
    Ok(FolderInfo {
        id: folder.id.clone(),
        path: folder.path.clone(),
        settings: folder.settings.clone(),
        status,
        files,
        bytes,
        conflicts,
    })
}

fn invalid_path(message: &str) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, code::INVALID_PATH, message)
}

pub(crate) fn check_settings(settings: &FolderSettings) -> AppResult<()> {
    if settings.conflict == ConflictPolicy::Unknown {
        return Err(error::bad_request("競合の扱いが正しくありません"));
    }
    Excludes::new(&settings.excludes)
        .map(drop)
        .map_err(|_| error::bad_request("除外の書式が正しくありません"))
}

/// Refuses a path which differs from one on the share only by case.
fn check_case(held: &Held, path: &str) -> AppResult<()> {
    let mut dir = held.public();
    for part in path.split('/') {
        let exact = dir.join(part);
        if fs::symlink_metadata(&exact).is_err() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(error::io(e)),
            };
            let key = names::name_key(part);
            let taken = entries
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok())
                .any(|n| names::name_key(&n) == key);
            return if taken {
                Err(AppError::new(
                    StatusCode::CONFLICT,
                    code::NAME_TAKEN,
                    "大文字と小文字のみ違う名前があります",
                ))
            } else {
                Ok(())
            };
        }
        dir = exact;
    }
    Ok(())
}

/// A path of `public/` which can be a sync folder.
fn check_path(state: &State, path: &str) -> AppResult<()> {
    if names::check_path(path).is_err() {
        return Err(invalid_path("このパスは使えません"));
    }
    let top = path.split('/').next().unwrap_or_default();
    let reserved = &state.config.share.reserved;
    if reserved
        .iter()
        .any(|r| names::name_key(r) == names::name_key(top))
    {
        return Err(invalid_path("この名前のフォルダは使えません"));
    }
    Ok(())
}

/// What a folder of the share holds. Nothing is registered, made or changed.
pub(crate) async fn summary(state: &State, path: &str) -> AppResult<ShareSummary> {
    check_path(state, path)?;
    let held = state
        .config
        .share
        .hold()
        .ok_or_else(error::storage_unavailable)?;
    let mut conn = state.pool.acquire().await?;
    let registered = db::folders(&mut conn)
        .await?
        .into_iter()
        .find(|folder| folder.path == path);
    if let Some(folder) = registered {
        // the index has the numbers
        let folder = info(state, &mut conn, &folder).await?;
        let exists = folder.status != FolderState::Missing;
        return Ok(ShareSummary {
            exists,
            files: if exists { folder.files } else { 0 },
            bytes: if exists { folder.bytes } else { 0 },
            folder: Some(folder),
        });
    }
    drop(conn);
    let public = held.public();
    if !matches!(share::look(&public, path).map_err(error::io)?, Disk::Dir) {
        return Ok(ShareSummary::default());
    }
    let root = share::join(&public, path);
    let (files, bytes) = blocking(move || {
        // the paths go through the held share
        let _held = held;
        scan::count_files(&root)
    })
    .await?
    .map_err(error::io)?;
    Ok(ShareSummary {
        exists: true,
        files,
        bytes,
        folder: None,
    })
}

/// Registers a folder of `public/`, making it if it is not there, and indexes what is in it.
pub(crate) async fn create(state: &State, request: CreateFolder) -> AppResult<FolderInfo> {
    let path = request.path;
    check_path(state, &path)?;
    check_settings(&request.settings)?;
    let _registry = state.registry.lock().await;
    let held = state
        .config
        .share
        .hold()
        .ok_or_else(error::storage_unavailable)?;
    objects::prepare(&held.sync_dir()).map_err(error::io)?;

    let mut conn = state.pool.acquire().await?;
    let key = names::path_key(&path);
    for folder in db::folders(&mut conn).await? {
        if folder.path == path {
            return info(state, &mut conn, &folder).await;
        }
        let other = names::path_key(&folder.path);
        if other == key || names::is_under(&other, &key) || names::is_under(&key, &other) {
            return Err(error::overlap());
        }
    }

    let folder = Folder {
        id: db::new_id(),
        path,
        settings: request.settings,
    };
    {
        let _share = state.config.share.lock.lock().await;
        check_case(&held, &folder.path)?;
        match share::look(&held.public(), &folder.path).map_err(error::io)? {
            Disk::Missing => share::make_dirs(&held.public(), &folder.path).map_err(error::io)?,
            Disk::Dir => {}
            Disk::File | Disk::Blocked | Disk::Other => {
                return Err(invalid_path("同じ名前のファイルがあります"));
            }
        }
    }
    db::add_folder(&mut conn, &folder).await?;
    drop(conn);
    state.activity.rewatch();
    // what is there is in the index before the answer
    scan::reconcile(state, &folder.id).await?;
    let mut conn = state.pool.acquire().await?;
    info(state, &mut conn, &folder).await
}

pub(crate) async fn update(
    state: &State,
    id: &str,
    settings: FolderSettings,
) -> AppResult<FolderInfo> {
    check_settings(&settings)?;
    {
        let _folder = state.lock_folder(id).await;
        let mut conn = state.pool.acquire().await?;
        db::folder(&mut conn, id)
            .await?
            .ok_or_else(error::folder_not_found)?;
        db::set_settings(&mut conn, id, &settings).await?;
    }
    // files which are no longer excluded are read
    state.activity.touch(id);
    state.after_change(id).await;
    let mut conn = state.pool.acquire().await?;
    let folder = db::folder(&mut conn, id)
        .await?
        .ok_or_else(error::folder_not_found)?;
    info(state, &mut conn, &folder).await
}

/// Unregisters a folder. Its files stay on the share.
pub(crate) async fn remove(state: &State, id: &str) -> AppResult<()> {
    let _registry = state.registry.lock().await;
    let _folder = state.lock_folder(id).await;
    let mut conn = state.pool.acquire().await?;
    db::folder(&mut conn, id)
        .await?
        .ok_or_else(error::folder_not_found)?;
    db::remove_folder(&mut conn, id).await?;
    lock(&state.waiting).remove(id);
    lock(&state.arriving).remove(id);
    state.activity.touch(id);
    Ok(())
}
