//! Diagnostic reports of the apps (`/api/reports`).
//!
//! A report is plain text the app has already redacted, with a little metadata (the DB row) and
//! the text in `reports/<id>.txt`. Only its sender sees or deletes it: another user's id answers
//! like an id that does not exist. Reports are kept 30 days, and each user has a limit of
//! [`MAX_REPORTS`] reports and [`MAX_TOTAL_BYTES`] (the oldest go first). The text is never logged.
//!
//! The row and the file are changed under one lock and in a task of their own (a client that
//! goes away does not stop them halfway). What a crash leaves of one without the other is
//! removed by [`cleanup`].

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequest, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::db::{new_id, now_ms};
use crate::error::{AppError, AppResult};
use crate::{Profile, SharedState};
use server_kit::auth::CurrentUser;

/// The longest text of one report (bytes of UTF-8).
pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// The longest request: JSON may write one byte of the text as six (`\u001b`).
pub const MAX_BODY_BYTES: usize = 6 * MAX_TEXT_BYTES + 64 * 1024;
/// The most reports being received at once (each may hold [`MAX_BODY_BYTES`] and its parsed
/// copy in the memory the other apps of the server share).
pub const MAX_UPLOADS: usize = 4;
/// The longest wait for a request's body (a stalled sender must not keep its slot, while slow
/// mobile connections still have room to upload 2 MiB).
const BODY_TIMEOUT: Duration = Duration::from_secs(180);
/// The most reports of one user (one list request shows all of them).
pub const MAX_REPORTS: i64 = 200;
/// The most text of one user.
pub const MAX_TOTAL_BYTES: i64 = 100 * 1024 * 1024;
/// How long a report is kept (as long as clips).
pub const TTL: Duration = crate::push::MAX_TTL;

const NOT_FOUND: &str = "見つかりません";

/// What the list shows of a report.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub id: String,
    pub app: String,
    pub version: String,
    pub platform: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub summary: String,
    /// Bytes of the text.
    pub size: i64,
    /// ms.
    pub created_at: i64,
    /// ms.
    pub expires_at: i64,
}

#[derive(Serialize)]
pub struct ReportWithText {
    #[serde(flatten)]
    pub report: Report,
    pub text: String,
}

#[derive(Serialize)]
pub struct Created {
    pub id: String,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Deserialize)]
pub struct NewReport {
    schema: u32,
    app: String,
    version: String,
    platform: String,
    os: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    device: Option<String>,
    text: String,
}

fn ttl_ms() -> i64 {
    TTL.as_millis() as i64
}

/// `a-z`, `0-9` and `-`, starting with a letter.
fn valid_name(s: &str) -> bool {
    s.len() <= 32
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_version(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

/// One line of at most `max` characters.
fn valid_line(s: &str, max: usize) -> bool {
    s.chars().count() <= max && !s.chars().any(char::is_control)
}

fn invalid(field: &str) -> AppError {
    AppError::bad_request(format!("{field} の形式か長さが正しくありません"))
}

fn too_large() -> AppError {
    AppError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        "レポートは 2 MiB までです",
    )
}

impl NewReport {
    fn check(&self) -> AppResult<()> {
        if self.schema != 1 {
            return Err(AppError::bad_request_with(
                "unsupported_schema",
                "このサーバーが対応していない形式です",
            ));
        }
        if !valid_name(&self.app) {
            return Err(invalid("app"));
        }
        if !valid_version(&self.version) {
            return Err(invalid("version"));
        }
        if !valid_name(&self.platform) {
            return Err(invalid("platform"));
        }
        if self.os.trim().is_empty() || !valid_line(&self.os, 128) {
            return Err(invalid("os"));
        }
        if !valid_line(&self.summary, 200) {
            return Err(invalid("summary"));
        }
        if let Some(d) = &self.device
            && (d.trim().is_empty() || !valid_line(d, 64))
        {
            return Err(invalid("device"));
        }
        if self.text.is_empty() {
            return Err(invalid("text"));
        }
        if self.text.len() > MAX_TEXT_BYTES {
            return Err(too_large());
        }
        Ok(())
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// The body is read only after the checks that need no body, and with a slot.
pub async fn create(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    request: Request,
) -> AppResult<(StatusCode, Json<Created>)> {
    if !is_json(request.headers()) {
        return Err(AppError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Content-Type は application/json にしてください",
        ));
    }
    let slot = state
        .report_uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            AppError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "busy",
                "他のレポートを受け取り中です。少し待ってから送ってください",
            )
        })?;
    let body = tokio::time::timeout(BODY_TIMEOUT, Bytes::from_request(request, &()))
        .await
        .map_err(|_| {
            AppError::new(
                StatusCode::REQUEST_TIMEOUT,
                "timeout",
                "時間内に受け取れませんでした",
            )
        })?
        .map_err(|e| {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                too_large()
            } else {
                AppError::bad_request("受け取れませんでした")
            }
        })?;
    // The parser's message may quote the content: it goes neither to the log nor to the answer
    let new: NewReport = serde_json::from_slice(&body)
        .map_err(|_| AppError::bad_request("JSON の形式が正しくありません"))?;
    drop(body);
    new.check()?;
    let created = tokio::spawn(async move {
        // Kept until the report is stored, even if the sender goes away
        let _slot = slot;
        store(state, me.login_name, new).await
    })
    .await
    .map_err(AppError::internal)??;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn store(state: SharedState, login: String, new: NewReport) -> AppResult<Created> {
    let _guard = state.reports_lock.lock().await;
    let id = new_id();
    let dir = state.config.reports_dir();
    let part = dir.join(format!("{id}.part"));
    let file = dir.join(format!("{id}.txt"));
    if let Err(e) = write_file(&dir, &part, &file, new.text.as_bytes()).await {
        remove_file(&part).await;
        remove_file(&file).await;
        return Err(e.into());
    }
    let now = now_ms();
    match insert(&state, &id, &login, &new, now).await {
        Ok(dropped) => {
            for old in dropped {
                remove_file(&dir.join(format!("{old}.txt"))).await;
            }
            Ok(Created {
                id,
                created_at: now,
                expires_at: now + ttl_ms(),
            })
        }
        Err(e) => {
            remove_file(&file).await;
            Err(e.into())
        }
    }
}

