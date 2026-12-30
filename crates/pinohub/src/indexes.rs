//! The Jump indexes of places other than the share (`/api/indexes`): a device which read a place keeps
//! the result here, for the other devices of the same user. The server does not look into them, and
//! they are not backed up.
//!
//! One file for a user and a place: `indexes/<hash of the login name>/<key>`, where `key` is the
//! device's hash of the place's address. The file is one line of [`HEADER`] bytes (when the reading of
//! the place began, and the hash of the body), then the body as the device sent it.
//!
//! Of two results the one whose reading began later stays. A device says how long ago it began
//! (`age_ms`), so that the clocks of the devices do not matter. A removed one does not come back with a
//! result whose reading began before it was removed, also one which was being received.

use std::collections::HashMap;
use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use server_kit::auth::CurrentUser;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use crate::db::{new_id, now_ms};
use crate::error::{AppError, AppResult};
use crate::{Profile, SharedState};

/// `<when the reading began, 20 digits> <SHA-256 of the body>\n`
const HEADER: usize = 20 + 1 + 64 + 1;
/// How long ago the reading of the place began, in ms.
const AGE: &str = "pinohub-index-age-ms";

struct Header {
    began: i64,
    hash: String,
}

impl Header {
    fn etag(&self) -> String {
        format!("\"{}\"", self.hash)
    }

    fn age(&self) -> i64 {
        (now_ms() - self.began).max(0)
    }
}

/// When each kept index was last removed (ms). Held while one is replaced or removed. Not kept over a
/// restart: nothing is being received then.
pub(crate) type Removed = tokio::sync::Mutex<HashMap<PathBuf, i64>>;

/// A file and its header. None: there is none (or it is not one of these files).
async fn open(path: &Path) -> AppResult<Option<(tokio::fs::File, Header)>> {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut line = [0u8; HEADER];
    if file.read_exact(&mut line).await.is_err() {
        return Ok(None);
    }
    let header = std::str::from_utf8(&line)
        .ok()
        .and_then(|line| line.trim_end().split_once(' '))
        .and_then(|(began, hash)| {
            Some(Header {
                began: began.parse().ok()?,
                hash: hash.to_owned(),
            })
        });
    Ok(header.map(|header| (file, header)))
}

fn user_dir(state: &SharedState, user: &Profile) -> PathBuf {
    let name = format!("{:x}", Sha256::digest(user.login_name.as_bytes()));
    state.config.indexes_dir().join(name)
}

fn is_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn file_of(state: &SharedState, user: &Profile, key: &str) -> AppResult<PathBuf> {
    if !is_key(key) {
        return Err(AppError::bad_request("key は SHA-256 の 16 進数です"));
    }
    Ok(user_dir(state, user).join(key))
}

#[derive(Serialize)]
struct Item {
    key: String,
    etag: String,
    age_ms: i64,
}

pub(crate) async fn list(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
) -> AppResult<Response> {
    let dir = user_dir(&state, &me);
    let mut items = Vec::new();
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Json(items).into_response()),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let Ok(key) = entry.file_name().into_string() else {
            continue;
        };
        if !is_key(&key) {
            continue;
        }
        if let Some((_, header)) = open(&entry.path()).await? {
            items.push(Item {
                etag: header.etag(),
                age_ms: header.age(),
                key,
            });
        }
    }
    items.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(Json(items).into_response())
}

pub(crate) async fn get(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    UrlPath(key): UrlPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = file_of(&state, &me, &key)?;
    let Some((file, stored)) = open(&path).await? else {
        return Err(AppError::not_found("インデックスがありません"));
    };
    let etag = stored.etag();
    let age = [(AGE, stored.age().to_string())];
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == etag.as_bytes())
    {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)], age).into_response());
    }
    let length = file.metadata().await?.len().saturating_sub(HEADER as u64);
    Ok((
        [
            (header::CONTENT_TYPE, "application/gzip".to_owned()),
            (header::CONTENT_LENGTH, length.to_string()),
            (header::ETAG, etag),
        ],
        age,
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

#[derive(Deserialize)]
pub(crate) struct PutQuery {
    age_ms: u64,
}

#[derive(Serialize)]
struct Stored {
    /// false: a result whose reading began later is there.
    stored: bool,
}

pub(crate) async fn put(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    UrlPath(key): UrlPath<String>,
    Query(q): Query<PutQuery>,
    body: Body,
) -> AppResult<Response> {
    let path = file_of(&state, &me, &key)?;
    // before the body arrives, which takes as long as it takes
    let began = now_ms()
        .saturating_sub(i64::try_from(q.age_ms).unwrap_or(i64::MAX))
        .max(0);
    tokio::fs::create_dir_all(user_dir(&state, &me)).await?;
    let part = path.with_extension(format!("{}.part", new_id()));
    let result = replace(&state, &path, &part, began, body).await;
    if !matches!(result, Ok(true)) {
        let _ = tokio::fs::remove_file(&part).await;
    }
    Ok(Json(Stored { stored: result? }).into_response())
}

/// Writes `part` and puts it in the place of `path`, unless what is there began later.
async fn replace(
    state: &SharedState,
    path: &Path,
    part: &Path,
    began: i64,
    body: Body,
) -> AppResult<bool> {
    let mut file = tokio::fs::File::create(part).await?;
    file.write_all(&[b' '; HEADER]).await?;
    let mut hash = Sha256::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| AppError::bad_request(format!("受け取れませんでした（{e}）")))?;
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.seek(SeekFrom::Start(0)).await?;
    file.write_all(format!("{began:020} {:x}\n", hash.finalize()).as_bytes())
        .await?;
    file.flush().await?;
    file.sync_all().await?;
    let removed = state.indexes_lock.lock().await;
    if removed.get(path).is_some_and(|at| *at > began) {
        return Ok(false);
    }
    // one dated later than now is from before the server's clock was set back
    let later = |old: i64| old > began && old <= now_ms();
    if open(path).await?.is_some_and(|(_, old)| later(old.began)) {
        return Ok(false);
    }
    tokio::fs::rename(part, path).await?;
    Ok(true)
}

pub(crate) async fn delete(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    UrlPath(key): UrlPath<String>,
) -> AppResult<StatusCode> {
    let path = file_of(&state, &me, &key)?;
    let mut removed = state.indexes_lock.lock().await;
    removed.insert(path.clone(), now_ms());
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}

/// Removes what uploads which did not finish left (at the start: nothing is being received).
pub(crate) fn remove_unfinished(dir: &Path) {
    let users = std::fs::read_dir(dir).into_iter().flatten().flatten();
    for user in users {
        let files = std::fs::read_dir(user.path())
            .into_iter()
            .flatten()
            .flatten();
        for file in files {
            if file.path().extension().is_some_and(|e| e == "part") {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
}
