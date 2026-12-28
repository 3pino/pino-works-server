//! The shared clipboard and files (`/api/clips`), the users (`/api/users`, `/api/me`) and a test
//! message (`/api/test`).
//!
//! A clip goes to the users in `?to=` (login names, comma separated) and always to the sender
//! (their other devices). Each of them gets a message `{"type":"clip","clip":{...}}` for the app
//! `pinohub`; the content is read with `/api/clips/{id}/data`. Clips are kept 30 days.

use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use futures_util::TryStreamExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Row, SqlitePool};
use tokio::io::AsyncWriteExt;
use tokio_util::io::StreamReader;
use tower_http::services::ServeFile;

use crate::db::{new_id, now_ms};
use crate::error::{AppError, AppResult};
use crate::push::{self, MAX_TTL};
use crate::{Profile, SharedState};
use server_kit::auth::CurrentUser;

/// The app name of pinohub's own messages.
pub const APP: &str = "pinohub";
/// Text clips keep their text in the DB up to this size (the history shows it without a download).
const TEXT_KEEP: u64 = 64 * 1024;
/// Text up to this size also goes inside the message (no download needed to show or copy it).
const TEXT_IN_MESSAGE: usize = 4 * 1024;
/// How long the message about a clip is kept for devices that are not connected.
const CLIP_MESSAGE_TTL: Duration = MAX_TTL;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Clip {
    pub id: String,
    pub from: String,
    pub from_name: String,
    pub from_device: Option<String>,
    /// The sending device's name ("Pixel 9a"), when the server knows the device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_device_name: Option<String>,
    /// `text`, `image` or `file`.
    pub kind: String,
    pub mime: String,
    pub name: String,
    pub size: i64,
    /// The text of a text clip (when it is small enough).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// When it was sent (ms).
    pub at: i64,
    /// The users it was sent to (the sender included).
    pub to: Vec<String>,
}

const SELECT: &str = "SELECT c.id, c.from_login, COALESCE(u.display_name, c.from_login) AS from_name, c.from_device,
        (SELECT d.name FROM devices d WHERE d.id = c.from_device) AS from_device_name,
        c.kind, c.mime, c.name, c.size, c.text, c.created_at,
        (SELECT GROUP_CONCAT(t.login_name, ',') FROM clip_targets t WHERE t.clip_id = c.id) AS targets
    FROM clips c LEFT JOIN users u ON u.login_name = c.from_login";

/// Seen by the user: sent by them or to them.
const VISIBLE: &str = "(c.from_login = ? OR EXISTS (SELECT 1 FROM clip_targets t WHERE t.clip_id = c.id AND t.login_name = ?))";

fn clip_of(r: &sqlx::sqlite::SqliteRow) -> Clip {
    let targets: Option<String> = r.get("targets");
    Clip {
        id: r.get("id"),
        from: r.get("from_login"),
        from_name: r.get("from_name"),
        from_device: r.get("from_device"),
        from_device_name: r.get("from_device_name"),
        kind: r.get("kind"),
        mime: r.get("mime"),
        name: r.get("name"),
        size: r.get("size"),
        text: r.get("text"),
        at: r.get("created_at"),
        to: targets
            .map(|t| t.split(',').map(str::to_owned).collect())
            .unwrap_or_default(),
    }
}

async fn find(pool: &SqlitePool, id: &str, user: &Profile) -> AppResult<Clip> {
    let row = sqlx::query(&format!("{SELECT} WHERE c.id = ? AND {VISIBLE}"))
        .bind(id)
        .bind(&user.login_name)
        .bind(&user.login_name)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::not_found("見つかりません"))?;
    Ok(clip_of(&row))
}

// ---- users ----

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserOut {
    pub login: String,
    pub name: String,
}