/// Adds the row and takes out the user's oldest ones over the limits, in one transaction.
/// Returns the ids taken out (their files are still there).
async fn insert(
    state: &SharedState,
    id: &str,
    login: &str,
    new: &NewReport,
    now: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "INSERT INTO reports (id, login_name, device, app, version, platform, os, summary, size, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(login)
    .bind(&new.device)
    .bind(&new.app)
    .bind(&new.version)
    .bind(&new.platform)
    .bind(&new.os)
    .bind(&new.summary)
    .bind(new.text.len() as i64)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let dropped: Vec<String> = sqlx::query_scalar(
        "DELETE FROM reports WHERE id IN (
             SELECT id FROM (
                 SELECT id, ROW_NUMBER() OVER newest AS n, SUM(size) OVER newest AS total
                 FROM reports WHERE login_name = ? WINDOW newest AS (ORDER BY id DESC)
             ) WHERE n > ? OR total > ?
         ) RETURNING id",
    )
    .bind(login)
    .bind(MAX_REPORTS)
    .bind(MAX_TOTAL_BYTES)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(dropped)
}

async fn write_file(dir: &Path, part: &Path, file: &Path, text: &[u8]) -> std::io::Result<()> {
    let mut out = tokio::fs::File::create(part).await?;
    out.write_all(text).await?;
    out.flush().await?;
    out.sync_all().await?;
    tokio::fs::rename(part, file).await?;
    // The name is on disk before the row says the file is there
    #[cfg(unix)]
    tokio::fs::File::open(dir).await?.sync_all().await?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// A file that cannot be removed now is removed by [`cleanup`] later.
async fn remove_file(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("pinohub: cannot remove a report file: {e}");
    }
}

const SELECT: &str =
    "SELECT id, device, app, version, platform, os, summary, size, created_at FROM reports";

fn report_of(r: &sqlx::sqlite::SqliteRow) -> Report {
    let created_at: i64 = r.get("created_at");
    Report {
        id: r.get("id"),
        app: r.get("app"),
        version: r.get("version"),
        platform: r.get("platform"),
        os: r.get("os"),
        device: r.get("device"),
        summary: r.get("summary"),
        size: r.get("size"),
        created_at,
        expires_at: created_at + ttl_ms(),
    }
}

/// The user's report that has not expired.
async fn find(state: &SharedState, id: &str, user: &Profile) -> AppResult<Report> {
    let row = sqlx::query(&format!(
        "{SELECT} WHERE id = ? AND login_name = ? AND created_at > ?"
    ))
    .bind(id)
    .bind(&user.login_name)
    .bind(now_ms() - ttl_ms())
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AppError::not_found(NOT_FOUND))?;
    Ok(report_of(&row))
}

#[derive(Deserialize)]
pub struct ListQuery {
    app: Option<String>,
    limit: Option<i64>,
}

/// The user's reports, newest first, without their text.
pub async fn list(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> AppResult<Json<Vec<Report>>> {
    let Query(q) = query.map_err(|_| AppError::bad_request("クエリの形式が正しくありません"))?;
    if q.app.as_deref().is_some_and(|a| !valid_name(a)) {
        return Err(invalid("app"));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, MAX_REPORTS);
    let rows = sqlx::query(&format!(
        "{SELECT} WHERE login_name = ? AND created_at > ? AND (? IS NULL OR app = ?)
         ORDER BY id DESC LIMIT ?"
    ))
    .bind(&me.login_name)
    .bind(now_ms() - ttl_ms())
    .bind(&q.app)
    .bind(&q.app)
    .bind(limit)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(rows.iter().map(report_of).collect()))
}

