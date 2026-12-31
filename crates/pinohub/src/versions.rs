//! What each device has installed: its OS and the 3pino Works apps, as its pinohub said in its last
//! `hello`. The server's owner reads it with `pino-works-server devices`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, Row, SqliteConnection, SqlitePool};

// What one device can make the server keep (as the reports' `os`, `app` and `version`)
const MAX_OS_LEN: usize = 128;
const MAX_APPS: usize = 32;
const MAX_APP_LEN: usize = 32;
const MAX_VERSION_LEN: usize = 64;

/// Keeps what a device's `hello` said. An older pinohub says no apps: what a newer one said before
/// no longer holds, so it is removed.
pub async fn record(
    pool: &SqlitePool,
    device: &str,
    os: &str,
    apps: &BTreeMap<String, String>,
) -> Result<(), sqlx::Error> {
    if apps.is_empty() {
        sqlx::query("DELETE FROM device_versions WHERE device = ?")
            .bind(device)
            .execute(pool)
            .await?;
        return Ok(());
    }
    let short = |s: &str, max: usize| s.chars().take(max).collect::<String>();
    let apps: BTreeMap<String, String> = apps
        .iter()
        .take(MAX_APPS)
        .map(|(app, version)| (short(app, MAX_APP_LEN), short(version, MAX_VERSION_LEN)))
        .collect();
    sqlx::query(
        "INSERT INTO device_versions (device, os, apps) VALUES (?, ?, ?)
         ON CONFLICT(device) DO UPDATE SET os = excluded.os, apps = excluded.apps",
    )
    .bind(device)
    .bind(short(os, MAX_OS_LEN))
    .bind(serde_json::to_string(&apps).unwrap_or_default())
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Device {
    /// The owner's Tailscale login name.
    pub user: String,
    pub device: String,
    /// The OS with its version; `android`, `windows` or `linux` when the device has not said.
    pub os: String,
    /// The installed apps and their versions. None: the device has not said.
    pub apps: Option<BTreeMap<String, String>>,
    /// The server's local time.
    pub last_seen: String,
}

/// Every device, by user and name. Reads the DB of the running server without changing it.
pub async fn list(db: &Path) -> Result<Vec<Device>, sqlx::Error> {
    let options = SqliteConnectOptions::new().filename(db).read_only(true);
    let mut conn = SqliteConnection::connect_with(&options).await?;
    let rows = sqlx::query(
        "SELECT d.login_name, d.name, d.platform, v.os, v.apps,
                strftime('%Y-%m-%d %H:%M', d.last_seen / 1000, 'unixepoch', 'localtime') AS seen
         FROM devices d LEFT JOIN device_versions v ON v.device = d.id
         ORDER BY d.login_name, d.name, d.last_seen DESC",
    )
    .fetch_all(&mut conn)
    .await?;
    conn.close().await?;
    // The devices choose these strings and a terminal shows them
    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
    Ok(rows
        .into_iter()
        .map(|r| {
            let os = r.get::<Option<String>, _>("os").filter(|os| !os.is_empty());
            let apps = r.get::<Option<String>, _>("apps").map(|json| {
                serde_json::from_str::<BTreeMap<String, String>>(&json)
                    .unwrap_or_default()
                    .iter()
                    .map(|(app, version)| (clean(app), clean(version)))
                    .collect()
            });
            Device {
                user: clean(r.get("login_name")),
                device: clean(r.get("name")),
                os: clean(&os.unwrap_or_else(|| r.get("platform"))),
                apps,
                last_seen: r.get("seen"),
            }
        })
        .collect())
}

/// The table of `pino-works-server devices`: one line for a device, one column for an app.
pub fn table(devices: &[Device]) -> String {
    if devices.is_empty() {
        return "No devices\n".into();
    }
    let mut others: BTreeSet<&str> = devices
        .iter()
        .flat_map(|d| d.apps.iter().flat_map(|apps| apps.keys()))
        .map(String::as_str)
        .collect();
    let mut apps = Vec::new();
    if others.remove("pinohub") {
        apps.push("pinohub");
    }
    apps.extend(others);

    let mut header: Vec<String> = ["USER", "DEVICE", "OS"].map(String::from).into();
    header.extend(apps.iter().map(|app| app.to_uppercase()));
    header.push("LAST SEEN".into());
    let mut rows = vec![header];
    for d in devices {
        let mut row = vec![d.user.clone(), d.device.clone(), d.os.clone()];
        row.extend(apps.iter().map(|app| match &d.apps {
            Some(installed) => installed.get(*app).map_or("-", String::as_str).to_owned(),
            None => "?".to_owned(),
        }));
        row.push(d.last_seen.clone());
        rows.push(row);
    }

    // A Japanese name takes two columns of a terminal for a character
    let width = |s: &str| {
        s.chars()
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum::<usize>()
    };
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|i| rows.iter().map(|row| width(&row[i])).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell}{}", " ".repeat(w - width(cell))))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out.push_str("\n-: not installed");
    if devices.iter().any(|d| d.apps.is_none()) {
        out.push_str(
            ", ?: not reported (an older Pinohub, or not connected since the server update)",
        );
    }
    out.push('\n');
    out
}
