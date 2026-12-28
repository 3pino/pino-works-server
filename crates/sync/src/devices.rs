//! How each device which has a folder stands, from what it last said.

use pinohub_sync_protocol::api::DeviceReport;
use pinohub_sync_protocol::{Device, rules};
use sqlx::{Row, SqliteConnection};

use crate::naming::Names;
use crate::{WATCHER_AGE, db};

/// The files changed after `seq` by others than the device.
async fn pending(
    conn: &mut SqliteConnection,
    folder: &str,
    device: &str,
    seq: i64,
) -> Result<u64, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM entries
         WHERE folder = ? AND seq > ? AND kind != 'dir' AND (maker IS NULL OR maker != ?)",
    )
    .bind(folder)
    .bind(seq)
    .bind(device)
    .fetch_one(conn)
    .await?;
    Ok(count as u64)
}

pub(crate) async fn report(
    conn: &mut SqliteConnection,
    folder: &str,
    device: &str,
    login: &str,
    report: &DeviceReport,
    conditions: bool,
) -> Result<(), sqlx::Error> {
    let seq = i64::try_from(report.seq).unwrap_or(i64::MAX);
    let done = !report.paused && !report.syncing && pending(conn, folder, device, seq).await? == 0;
    let now = db::now_ms();
    let name: String = report.name.chars().take(100).collect();
    sqlx::query(
        "INSERT INTO reports
             (folder, device, login, name, mobile, seq, syncing, paused, at_ms, synced_ms, conditions)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (folder, device) DO UPDATE SET login = excluded.login, name = excluded.name,
             mobile = excluded.mobile, seq = excluded.seq, syncing = excluded.syncing, paused = excluded.paused,
             at_ms = excluded.at_ms, synced_ms = COALESCE(excluded.synced_ms, reports.synced_ms),
             conditions = excluded.conditions",
    )
    .bind(folder)
    .bind(device)
    .bind(login)
    .bind(name)
    .bind(report.mobile)
    .bind(seq)
    .bind(report.syncing)
    .bind(report.paused)
    .bind(now)
    .bind(done.then_some(now))
    .bind(conditions)
    .execute(conn)
    .await?;
    Ok(())
}

/// The devices which have the folder. One which has not said anything for long is left out.
pub(crate) async fn list(
    conn: &mut SqliteConnection,
    folder: &str,
    names: &Names,
) -> Result<Vec<Device>, sqlx::Error> {
    let now = db::now_ms();
    let since = now.saturating_sub(WATCHER_AGE.as_millis() as i64);
    let rows = sqlx::query("SELECT * FROM reports WHERE folder = ? AND at_ms >= ? ORDER BY device")
        .bind(folder)
        .bind(since)
        .fetch_all(&mut *conn)
        .await?;
    let mut devices = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("device")?;
        let pending = pending(conn, folder, &id, row.try_get("seq")?).await?;
        let login: String = row.try_get("login")?;
        let name = match names.of(&id, &login) {
            Some(name) => name.to_owned(),
            None => row.try_get("name")?,
        };
        devices.push(Device {
            name,
            mobile: row.try_get("mobile")?,
            status: rules::device_status(
                row.try_get("paused")?,
                row.try_get("syncing")?,
                now - row.try_get::<i64, _>("at_ms")?,
                pending,
            ),
            pending,
            synced_ms: row.try_get("synced_ms")?,
            outdated: !row.try_get::<bool, _>("conditions")?,
            id,
        });
    }
    Ok(devices)
}

/// The device does not have the folder any more: it is neither listed nor told about changes.
pub(crate) async fn leave(
    conn: &mut SqliteConnection,
    folder: &str,
    device: &str,
) -> Result<(), sqlx::Error> {
    for statement in [
        "DELETE FROM reports WHERE folder = ? AND device = ?",
        "DELETE FROM watchers WHERE folder = ? AND device = ?",
    ] {
        sqlx::query(statement)
            .bind(folder)
            .bind(device)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
