//! Messages for the devices: kept in SQLite until they expire, sent to the connected devices at
//! once, and to the others when they connect again (everything after the last one they confirmed).

use std::time::Duration;

use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::SharedState;
use crate::db::now_ms;

/// The longest a message is kept (also how long clips are kept).
pub const MAX_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How often expired messages and old clips are removed.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The most messages sent at once when a device connects (the rest after its ack).
pub const REPLAY_LIMIT: i64 = 500;

/// One message as the device gets it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Delivered {
    pub seq: i64,
    pub app: String,
    pub data: serde_json::Value,
    /// When it was sent (ms).
    pub at: i64,
}

pub async fn has_device(pool: &SqlitePool, login_name: &str) -> Result<bool, sqlx::Error> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM devices WHERE login_name = ? LIMIT 1")
            .bind(login_name)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

/// Keeps a message for the user's devices (`device`: only that one) and hands it to the
/// connected ones. A user without a device gets nothing kept (None).
pub async fn send(
    state: &SharedState,
    login_name: &str,
    device: Option<&str>,
    app: &str,
    data: &serde_json::Value,
    ttl: Duration,
) -> Result<Option<i64>, sqlx::Error> {
    if !has_device(&state.pool, login_name).await? {
        return Ok(None);
    }
    let now = now_ms();
    let ttl = ttl.min(MAX_TTL).as_millis() as i64;
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO messages (login_name, device, app, data, created_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?) RETURNING seq",
    )
    .bind(login_name)
    .bind(device)
    .bind(app)
    .bind(data.to_string())
    .bind(now)
    .bind(now + ttl)
    .fetch_one(&state.pool)
    .await?;
    state.hub.deliver(
        login_name,
        device,
        &Delivered {
            seq,
            app: app.to_owned(),
            data: data.clone(),
            at: now,
        },
    );
    Ok(Some(seq))
}

/// The newest message number so far (0 before the first).
async fn last_seq(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    let seq: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'messages'")
            .fetch_optional(pool)
            .await?;
    Ok(seq.unwrap_or(0))
}

pub enum DeviceError {
    /// The id is already another user's device.
    OtherUser,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for DeviceError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// Records a device when it connects; returns the last message it confirmed. A new device
/// starts at the newest message (it does not get what was sent before it existed).
pub async fn register_device(
    pool: &SqlitePool,
    id: &str,
    login_name: &str,
    name: &str,
    platform: &str,
) -> Result<i64, DeviceError> {
    let now = now_ms();
    let row = sqlx::query("SELECT login_name, acked FROM devices WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    if let Some(row) = row {
        if row.get::<String, _>("login_name") != login_name {
            return Err(DeviceError::OtherUser);
        }
        sqlx::query("UPDATE devices SET name = ?, platform = ?, last_seen = ? WHERE id = ?")
            .bind(name)
            .bind(platform)
            .bind(now)
            .bind(id)
            .execute(pool)
            .await?;
        return Ok(row.get("acked"));
    }
    let acked = last_seq(pool).await?;
    sqlx::query(
        "INSERT INTO devices (id, login_name, name, platform, acked, created_at, last_seen)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(login_name)
    .bind(name)
    .bind(platform)
    .bind(acked)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(acked)
}

/// The kept messages for a device after `after` (oldest first, at most [`REPLAY_LIMIT`]).
pub async fn pending(
    pool: &SqlitePool,
    login_name: &str,
    device: &str,
    after: i64,
) -> Result<Vec<Delivered>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT seq, app, data, created_at FROM messages
         WHERE login_name = ? AND seq > ? AND expires_at > ? AND (device IS NULL OR device = ?)
         ORDER BY seq LIMIT ?",
    )
    .bind(login_name)
    .bind(after)
    .bind(now_ms())
    .bind(device)
    .bind(REPLAY_LIMIT)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Delivered {
            seq: r.get("seq"),
            app: r.get("app"),
            data: serde_json::from_str(r.get::<&str, _>("data")).unwrap_or(serde_json::Value::Null),
            at: r.get("created_at"),
        })
        .collect())
}

/// The device confirmed every message up to `seq`.
pub async fn ack(pool: &SqlitePool, device: &str, seq: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE devices SET acked = MAX(acked, ?), last_seen = ? WHERE id = ?")
        .bind(seq)
        .bind(now_ms())
        .bind(device)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn touch_device(pool: &SqlitePool, device: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE devices SET last_seen = ? WHERE id = ?")
        .bind(now_ms())
        .bind(device)
        .execute(pool)
        .await?;
    Ok(())
}

/// Removes the expired messages, the clips older than [`MAX_TTL`] and the expired reports.
pub async fn cleanup(state: &SharedState, now: i64) -> Result<(), sqlx::Error> {
    let gone = sqlx::query("DELETE FROM messages WHERE expires_at <= ?")
        .bind(now)
        .execute(&state.pool)
        .await?
        .rows_affected();
    let cutoff = now - MAX_TTL.as_millis() as i64;
    let old: Vec<String> = sqlx::query_scalar("SELECT id FROM clips WHERE created_at < ?")
        .bind(cutoff)
        .fetch_all(&state.pool)
        .await?;
    for id in &old {
        crate::clips::remove(state, id).await?;
    }
    let reports = crate::reports::cleanup(state, now).await?;
    if gone > 0 || !old.is_empty() || reports > 0 {
        tracing::info!(
            messages = gone,
            clips = old.len(),
            reports,
            "pinohub: removed old data"
        );
    }
    Ok(())
}

pub fn spawn_cleanup(state: SharedState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CLEANUP_INTERVAL);
        loop {
            tick.tick().await;
            if let Err(e) = cleanup(&state, now_ms()).await {
                tracing::warn!("pinohub: cleanup failed: {e}");
            }
        }
    });
}
