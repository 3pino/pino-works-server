//! The API. The user is known as in pinohub's other API (Tailscale); a device also sends its
//! pinohub id.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State as AxumState};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use pinohub_server::Profile;
use pinohub_sync_protocol::api::{
    CONDITIONS_HEADER, ChangeDetail, ChangeList, ChangesQuery, ChangesResponse, CommitRequest,
    CommitResponse, ConflictList, CreateFolder, DEVICE_HEADER, DeviceReport, FolderList,
    JOURNAL_FROM_HEADER, JournalQuery, MAX_COMMIT_BYTES, MissingRequest, MissingResponse,
    PROTOCOL_HEADER, PROTOCOL_VERSION, PendingRequest, ResolveRequest, RestoreRequest,
    RevertRequest, RevertResponse, ShareEntries, UpdateFolder, VersionList, code,
};
use pinohub_sync_protocol::exclude;
use pinohub_sync_protocol::history;
use pinohub_sync_protocol::{Author, Entry, FolderInfo, ShareSummary, Via, hash, path as names};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use server_kit::auth::CurrentUser;
use server_kit::error::{AppError, AppResult};
use server_kit::origin::{self, AllowedOrigins};
use sqlx::Connection;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::naming::Names;
use crate::share::Held;
use crate::{
    State, blocking, commit, db, devices, error, folders, history as past, journal, objects, scan,
};

type Shared = AxumState<Arc<State>>;
type User = CurrentUser<Profile>;

pub(crate) fn router(state: Arc<State>) -> Router {
    let pinohub = state.pinohub.state().clone();
    let origins = AllowedOrigins::none().with_mode(state.config.origin_check);
    Router::new()
        .route("/share", get(share_summary))
        .route("/share/entries", get(share_entries))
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
        .route(
            "/folders/{id}/journal",
            get(journal_lines).post(add_journal_lines),
        )
        .route("/folders/{id}/conflicts", get(conflicts))
        .route("/folders/{id}/conflicts/{conflict}/resolve", post(resolve))
        .route("/folders/{id}/versions", get(versions))
        .route("/folders/{id}/restore", post(restore))
        .route("/folders/{id}/pending", post(pending))
        .route("/folders/{id}/history", get(history_list))
        .route("/folders/{id}/history/{change}", get(change))
        .route("/folders/{id}/history/{change}/revert", post(revert))
        .route("/folders/{id}/devices/me", put(report).delete(leave))
        .route_layer(middleware::from_fn_with_state(state.clone(), conditions))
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
    let ours = PROTOCOL_VERSION.to_string();
    let theirs = request.headers().get(PROTOCOL_HEADER);
    if theirs.is_some_and(|value| value.as_bytes() == ours.as_bytes()) {
        next.run(request).await
    } else {
        upgrade_required()
    }
}

fn upgrade_required() -> Response {
    AppError::new(
        StatusCode::UPGRADE_REQUIRED,
        code::UPGRADE_REQUIRED,
        "アプリかサーバーの更新が必要です",
    )
    .into_response()
}

/// A sync folder whose exclude list has lines with a condition is refused to an app which does not
/// know them: it would send and receive what is left out on its device. Removing and leaving it
/// still work.
async fn conditions(
    AxumState(state): Shared,
    Path(params): Path<HashMap<String, String>>,
    request: Request,
    next: Next,
) -> Response {
    let unaware = !request.headers().contains_key(CONDITIONS_HEADER);
    if let Some(id) = params.get("id")
        && unaware
        && request.method() != Method::DELETE
    {
        match has_conditions(&state, id).await {
            Ok(false) => {}
            Ok(true) => return upgrade_required(),
            Err(e) => return e.into_response(),
        }
    }
    next.run(request).await
}

/// false for an unknown folder: the request is answered by what it asks.
async fn has_conditions(state: &State, id: &str) -> AppResult<bool> {
    let mut conn = state.pool.acquire().await?;
    let folder = db::folder(&mut conn, id).await?;
    Ok(folder.is_some_and(|folder| exclude::has_conditions(&folder.settings)))
}

/// A request's JSON. What cannot be read, a value of a later version included, is a bad request.
struct Sent<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Sent<T> {
    type Rejection = AppError;

    async fn from_request(request: Request, state: &S) -> Result<Self, AppError> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => {
                let status = match rejection.status() {
                    StatusCode::PAYLOAD_TOO_LARGE => StatusCode::PAYLOAD_TOO_LARGE,
                    _ => StatusCode::BAD_REQUEST,
                };
                Err(AppError::new(
                    status,
                    code::BAD_REQUEST,
                    "要求の形式が正しくありません",
                ))
            }
        }
    }
}

