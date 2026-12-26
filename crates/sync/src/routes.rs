//! The API. The user is known as in pinohub's other API (Tailscale); a device also sends its
//! pinohub id.

use std::io;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State as AxumState};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use pinohub_server::Profile;
use pinohub_sync_protocol::api::{
    ChangesQuery, ChangesResponse, CommitRequest, CommitResponse, ConflictList, CreateFolder,
    DEVICE_HEADER, FolderList, MAX_COMMIT_BYTES, MissingRequest, MissingResponse, PendingRequest,
    ResolveRequest, RestoreRequest, UpdateFolder, VersionList,
};
use pinohub_sync_protocol::{Author, Entry, FolderInfo, Via, hash, path as names};
use serde::Deserialize;
use server_kit::auth::CurrentUser;
use server_kit::error::{AppError, AppResult};
use server_kit::origin::{self, AllowedOrigins};
use sqlx::Connection;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::share::Held;
use crate::{State, blocking, commit, db, error, folders, objects, scan};

/// The protocol the server speaks: an app of another one is told to update.
const PROTOCOL_HEADER: &str = "x-pino-sync-protocol";
const PROTOCOL: &str = "1";

type Shared = AxumState<Arc<State>>;
type User = CurrentUser<Profile>;

pub(crate) fn router(state: Arc<State>) -> Router {
    let pinohub = state.pinohub.state().clone();
    let origins = AllowedOrigins::none().with_mode(state.config.origin_check);
    Router::new()
        .route("/folders", get(list).post(create))
        .route("/folders/{id}", patch(update).delete(remove))
        .route("/folders/{id}/changes", get(changes))
        .route("/folders/{id}/content/missing", post(missing))
        // files have no size limit; they are streamed to disk
        .route(
            "/folders/{id}/content/{hash}",
            get(download).put(upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/folders/{id}/commit", post(commit_ops))
        .route("/folders/{id}/conflicts", get(conflicts))
        .route("/folders/{id}/conflicts/{conflict}/resolve", post(resolve))
        .route("/folders/{id}/versions", get(versions))
        .route("/folders/{id}/restore", post(restore))
        .route("/folders/{id}/pending", post(pending))
        .layer(DefaultBodyLimit::max(MAX_COMMIT_BYTES))
        .layer(middleware::from_fn(protocol))
        .layer(middleware::from_fn_with_state(
            pinohub,
            pinohub_server::auth::middleware,
        ))
        .layer(middleware::from_fn_with_state(origins, origin::check))
        .with_state(state)
}

async fn protocol(request: Request, next: Next) -> Response {
    match request.headers().get(PROTOCOL_HEADER) {
        // the engine of this `rev` does not send it yet
        Some(value) if value != PROTOCOL => AppError::new(
            StatusCode::UPGRADE_REQUIRED,
            "upgrade_required",
            "アプリの更新が必要です",
        )
        .into_response(),
        _ => next.run(request).await,
    }
}

/// The sending device's pinohub id.
fn device(headers: &HeaderMap) -> Option<String> {
    headers.get(DEVICE_HEADER)?.to_str().ok().map(str::to_owned)
}

/// Who chose something on a device: the name its pinohub told the server.
async fn author(state: &State, login: String, headers: &HeaderMap) -> AppResult<Author> {
    let name: Option<String> = match device(headers) {
        Some(id) => {
            sqlx::query_scalar("SELECT name FROM devices WHERE id = ? AND login_name = ?")
                .bind(id)
                .bind(&login)
                .fetch_optional(&state.pinohub.state().pool)
                .await?
        }
        None => None,
    };
    Ok(Author {
        device: name.unwrap_or_default(),
        user: login,
        via: Via::Device,
    })
}

/// Work which changes things goes on when the app stops waiting for the answer.
async fn detached<T: Send + 'static>(
    work: impl Future<Output = AppResult<T>> + Send + 'static,
) -> AppResult<T> {
    tokio::spawn(work).await.map_err(AppError::internal)?
}

/// For requests about a folder's content: the storage is there and the folder is registered.
async fn usable(state: &State, id: &str) -> AppResult<Held> {
    let held = state
        .config
        .share
        .hold()
        .ok_or_else(error::storage_unavailable)?;
    db::folder(&mut *state.pool.acquire().await?, id)
        .await?
        .ok_or_else(error::folder_not_found)?;
    Ok(held)
}

async fn list(AxumState(state): Shared) -> AppResult<Json<FolderList>> {
    let mut conn = state.pool.acquire().await?;
    let mut found = Vec::new();
    for folder in db::folders(&mut conn).await? {
        found.push(folders::info(&state, &mut conn, &folder).await?);
    }
    Ok(Json(FolderList { folders: found }))
}

async fn create(
    AxumState(state): Shared,
    Json(request): Json<CreateFolder>,
) -> AppResult<Json<FolderInfo>> {
    detached(async move { folders::create(&state, request).await })
        .await
        .map(Json)
}

async fn update(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Json(request): Json<UpdateFolder>,
) -> AppResult<Json<FolderInfo>> {
    detached(async move { folders::update(&state, &id, request.settings).await })
        .await
        .map(Json)
}

async fn remove(AxumState(state): Shared, Path(id): Path<String>) -> AppResult<StatusCode> {
    folders::remove(&state, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn changes(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Query(query): Query<ChangesQuery>,
    CurrentUser(user): User,
    headers: HeaderMap,
) -> AppResult<Json<ChangesResponse>> {
    let _held = usable(&state, &id).await?;
    state.read_since_start(&id).await;
    let mut conn = state.pool.acquire().await?;
    let page = state.config.changes_page;
    // the head and the list are of one moment
    let mut tx = conn.begin().await?;
    let folder = db::folder(&mut tx, &id)
        .await?
        .ok_or_else(error::folder_not_found)?;
    let head = db::head(&mut tx, &id).await?;
    let known = match (query.head_seq, &query.head_nonce) {
        (Some(seq), Some(nonce)) => db::nonce_at(&mut tx, &id, seq).await?.as_ref() == Some(nonce),
        _ => true,
    };
    let mut entries = if known {
        db::changes(&mut tx, &id, query.since, page + 1).await?
    } else {
        Vec::new()
    };
    tx.commit().await?;

    let more = entries.len() > page;
    entries.truncate(page);
    let next = match entries.last() {
        _ if !known => 0,
        Some(last) if more => last.seq,
        _ => head.seq,
    };
    if let Some(device) = device(&headers).filter(|d| pinohub_server::ws::valid_device_id(d)) {
        db::add_watcher(&mut conn, &id, &device, &user.login_name, query.since).await?;
    }
    let info = folders::info(&state, &mut conn, &folder).await?;
    Ok(Json(ChangesResponse {
        folder: info,
        reset: !known,
        changes: entries,
        next,
        more,
        head,
    }))
}

async fn missing(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Json(request): Json<MissingRequest>,
) -> AppResult<Json<MissingResponse>> {
    let held = usable(&state, &id).await?;
    if !request.hashes.iter().all(|h| hash::is_hash(h)) {
        return Err(error::bad_request("ハッシュが正しくありません"));
    }
    let missing = blocking(move || {
        let sync_dir = held.sync_dir();
        request
            .hashes
            .into_iter()
            .filter(|h| objects::size(&sync_dir, h).is_none())
            .collect::<Vec<_>>()
    })
    .await?;
    Ok(Json(MissingResponse { missing }))
}

/// Receives a content into a temporary file, checks it, and puts it on the disk before 204.
async fn upload(
    AxumState(state): Shared,
    Path((id, expected)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<StatusCode> {
    if !hash::is_hash(&expected) {
        return Err(error::bad_request("ハッシュが正しくありません"));
    }
    let length: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| error::bad_request("Content-Length が必要です"))?;
    let held = usable(&state, &id).await?;
    let free = held.free_space().map_err(error::io)?;
    if free.saturating_sub(length) < state.config.min_free_bytes {
        return Err(error::insufficient_storage());
    }
    let sync_dir = held.sync_dir();
    objects::prepare(&sync_dir).map_err(error::io)?;
    let temp = objects::uploads(&sync_dir).join(db::new_id());
    let received = receive(body, &temp, &expected, length).await;
    if received.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    received?;
    blocking(move || {
        // the paths go through the held share
        let result = objects::adopt(&held.sync_dir(), &temp, &expected);
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    })
    .await?
    .map_err(error::io)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn receive(body: Body, temp: &std::path::Path, expected: &str, length: u64) -> AppResult<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .await
        .map_err(error::io)?;
    let mut stream = body.into_data_stream();
    let mut hasher = hash::Hasher::new();
    let mut received = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| error::bad_request("受信が途切れました"))?;
        received += chunk.len() as u64;
        if received > length {
            return Err(error::hash_mismatch());
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(error::io)?;
    }
    if received != length || hasher.finish() != expected {
        return Err(error::hash_mismatch());
    }
    file.flush().await.map_err(error::io)?;
    file.sync_all().await.map_err(error::io)
}

async fn download(
    AxumState(state): Shared,
    Path((id, wanted)): Path<(String, String)>,
) -> AppResult<Response> {
    let held = usable(&state, &id).await?;
    if !hash::is_hash(&wanted) {
        return Err(error::not_found());
    }
    let path = objects::path(&held.sync_dir(), &wanted);
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(error::not_found()),
        Err(e) => return Err(error::io(e)),
    };
    let length = file.metadata().await.map_err(error::io)?.len();
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
        (header::CONTENT_LENGTH, length.to_string()),
    ];
    Ok((headers, Body::from_stream(ReaderStream::new(file))).into_response())
}

async fn commit_ops(
    AxumState(state): Shared,
    Path(id): Path<String>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Json(mut request): Json<CommitRequest>,
) -> AppResult<Json<CommitResponse>> {
    let sender = device(&headers);
    request.device = request.device.chars().take(100).collect();
    detached(async move {
        let result = commit::commit(&state, &id, user.login_name, sender, request).await;
        state.after_change(&id).await;
        result
    })
    .await
    .map(Json)
}

async fn conflicts(
    AxumState(state): Shared,
    Path(id): Path<String>,
) -> AppResult<Json<ConflictList>> {
    let _held = usable(&state, &id).await?;
    let mut conn = state.pool.acquire().await?;
    let mut found = db::conflicts(&mut conn, &id).await?;
    for conflict in &mut found {
        conflict.current = db::entry(&mut conn, &id, &conflict.path)
            .await?
            .map(|i| i.entry)
            .filter(Entry::is_live);
    }
    Ok(Json(ConflictList { conflicts: found }))
}

async fn resolve(
    AxumState(state): Shared,
    Path((id, conflict)): Path<(String, String)>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Json(request): Json<ResolveRequest>,
) -> AppResult<StatusCode> {
    let by = author(&state, user.login_name, &headers).await?;
    let sender = device(&headers);
    detached(async move {
        let result = commit::resolve(&state, &id, &conflict, request, by, sender).await;
        state.after_change(&id).await;
        result
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct VersionsQuery {
    path: String,
}

async fn versions(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Query(query): Query<VersionsQuery>,
) -> AppResult<Json<VersionList>> {
    if names::check_path(&query.path).is_err() {
        return Err(error::bad_request("このパスは使えません"));
    }
    let _held = usable(&state, &id).await?;
    let mut conn = state.pool.acquire().await?;
    let current = db::entry(&mut conn, &id, &query.path)
        .await?
        .map(|i| i.entry.version);
    let mut found = db::versions(&mut conn, &id, &query.path).await?;
    for version in &mut found {
        version.current = Some(&version.version) == current.as_ref();
    }
    Ok(Json(VersionList { versions: found }))
}

async fn restore(
    AxumState(state): Shared,
    Path(id): Path<String>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Json(request): Json<RestoreRequest>,
) -> AppResult<Json<Entry>> {
    let by = author(&state, user.login_name, &headers).await?;
    let sender = device(&headers);
    detached(async move {
        let result = commit::restore(&state, &id, request, by, sender).await;
        state.after_change(&id).await;
        result
    })
    .await
    .map(Json)
}

async fn pending(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Json(request): Json<PendingRequest>,
) -> AppResult<StatusCode> {
    detached(async move { scan::answer(&state, &id, request).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}
