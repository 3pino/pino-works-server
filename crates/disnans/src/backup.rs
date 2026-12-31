//! 内蔵のバックアップ（DB・共有フォルダ・添付の実体）。
//!
//! 置き場所は `<データ>/backup/generations/<時刻>/`（時刻は `YYYYMMDD-HHMMSS-mmm`、UTC）。`data/` と `share/` の
//! 全体をコピーする（共有は別のディスクにあり、SMB はその場で書き換えるので、ハードリンクは使わない）。
//! [`KEEP_GENERATIONS`] 世代まで残し、古いものは消す。
//!
//! 実行: 自動更新で入れ替える直前、と、前回から [`INTERVAL`] たったとき（起動の数分後から、10 分ごとに確認）。
//! `DISNANS_BACKUP=0` で両方とも止める。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::state::SharedState;

/// 残す世代の数。
pub const KEEP_GENERATIONS: usize = 7;
/// 定期のバックアップの間隔。
pub const INTERVAL: Duration = Duration::from_secs(24 * 3600);
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(120);
const CHECK_EVERY: Duration = Duration::from_secs(600);

/// `DISNANS_BACKUP=0` のとき以外は有効。
pub fn enabled() -> bool {
    std::env::var("DISNANS_BACKUP")
        .map(|v| v != "0")
        .unwrap_or(true)
}

fn generations_dir(config: &Config) -> PathBuf {
    config.backup_dir().join("generations")
}

/// One complete `data/` + `share/` copy under `backup/generations/<time>`. The write lock stops
/// Disnans' own writers; a file changed by another writer makes the copy fail and be retried.
/// Returns the time (the name of the generation).
pub async fn run(state: &SharedState) -> Result<String, String> {
    crate::smb::import_before_backup(state).await;
    let _guard = state.write_lock().await;
    let root = generations_dir(&state.config);
    std::fs::create_dir_all(&root).map_err(|e| format!("Cannot create the backup folder: {e}"))?;
    let mut ts = stamp(now_ms());
    while root.join(&ts).exists() {
        tokio::time::sleep(Duration::from_millis(1)).await;
        ts = stamp(now_ms());
    }
    // Unfinished copies of an interrupted run. Only this task makes them while the server runs.
    for item in std::fs::read_dir(&root).map_err(|e| e.to_string())? {
        let item = item.map_err(|e| e.to_string())?;
        if item
            .file_name()
            .to_string_lossy()
            .starts_with(".disnans-backup-")
        {
            std::fs::remove_dir_all(item.path()).map_err(|e| e.to_string())?;
        }
    }
    require_room(state, &root).await?;
    crate::offline_backup::create_generation(
        &state.config.data_dir,
        &root.join(&ts),
        state.config.storage(),
    )
    .await
    .map_err(|e| e.to_string())?;
    prune_generations(&root, KEEP_GENERATIONS)
        .map_err(|e| format!("Cannot remove old backup generations: {e}"))?;
    tracing::info!(backup = %ts, "Backed up the database and the shared folder");
    Ok(ts)
}

/// Do not fill the server's disk: a copy must leave as much free space as it takes.
async fn require_room(state: &SharedState, root: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let folders = [
            state.config.share_root(),
            state.config.files_dir(),
            state.config.avatars_dir(),
            state.config.plugins_dir(),
            state.config.thumbs_dir(),
        ];
        let database = state.config.db_path();
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut needed = std::fs::metadata(database)
                .map_err(|e| e.to_string())?
                .len();
            for folder in folders {
                if folder.is_dir() {
                    // The share root also holds the data itself, with these generations, and
                    // Pinohub Sync's own files, which are not copied.
                    let skip = [crate::config::APP_DATA_DIR, ".disnans-sync"];
                    needed += crate::webdav::usage::usage(&folder, &skip)
                        .map_err(|e| e.to_string())?
                        .size;
                }
            }
            let disk = rustix::fs::statvfs(&root).map_err(|e| e.to_string())?;
            if disk.f_bavail.saturating_mul(disk.f_frsize) < needed.saturating_mul(2) {
                return Err(format!(
                    "Not enough free space for a backup of {needed} bytes"
                ));
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())??;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (state, root);
    Ok(())
}

/// Keep the newest `keep` generations. Other entries in the folder are left alone.
fn prune_generations(root: &Path, keep: usize) -> std::io::Result<()> {
    let mut stamps = Vec::new();
    for item in std::fs::read_dir(root)? {
        let item = item?;
        if let Some(name) = item.file_name().to_str()
            && is_stamp(name)
            && item.file_type()?.is_dir()
        {
            stamps.push(name.to_owned());
        }
    }
    stamps.sort();
    for old in stamps.iter().rev().skip(keep) {
        std::fs::remove_dir_all(root.join(old))?;
    }
    Ok(())
}

/// 定期のバックアップ。前回から [`INTERVAL`] たっていれば作る。
pub fn spawn_daily_task(state: SharedState) {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            let due = match newest_generation_time(&generations_dir(&state.config)) {
                None => true,
                Some(t) => SystemTime::now()
                    .duration_since(t)
                    .map(|age| age >= INTERVAL)
                    .unwrap_or(false),
            };
            if due && let Err(e) = run(&state).await {
                tracing::warn!("定期のバックアップに失敗しました: {e}");
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

fn newest_generation_time(root: &Path) -> Option<SystemTime> {
    std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(is_stamp))
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
}

/// YYYYMMDD-HHMMSS-mmm（19 文字。- は 8 と 15 の位置）
fn is_stamp(stamp: &str) -> bool {
    stamp.len() == 19
        && stamp.bytes().enumerate().all(|(i, b)| {
            if i == 8 || i == 15 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// UNIX 時間（ミリ秒）を `YYYYMMDD-HHMMSS-mmm`（UTC）にする。文字列の順が時間の順になる。
pub fn stamp(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let secs = rem / 1000;
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}-{:03}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60,
        rem % 1000
    )
}

/// 1970-01-01 からの日数を（年、月、日）にする（Howard Hinnant の civil_from_days）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_utc_and_sort_by_time() {
        // 2024-01-01T00:00:00.000Z
        assert_eq!(stamp(1_704_067_200_000), "20240101-000000-000");
        assert_eq!(stamp(1_704_067_200_123), "20240101-000000-123");
        // 2024 はうるう年
        assert_eq!(stamp(1_709_164_800_000), "20240229-000000-000");
        assert!(stamp(1_704_067_200_000) < stamp(1_704_067_200_001));
        assert!(stamp(1_704_067_199_999) < stamp(1_704_067_200_000));
    }

    #[test]
    fn prune_keeps_the_newest_generations_and_leaves_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ts = |i: i64| stamp(1_704_067_200_000 + i * 1000);
        for i in 0..KEEP_GENERATIONS as i64 + 2 {
            std::fs::create_dir(root.join(ts(i))).unwrap();
        }
        std::fs::create_dir(root.join("kept by hand")).unwrap();
        prune_generations(root, KEEP_GENERATIONS).unwrap();

        assert!(!root.join(ts(0)).exists() && !root.join(ts(1)).exists());
        assert!(root.join(ts(2)).is_dir() && root.join("kept by hand").is_dir());
        assert_eq!(
            std::fs::read_dir(root).unwrap().count(),
            KEEP_GENERATIONS + 1
        );
    }
}