/// The other users (the friends a clip can go to), by name.
pub async fn users(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
) -> AppResult<Json<Vec<UserOut>>> {
    let rows = sqlx::query(
        "SELECT login_name, display_name FROM users WHERE login_name != ? ORDER BY display_name, login_name",
    )
    .bind(&me.login_name)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(
        rows.iter()
            .map(|r| UserOut {
                login: r.get("login_name"),
                name: r.get("display_name"),
            })
            .collect(),
    ))
}

/// The user and their devices. `reports: true` tells the apps this server takes reports.
pub async fn me(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
) -> AppResult<Json<serde_json::Value>> {
    let rows = sqlx::query("SELECT id, name, platform, last_seen FROM devices WHERE login_name = ? ORDER BY last_seen DESC")
        .bind(&me.login_name)
        .fetch_all(&state.pool)
        .await?;
    let devices: Vec<_> = rows
        .iter()
        .map(|r| {
            let id: String = r.get("id");
            json!({
                "connected": state.hub.is_connected(&id),
                "id": id,
                "name": r.get::<String, _>("name"),
                "platform": r.get::<String, _>("platform"),
                "lastSeen": r.get::<i64, _>("last_seen"),
            })
        })
        .collect();
    Ok(Json(
        json!({ "login": me.login_name, "name": me.display_name, "devices": devices, "reports": true }),
    ))
}

/// Sends a test message to the user's devices.
pub async fn test(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
) -> AppResult<Json<serde_json::Value>> {
    let seq = push::send(
        &state,
        &me.login_name,
        None,
        APP,
        &json!({ "type": "test" }),
        Duration::from_secs(10 * 60),
    )
    .await?;
    Ok(Json(json!({ "seq": seq })))
}

// ---- clips ----

#[derive(Deserialize)]
pub struct ListQuery {
    /// Older than this clip.
    before: Option<String>,
    limit: Option<i64>,
}

/// The history: clips sent by or to the user, newest first.
pub async fn list(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Vec<Clip>>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let rows = sqlx::query(&format!(
        "{SELECT} WHERE {VISIBLE} AND (? IS NULL OR c.id < ?) ORDER BY c.id DESC LIMIT ?"
    ))
    .bind(&me.login_name)
    .bind(&me.login_name)
    .bind(&q.before)
    .bind(&q.before)
    .bind(limit)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(rows.iter().map(clip_of).collect()))
}

pub async fn get_one(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    Path(id): Path<String>,
) -> AppResult<Json<Clip>> {
    Ok(Json(find(&state.pool, &id, &me).await?))
}

#[derive(Deserialize)]
pub struct CreateQuery {
    /// Login names, comma separated (empty: only the user's own devices).
    #[serde(default)]
    to: String,
    /// `text`, `image` or `file`.
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mime: String,
    /// The sending device (its own copy is not shown as received).
    device: Option<String>,
}

