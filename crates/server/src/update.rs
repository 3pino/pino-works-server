//! Automatic update (only with `PINO_AUTO_UPDATE=1`).
//!
//! Polls the latest GitHub release of this repository. When it is a newer stable version, downloads
//! the asset, checks its sha256, checks that `--version` answers the expected line, backs up every
//! app's data, keeps the current binary as `.prev`, and swaps the binary atomically.
//! Then the server stops and exits with [`RESTART_EXIT_CODE`]; systemd (`Restart=on-failure`)
//! starts the new binary. Failures are logged and retried on the next round; after
//! [`MAX_FAILURES`] failures with one version, that version is skipped until the next start.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::Apps;

/// The production release API. Not configurable from the environment (tests pass their own URL).
pub const RELEASE_API_URL: &str =
    "https://api.github.com/repos/3pino/pino-works-server/releases/latest";
/// The Linux x86_64 asset. Its checksum is `<asset>.sha256`.
pub const ASSET_NAME: &str = "pino-works-server_linux-x64";
/// The binary's name (`--version` answers `<BINARY_NAME> <version>`).
pub const BINARY_NAME: &str = "pino-works-server";
/// Exit code after a swap (EX_TEMPFAIL). systemd's `Restart=on-failure` restarts on non-zero.
pub const RESTART_EXIT_CODE: i32 = 75;
/// Failures with one version before giving up on it until the next start.
pub const MAX_FAILURES: u32 = 3;
/// Delay before the first check (avoid the start-up rush).
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
/// Interval between checks (6/hour, well under GitHub's unauthenticated 60/hour).
pub const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
const MAX_BINARY_BYTES: u64 = 200 * 1024 * 1024;
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// A restart request, set after a swap so that the server stops gracefully.
#[derive(Default)]
pub struct Restart {
    requested: AtomicBool,
    notify: Notify,
}