/// The sending device's pinohub id.
fn device(headers: &HeaderMap) -> Option<String> {
    headers.get(DEVICE_HEADER)?.to_str().ok().map(str::to_owned)
}

/// Who chose something on a device: its id, and the name its pinohub told the server.
async fn author(state: &State, login: String, headers: &HeaderMap) -> Author {
    let id = device(headers).unwrap_or_default();
    let names = Names::load(state).await;
    Author {
        device: names.of(&id, &login).unwrap_or_default().to_owned(),
        device_id: id,
        user: login,
        via: Via::Device,
    }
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
    Ok(Json(FolderList {
        folders: found,
        removed: db::removed_folders(&mut conn).await?,
    }))
}

#[derive(Deserialize)]
struct ShareQuery {
    path: String,
}

async fn share_summary(
    AxumState(state): Shared,
    Query(query): Query<ShareQuery>,
) -> AppResult<Json<ShareSummary>> {
    folders::summary(&state, &query.path).await.map(Json)
}

async fn create(
    AxumState(state): Shared,
    Sent(request): Sent<CreateFolder>,
) -> AppResult<Json<FolderInfo>> {
    detached(async move { folders::create(&state, request).await })
        .await
        .map(Json)
}

async fn update(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Sent(request): Sent<UpdateFolder>,
) -> AppResult<Json<FolderInfo>> {
    detached(async move { folders::update(&state, &id, request.settings, request.base).await })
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
    let names = Names::load(&state).await;
    entries.iter_mut().for_each(|e| names.entry(e));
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
    Sent(request): Sent<MissingRequest>,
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

/// The lines of a journal of 「アプリの設定」 from where the device had read it.
async fn journal_lines(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Query(query): Query<JournalQuery>,
) -> AppResult<Response> {
    usable(&state, &id).await?;
    let (from, bytes) = journal::take(&state, &id, query, None).await?;
    Ok(([(JOURNAL_FROM_HEADER, from.to_string())], bytes).into_response())
}

/// Adds the lines which a journal lacks, and answers as [`journal_lines`] does.
async fn add_journal_lines(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Query(query): Query<JournalQuery>,
    body: Bytes,
) -> AppResult<Response> {
    usable(&state, &id).await?;
    let (from, bytes) =
        detached(async move { journal::take(&state, &id, query, Some(body.into())).await }).await?;
    Ok(([(JOURNAL_FROM_HEADER, from.to_string())], bytes).into_response())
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
    Sent(mut request): Sent<CommitRequest>,
) -> AppResult<Json<CommitResponse>> {
    let sender = device(&headers);
    request.device = request.device.chars().take(100).collect();
    detached(async move {
        let mut result = commit::commit(&state, &id, user.login_name, sender, request).await;
        state.after_change(&id).await;
        if let Ok(response) = &mut result {
            let names = Names::load(&state).await;
            response.results.iter_mut().for_each(|r| names.result(r));
        }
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
    let names = Names::load(&state).await;
    for conflict in &mut found {
        conflict.current = db::entry(&mut conn, &id, &conflict.path)
            .await?
            .map(|i| i.entry)
            .filter(Entry::is_live);
        names.author(&mut conflict.author);
        if let Some(current) = &mut conflict.current {
            names.entry(current);
        }
    }
    Ok(Json(ConflictList { conflicts: found }))
}

async fn resolve(
    AxumState(state): Shared,
    Path((id, conflict)): Path<(String, String)>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Sent(request): Sent<ResolveRequest>,
) -> AppResult<StatusCode> {
    let by = author(&state, user.login_name, &headers).await;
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
    /// `next` of the page before.
    before: Option<String>,
}

async fn versions(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Query(query): Query<VersionsQuery>,
) -> AppResult<Json<VersionList>> {
    if names::check_path(&query.path).is_err() {
        return Err(error::bad_request("このパスは使えません"));
    }
    // a version's place in the history, which newer versions do not move
    let before = match &query.before {
        Some(before) => before
            .parse()
            .map_err(|_| error::bad_request("版の指定が正しくありません"))?,
        None => i64::MAX,
    };
    let _held = usable(&state, &id).await?;
    let mut conn = state.pool.acquire().await?;
    let current = db::entry(&mut conn, &id, &query.path)
        .await?
        .map(|i| i.entry.version);
    let size = state.config.versions_page.max(1);
    let mut found = db::versions(&mut conn, &id, &query.path, before, size + 1).await?;
    let more = found.len() > size;
    found.truncate(size);
    let next = match found.last() {
        Some((place, _)) if more => Some(place.to_string()),
        _ => None,
    };
    let names = Names::load(&state).await;
    let versions = found
        .into_iter()
        .map(|(_, mut version)| {
            version.current = Some(&version.version) == current.as_ref();
            names.author(&mut version.author);
            version
        })
        .collect();
    Ok(Json(VersionList { versions, next }))
}

async fn restore(
    AxumState(state): Shared,
    Path(id): Path<String>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Sent(request): Sent<RestoreRequest>,
) -> AppResult<Json<Entry>> {
    let by = author(&state, user.login_name, &headers).await;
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
    Sent(request): Sent<PendingRequest>,
) -> AppResult<StatusCode> {
    detached(async move { scan::answer(&state, &id, request).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn share_entries(
    AxumState(state): Shared,
    Query(query): Query<ShareQuery>,
) -> AppResult<Json<ShareEntries>> {
    let entries = folders::entries(&state, &query.path).await?;
    Ok(Json(ShareEntries { entries }))
}

#[derive(Deserialize)]
struct HistoryQuery {
    /// `next` of the page before.
    before: Option<String>,
}

async fn history_list(
    AxumState(state): Shared,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> AppResult<Json<ChangeList>> {
    let _held = usable(&state, &id).await?;
    let mut conn = state.pool.acquire().await?;
    let before = match &query.before {
        Some(before) => past::row_of(&mut conn, &id, before)
            .await?
            .ok_or_else(error::not_found)?,
        None => i64::MAX,
    };
    let size = state.config.history_page.max(1);
    let (mut changes, more) = past::page(&mut conn, &id, before, size).await?;
    let names = Names::load(&state).await;
    changes.iter_mut().for_each(|c| names.author(&mut c.author));
    let next = changes.last().filter(|_| more).map(|c| c.id.clone());
    Ok(Json(ChangeList { changes, next }))
}

#[derive(Deserialize)]
struct FilesQuery {
    /// `next` of the page before.
    after: Option<String>,
}

async fn change(
    AxumState(state): Shared,
    Path((id, change)): Path<(String, String)>,
    Query(query): Query<FilesQuery>,
) -> AppResult<Json<ChangeDetail>> {
    let _held = usable(&state, &id).await?;
    let mut conn = state.pool.acquire().await?;
    let record = past::record(&mut conn, &id, &change)
        .await?
        .ok_or_else(error::not_found)?;
    let mut change = record.change().ok_or_else(error::not_found)?;
    Names::load(&state).await.author(&mut change.author);
    let mut files = history::files(&past::items(&mut conn, record.n).await?);
    if let Some(after) = &query.after {
        files.retain(|f| f.path > *after);
    }
    let size = state.config.files_page.max(1);
    let more = files.len() > size;
    files.truncate(size);
    let next = files.last().filter(|_| more).map(|f| f.path.clone());
    Ok(Json(ChangeDetail {
        change,
        files,
        next,
    }))
}

async fn revert(
    AxumState(state): Shared,
    Path((id, change)): Path<(String, String)>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Sent(request): Sent<RevertRequest>,
) -> AppResult<Json<RevertResponse>> {
    let by = author(&state, user.login_name, &headers).await;
    let sender = device(&headers);
    detached(async move {
        let result = commit::revert(&state, &id, &change, request, by, sender).await;
        state.after_change(&id).await;
        result
    })
    .await
    .map(Json)
}

/// The sending device, for what is about itself.
fn own_device(headers: &HeaderMap) -> AppResult<String> {
    device(headers)
        .filter(|d| (1..=64).contains(&d.len()))
        .ok_or_else(|| error::bad_request("デバイスの指定がありません"))
}

async fn report(
    AxumState(state): Shared,
    Path(id): Path<String>,
    CurrentUser(user): User,
    headers: HeaderMap,
    Sent(mut request): Sent<DeviceReport>,
) -> AppResult<StatusCode> {
    let device = own_device(&headers)?;
    let _held = usable(&state, &id).await?;
    // the name in pinohub's list of devices, when it is there
    let listed = author(&state, user.login_name.clone(), &headers)
        .await
        .device;
    if !listed.is_empty() {
        request.name = listed;
    }
    let aware = headers.contains_key(CONDITIONS_HEADER);
    let mut conn = state.pool.acquire().await?;
    devices::report(&mut conn, &id, &device, &user.login_name, &request, aware).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn leave(
    AxumState(state): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> AppResult<StatusCode> {
    let device = own_device(&headers)?;
    let _held = usable(&state, &id).await?;
    let mut conn = state.pool.acquire().await?;
    devices::leave(&mut conn, &id, &device).await?;
    Ok(StatusCode::NO_CONTENT)
}