/// Keeps a clip (the body is its content, streamed to disk) and tells its users.
pub async fn create(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    Query(q): Query<CreateQuery>,
    body: Body,
) -> AppResult<Json<Clip>> {
    if !matches!(q.kind.as_str(), "text" | "image" | "file") {
        return Err(AppError::bad_request(
            "kind は text・image・file のどれかです",
        ));
    }
    let mut targets: Vec<String> = vec![me.login_name.clone()];
    for login in q.to.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !targets.iter().any(|t| t == login) {
            targets.push(login.to_owned());
        }
    }
    for login in &targets[1..] {
        let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users WHERE login_name = ?")
            .bind(login)
            .fetch_optional(&state.pool)
            .await?;
        if known.is_none() {
            return Err(AppError::bad_request(format!(
                "{login} は、このサーバーの利用者ではありません"
            )));
        }
    }
    let mime = if q.mime.trim().is_empty() {
        if q.kind == "text" {
            "text/plain; charset=utf-8"
        } else {
            "application/octet-stream"
        }
        .to_owned()
    } else {
        q.mime.trim().chars().take(200).collect()
    };
    let name: String = q.name.trim().chars().take(255).collect();
    let device = q.device.filter(|d| crate::ws::valid_device_id(d));

    let id = new_id();
    let dir = state.config.clips_dir();
    let part = dir.join(format!("{id}.part"));
    let size = match write_body(&part, body).await {
        Ok(n) => n,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(AppError::bad_request(format!(
                "受け取れませんでした（{e}）"
            )));
        }
    };
    let file = dir.join(&id);
    tokio::fs::rename(&part, &file).await?;

    let text = if q.kind == "text" && size <= TEXT_KEEP {
        match tokio::fs::read(&file).await {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(t) => Some(t),
                Err(_) => {
                    let _ = tokio::fs::remove_file(&file).await;
                    return Err(AppError::bad_request("text は UTF-8 で送ってください"));
                }
            },
            Err(e) => return Err(e.into()),
        }
    } else {
        None
    };

    let now = now_ms();
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "INSERT INTO clips (id, from_login, from_device, kind, mime, name, size, text, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&me.login_name)
    .bind(&device)
    .bind(&q.kind)
    .bind(&mime)
    .bind(&name)
    .bind(size as i64)
    .bind(&text)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    for login in &targets {
        sqlx::query("INSERT INTO clip_targets (clip_id, login_name) VALUES (?, ?)")
            .bind(&id)
            .bind(login)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    let clip = find(&state.pool, &id, &me).await?;
    let mut in_message = clip.clone();
    if in_message
        .text
        .as_ref()
        .is_some_and(|t| t.len() > TEXT_IN_MESSAGE)
    {
        in_message.text = None;
    }
    let message = json!({ "type": "clip", "clip": in_message });
    for login in &targets {
        push::send(&state, login, None, APP, &message, CLIP_MESSAGE_TTL).await?;
    }
    Ok(Json(clip))
}

async fn write_body(path: &std::path::Path, body: Body) -> std::io::Result<u64> {
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let mut reader = StreamReader::new(stream);
    let mut file = tokio::fs::File::create(path).await?;
    let n = tokio::io::copy(&mut reader, &mut file).await?;
    file.flush().await?;
    file.sync_all().await?;
    Ok(n)
}

/// The content, with its type and name. A `Range` request reads a part (the apps show a video or a PDF
/// without downloading all of it).
pub async fn data(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    Path(id): Path<String>,
    req: Request,
) -> AppResult<Response> {
    let clip = find(&state.pool, &id, &me).await?;
    let missing = || AppError::not_found("ファイルが見つかりません");
    let path = state.config.clips_dir().join(&clip.id);
    if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Err(missing());
    }
    let res = ServeFile::new(path)
        .try_call(req)
        .await
        .map_err(|_| missing())?;
    let mut res = res.map(Body::new);
    // ServeFile knows nothing of the type (the file is named by the clip's ID)
    let has_content = res.status().is_success();
    let headers = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&clip.mime)
        && has_content
    {
        headers.insert(header::CONTENT_TYPE, v);
    }
    // A clip's type is what the sender said: never opened as a document (an SVG or an HTML can carry
    // a script), and the browser may not guess another type (works docs/conventions.md, "SVG")
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let name = if clip.name.is_empty() {
        clip.id.clone()
    } else {
        clip.name.clone()
    };
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename*=UTF-8''{}",
        utf8_percent_encode(&name, NON_ALPHANUMERIC)
    )) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

/// Removes a clip for everyone (only its sender can).
pub async fn delete(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    let clip = find(&state.pool, &id, &me).await?;
    if clip.from != me.login_name {
        return Err(AppError::forbidden("削除できるのは送った人のみです"));
    }
    remove(&state, &id).await?;
    let message = json!({ "type": "clip_deleted", "id": id });
    for login in &clip.to {
        push::send(&state, login, None, APP, &message, CLIP_MESSAGE_TTL).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes a clip's row and file.
pub async fn remove(state: &SharedState, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM clips WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await?;
    let _ = tokio::fs::remove_file(state.config.clips_dir().join(id)).await;
    Ok(())
}