impl Restart {
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Waits until a restart is requested.
    pub async fn wait(&self) {
        loop {
            // Create the future before checking, so a concurrent request is not missed
            let notified = self.notify.notified();
            if self.requested() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// The first 64 hex digits of sha256sum's output (`<hex>  <name>` or `<hex>`), lowercased.
pub fn parse_sha256_line(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| token.to_ascii_lowercase())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What `--version` prints (`pino-works-server 1.2.3`).
pub fn version_line(version: &str) -> String {
    format!("{BINARY_NAME} {version}")
}

/// A stable (no pre-release, no build metadata) version newer than `current`.
fn is_stable_upgrade(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| semver::Version::parse(s.trim().trim_start_matches('v')).ok();
    match (parse(candidate), parse(current)) {
        (Some(c), Some(cur)) => {
            c.pre.is_empty() && c.build.is_empty() && c.cmp_precedence(&cur).is_gt()
        }
        _ => false,
    }
}

fn select_assets(release: &Release) -> Option<(&Asset, &Asset)> {
    let bin = release.assets.iter().find(|a| a.name == ASSET_NAME)?;
    let sha_name = format!("{ASSET_NAME}.sha256");
    let sha = release.assets.iter().find(|a| a.name == sha_name)?;
    Some((bin, sha))
}

/// Runs right before the swap (backups).
pub type BeforeSwap = Box<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// The updater: where to look, and which executable to replace (tests replace both).
pub struct Updater {
    client: reqwest::Client,
    api_url: String,
    current: String,
    exe: PathBuf,
    failures: Mutex<HashMap<String, u32>>,
    before_swap: Option<BeforeSwap>,
}

impl Updater {
    pub fn new(api_url: String, current: &str, exe: PathBuf) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent(format!("{BINARY_NAME}/{current}"))
            .timeout(DOWNLOAD_TIMEOUT)
            .build()
            .map_err(|e| format!("cannot create the HTTP client: {e}"))?;
        Ok(Self {
            client,
            api_url,
            current: current.to_owned(),
            exe,
            failures: Mutex::new(HashMap::new()),
            before_swap: None,
        })
    }

    /// Runs `f` after the new binary is verified and before the current one is replaced.
    pub fn with_before_swap(mut self, f: BeforeSwap) -> Self {
        self.before_swap = Some(f);
        self
    }

    /// One check. Returns the new version when the binary was replaced.
    pub async fn check_once(&self) -> Result<Option<String>, String> {
        let body = self
            .client
            .get(&self.api_url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("cannot fetch the latest release: {e}"))?
            .text()
            .await
            .map_err(|e| format!("cannot read the latest release: {e}"))?;
        let release: Release = serde_json::from_str(&body)
            .map_err(|e| format!("the latest release is malformed: {e}"))?;
        if release.draft || release.prerelease {
            return Ok(None);
        }
        let version = release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name)
            .to_owned();
        if !is_stable_upgrade(&version, &self.current) || self.given_up(&version) {
            return Ok(None);
        }
        match self.install(&release, &version).await {
            Ok(()) => Ok(Some(version)),
            Err(e) => {
                let n = self.record_failure(&version);
                Err(if n >= MAX_FAILURES {
                    format!("{e} ({version} failed {n} times; skipping it until the next start)")
                } else {
                    format!("{e} ({version}: failure {n}/{MAX_FAILURES}; retrying next round)")
                })
            }
        }
    }

    fn given_up(&self, version: &str) -> bool {
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(version)
            .is_some_and(|n| *n >= MAX_FAILURES)
    }

    fn record_failure(&self, version: &str) -> u32 {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.entry(version.to_owned()).or_insert(0);
        *n += 1;
        *n
    }

    async fn install(&self, release: &Release, version: &str) -> Result<(), String> {
        let (bin_asset, sha_asset) = select_assets(release)
            .ok_or_else(|| format!("the release has no {ASSET_NAME} and {ASSET_NAME}.sha256"))?;
        let sha_text = self
            .get_bytes(&sha_asset.browser_download_url, 4096)
            .await?;
        let sha_text =
            String::from_utf8(sha_text).map_err(|_| "the sha256 file is not UTF-8".to_owned())?;
        let expected = parse_sha256_line(&sha_text).ok_or("the sha256 file is malformed")?;
        let bytes = self
            .get_bytes(&bin_asset.browser_download_url, MAX_BINARY_BYTES)
            .await?;
        if sha256_hex(&bytes) != expected {
            return Err("sha256 mismatch".into());
        }
        let tmp = sibling(&self.exe, "update");
        let result = self.stage_and_swap(&bytes, &tmp, version).await;
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Writes the new binary next to the current one, checks `--version`, keeps the current one
    /// as `.prev`, and renames the new one into place.
    async fn stage_and_swap(&self, bytes: &[u8], tmp: &Path, version: &str) -> Result<(), String> {
        write_executable(tmp, bytes)
            .map_err(|e| format!("cannot write the temporary file: {e}"))?;
        check_version(tmp, version).await?;
        if let Some(before) = &self.before_swap {
            before().await;
        }
        std::fs::copy(&self.exe, sibling(&self.exe, "prev"))
            .map_err(|e| format!("cannot keep the current binary: {e}"))?;
        std::fs::rename(tmp, &self.exe).map_err(|e| format!("cannot replace the binary: {e}"))?;
        Ok(())
    }

    async fn get_bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>, String> {
        let res = self
            .client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("cannot download: {e}"))?;
        if res.content_length().is_some_and(|n| n > limit) {
            return Err("the asset is too large".into());
        }
        let bytes = res
            .bytes()
            .await
            .map_err(|e| format!("cannot download: {e}"))?;
        if bytes.len() as u64 > limit {
            return Err("the asset is too large".into());
        }
        Ok(bytes.to_vec())
    }
}

/// `<dir>/<exe name>.<suffix>`, next to the executable.
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| BINARY_NAME.into());
    exe.with_file_name(format!("{name}.{suffix}"))
}

#[cfg(unix)]
fn write_executable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn write_executable(_path: &Path, _bytes: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "the automatic update supports Linux only",
    ))
}

/// Runs the new binary with `--version` and checks that it answers the expected line.
async fn check_version(path: &Path, version: &str) -> Result<(), String> {
    // Right after writing, another thread's fork may still hold a writable descriptor of the file,
    // and exec fails with "Text file busy" (ETXTBSY). Wait a little and retry.
    let mut attempt = 0;
    let out = loop {
        attempt += 1;
        let mut cmd = tokio::process::Command::new(path);
        cmd.arg("--version").kill_on_drop(true);
        match tokio::time::timeout(VERSION_CHECK_TIMEOUT, cmd.output())
            .await
            .map_err(|_| "--version did not answer in time".to_owned())?
        {
            Ok(out) => break out,
            Err(e) if e.raw_os_error() == Some(26) && attempt < 5 => {
                tokio::time::sleep(Duration::from_millis(100 * attempt)).await;
            }
            Err(e) => return Err(format!("cannot run --version: {e}")),
        }
    };
    let got = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || got != version_line(version) {
        return Err(format!("--version answered something else ({got:?})"));
    }
    Ok(())
}