async fn open(state: &SharedState, id: &str) -> AppResult<tokio::fs::File> {
    let path = state.config.reports_dir().join(format!("{id}.txt"));
    match tokio::fs::File::open(path).await {
        Ok(f) => Ok(f),
        // Deleted since the row was read
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(AppError::not_found(NOT_FOUND)),
        Err(e) => Err(e.into()),
    }
}

pub async fn get_one(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    UrlPath(id): UrlPath<String>,
) -> AppResult<Json<ReportWithText>> {
    let report = find(&state, &id, &me).await?;
    let mut file = open(&state, &report.id).await?;
    let mut text = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut file, &mut text).await?;
    Ok(Json(ReportWithText { report, text }))
}

pub async fn raw(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    UrlPath(id): UrlPath<String>,
) -> AppResult<Response> {
    let report = find(&state, &id, &me).await?;
    let file = open(&state, &report.id).await?;
    let length = file.metadata().await?.len();
    let mut res = Body::from_stream(ReaderStream::new(file)).into_response();
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // The name is made from the server's id only, never from what the sender said
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"report-{}.txt\"",
        report.id
    )) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

pub async fn delete(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<Profile>,
    UrlPath(id): UrlPath<String>,
) -> AppResult<StatusCode> {
    let report = find(&state, &id, &me).await?;
    tokio::spawn(async move {
        let _guard = state.reports_lock.lock().await;
        let gone = sqlx::query("DELETE FROM reports WHERE id = ? AND login_name = ?")
            .bind(&report.id)
            .bind(&me.login_name)
            .execute(&state.pool)
            .await?
            .rows_affected();
        // Deleted by another request since it was found
        if gone == 0 {
            return Err(AppError::not_found(NOT_FOUND));
        }
        remove_file(
            &state
                .config
                .reports_dir()
                .join(format!("{}.txt", report.id)),
        )
        .await;
        Ok(())
    })
    .await
    .map_err(AppError::internal)??;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether a file name is one [`store`] makes (`<ULID>.txt` or `.part`), so nothing else is
/// ever removed from the directory.
fn report_file(name: &str) -> Option<(&str, &str)> {
    let (id, extension) = name.rsplit_once('.')?;
    (matches!(extension, "txt" | "part") && ulid::Ulid::from_string(id).is_ok())
        .then_some((id, extension))
}

/// Removes the expired reports, the files without a row and the rows without a file (left by a
/// crash or a removal that failed). Returns how many expired.
pub async fn cleanup(state: &SharedState, now: i64) -> Result<usize, sqlx::Error> {
    let _guard = state.reports_lock.lock().await;
    let dir = state.config.reports_dir();
    let expired: Vec<String> =
        sqlx::query_scalar("DELETE FROM reports WHERE created_at <= ? RETURNING id")
            .bind(now - ttl_ms())
            .fetch_all(&state.pool)
            .await?;
    for id in &expired {
        remove_file(&dir.join(format!("{id}.txt"))).await;
    }

    let ids: HashSet<String> = sqlx::query_scalar("SELECT id FROM reports")
        .fetch_all(&state.pool)
        .await?
        .into_iter()
        .collect();
    let mut entries = tokio::fs::read_dir(&dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some((id, extension)) = name.to_str().and_then(report_file) else {
            continue;
        };
        if extension == "part" || !ids.contains(id) {
            remove_file(&entry.path()).await;
        }
    }
    for id in &ids {
        // Only when the file is surely gone (not when it cannot be looked at)
        if matches!(
            tokio::fs::try_exists(dir.join(format!("{id}.txt"))).await,
            Ok(false)
        ) {
            sqlx::query("DELETE FROM reports WHERE id = ?")
                .bind(id)
                .execute(&state.pool)
                .await?;
        }
    }
    Ok(expired.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_versions_are_checked() {
        for ok in ["pinohub", "disnans", "a", "windows", "x-1"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "1a", "-a", "A", "a_b", "../a", "a b", &"a".repeat(33)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_version("v0.3.16-beta.5"));
        assert!(valid_version("1.0.0+abc_1"));
        for bad in ["", "1.0 beta", "1/2", "1\n", &"1".repeat(65)] {
            assert!(!valid_version(bad), "{bad}");
        }
        assert!(valid_line("Android 16 (API 36) / Pixel 9", 128));
        assert!(!valid_line("a\nb", 128));
    }
}