/// Backs up every app's data (called right before the swap). Failures are logged; the swap goes on.
async fn backup_all(apps: &Apps) {
    if disnans_server::backup::enabled() {
        match disnans_server::backup::run(&apps.disnans).await {
            Ok(ts) => tracing::info!("backed up disnans before the swap ({ts})"),
            Err(e) => {
                tracing::warn!("disnans backup before the swap failed (swapping anyway): {e}")
            }
        }
    }
    match offsave_server::backup::run(&apps.offsave).await {
        Ok(p) => tracing::info!("backed up offsave before the swap ({})", p.display()),
        Err(e) => tracing::warn!("offsave backup before the swap failed (swapping anyway): {e}"),
    }
    match pinohub_server::backup::run(apps.pinohub.state()).await {
        Ok(p) => tracing::info!("backed up pinohub before the swap ({})", p.display()),
        Err(e) => tracing::warn!("pinohub backup before the swap failed (swapping anyway): {e}"),
    }
    if let Some((sync, _)) = &apps.sync {
        match sync.backup().await {
            Ok(p) => tracing::info!("backed up sync before the swap ({})", p.display()),
            Err(e) => tracing::warn!("sync backup before the swap failed (swapping anyway): {e}"),
        }
    }
}

/// Checks periodically. After a swap, closes the apps' connections and requests a restart.
/// `api_url` is [`RELEASE_API_URL`] in production.
pub fn spawn_update_task(apps: Apps, restart: std::sync::Arc<Restart>, api_url: String) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("cannot start the automatic update (unknown executable path): {e}");
            return;
        }
    };
    let updater = match Updater::new(api_url, crate::VERSION, exe) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!("cannot start the automatic update: {e}");
            return;
        }
    };
    let for_backup = apps.clone();
    let updater = updater.with_before_swap(Box::new(move || {
        let apps = for_backup.clone();
        Box::pin(async move { backup_all(&apps).await })
    }));
    tracing::info!(
        "automatic update enabled (first check in {} s, then every {} min)",
        FIRST_CHECK_DELAY.as_secs(),
        CHECK_INTERVAL.as_secs() / 60
    );
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            match updater.check_once().await {
                Ok(Some(version)) => {
                    tracing::info!(
                        "replaced the server with {version}; restarting (exit code {RESTART_EXIT_CODE})"
                    );
                    apps.close_connections();
                    restart.request();
                    return;
                }
                Ok(None) => tracing::debug!("automatic update: no newer version"),
                Err(e) => tracing::warn!("automatic update failed: {e}"),
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_stable_newer_versions() {
        assert!(is_stable_upgrade("0.2.0", "0.1.9"));
        assert!(is_stable_upgrade("v0.10.0", "0.9.9"));
        assert!(!is_stable_upgrade("0.1.0", "0.1.0"));
        assert!(!is_stable_upgrade("0.0.9", "0.1.0"));
        assert!(!is_stable_upgrade("0.2.0-rc.1", "0.1.0"));
        assert!(!is_stable_upgrade("0.2.0+build.1", "0.1.0"));
        assert!(!is_stable_upgrade("garbage", "0.1.0"));
    }

    #[test]
    fn asset_is_chosen_by_name() {
        let release: Release = serde_json::from_str(
            r#"{"tag_name":"v1.0.0","assets":[
                {"name":"pino-works-server_linux-x64.sha256","browser_download_url":"https://x/sha"},
                {"name":"pino-works-server_linux-x64","browser_download_url":"https://x/bin"},
                {"name":"other","browser_download_url":"https://x/other"}
            ]}"#,
        )
        .unwrap();
        let (bin, sha) = select_assets(&release).unwrap();
        assert_eq!(bin.browser_download_url, "https://x/bin");
        assert_eq!(sha.browser_download_url, "https://x/sha");
    }

    #[test]
    fn sha256_file_and_digest_match() {
        let digest = sha256_hex(b"hello");
        assert_eq!(
            digest,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let line = format!("{}  {ASSET_NAME}\n", digest.to_uppercase());
        assert_eq!(parse_sha256_line(&line), Some(digest));
        assert_eq!(parse_sha256_line("abc  x"), None);
        assert_eq!(parse_sha256_line(""), None);
    }

    #[test]
    fn sibling_paths_sit_next_to_the_binary() {
        let exe = Path::new("/opt/pino/bin/pino-works-server");
        assert_eq!(
            sibling(exe, "prev"),
            Path::new("/opt/pino/bin/pino-works-server.prev")
        );
    }

    #[tokio::test]
    async fn restart_is_not_lost() {
        let r = Restart::default();
        r.request();
        tokio::time::timeout(Duration::from_secs(1), r.wait())
            .await
            .unwrap();
        assert!(r.requested());
    }
}
