//! Settings from `PINO_*` environment variables. App-only settings (`DISNANS_IMAGE_MAX_EDGE`,
//! `OFFSAVE_DEFAULT_TZ`, ...) are read by each app crate.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use server_kit::origin::OriginCheckMode;

/// The default port of the unified listener.
pub const DEFAULT_PORT: u16 = 8100;

#[derive(Debug, Clone)]
pub struct Config {
    /// `PINO_DATA_DIR` (default `./data`). Each app has its own subdirectory.
    pub data_dir: PathBuf,
    /// `PINO_BIND`: the unified listener (`/disnans/...`, `/offsave/...`, `/api/health`).
    /// In production, the Tailscale IP.
    pub bind: SocketAddr,
    /// `PINO_LOCAL_BIND`: an optional loopback listener for Tailscale Serve (same routes as `bind`).
    pub local_bind: Option<SocketAddr>,
    /// `PINO_DEV=1`: no whois; the user comes from `X-Dev-User` / `?dev_user=`. Never in production.
    pub dev: bool,
    /// `PINO_ORIGIN_CHECK`: `enforce` (default, 403) or `log` (warn only, mirror CORS origin).
    pub origin_check: OriginCheckMode,
    /// `PINO_TAILSCALE_SOCKET`: tailscaled's LocalAPI socket.
    pub tailscale_socket: PathBuf,
    /// `PINO_AUTO_UPDATE=1`: follow the latest release of this repository.
    pub auto_update: bool,
    /// `PINOHUB_SYNC=1`: serve Pinohub Sync (needs Disnans' external share).
    pub sync: bool,
    /// `PINO_LEGACY_DISNANS_BIND`: comma-separated addresses that serve disnans at the root
    /// (`/api/...`, `/dav/...`), for clients that still point at the old disnans-server.
    pub legacy_disnans: Vec<SocketAddr>,
    /// `PINO_LEGACY_OFFSAVE_BIND`: the same for offsave.
    pub legacy_offsave: Vec<SocketAddr>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// Reads the settings through `var` (tests pass a map instead of the environment).
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        let flag =
            |name: &str| var(name).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let bind = match var("PINO_BIND") {
            Some(v) => parse_addr("PINO_BIND", &v)?,
            None => SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
        };
        let local_bind = match var("PINO_LOCAL_BIND") {
            Some(v) => {
                let addr = parse_addr("PINO_LOCAL_BIND", &v)?;
                if !addr.ip().is_loopback() {
                    return Err(format!("PINO_LOCAL_BIND must be a loopback address ({v})"));
                }
                Some(addr)
            }
            None => None,
        };
        let origin_check = match var("PINO_ORIGIN_CHECK") {
            None => OriginCheckMode::Enforce,
            Some(v) => match OriginCheckMode::parse(&v) {
                Ok(mode) => mode,
                Err(bad) => {
                    tracing::warn!(
                        value = %server_kit::origin::clean_for_log(bad),
                        "Invalid PINO_ORIGIN_CHECK value; defaulting to enforce"
                    );
                    OriginCheckMode::Enforce
                }
            },
        };
        Ok(Self {
            data_dir: var("PINO_DATA_DIR")
                .unwrap_or_else(|| "./data".into())
                .into(),
            bind,
            local_bind,
            dev: flag("PINO_DEV"),
            origin_check,
            tailscale_socket: var("PINO_TAILSCALE_SOCKET")
                .map(PathBuf::from)
                .unwrap_or_else(default_tailscale_socket),
            auto_update: flag("PINO_AUTO_UPDATE"),
            sync: flag("PINOHUB_SYNC"),
            legacy_disnans: parse_list(
                "PINO_LEGACY_DISNANS_BIND",
                var("PINO_LEGACY_DISNANS_BIND"),
            )?,
            legacy_offsave: parse_list(
                "PINO_LEGACY_OFFSAVE_BIND",
                var("PINO_LEGACY_OFFSAVE_BIND"),
            )?,
        })
    }

    /// disnans' data (`disnans.db`, `files/`, `shared/`, ...).
    pub fn disnans_dir(&self) -> PathBuf {
        self.data_dir.join("disnans")
    }

    /// offsave's data (`offsave.db`, `backup/`).
    pub fn offsave_dir(&self) -> PathBuf {
        self.data_dir.join("offsave")
    }

    /// pinohub's data (`pinohub.db`, `clips/`).
    pub fn pinohub_dir(&self) -> PathBuf {
        self.data_dir.join("pinohub")
    }
}

/// The data directory for a command run by hand, in a shell without the service's `PINO_DATA_DIR`:
/// the variable, else `data` beside the binary's folder (as `scripts/deploy.sh` puts them), else
/// the default.
pub fn command_data_dir(var: Option<PathBuf>, exe: Option<&Path>) -> PathBuf {
    var.filter(|v| !v.as_os_str().is_empty())
        .or_else(|| {
            exe.and_then(|exe| exe.parent()?.parent())
                .map(|dir| dir.join("data"))
                .filter(|data| data.join("pinohub").is_dir())
        })
        .unwrap_or_else(|| "./data".into())
}

fn parse_addr(name: &str, value: &str) -> Result<SocketAddr, String> {
    value
        .trim()
        .parse()
        .map_err(|e| format!("{name} is not a valid address ({value}): {e}"))
}

fn parse_list(name: &str, value: Option<String>) -> Result<Vec<SocketAddr>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| parse_addr(name, s))
        .collect()
}

/// The standard location, or the snap one if only that exists.
fn default_tailscale_socket() -> PathBuf {
    const CANDIDATES: [&str; 2] = [
        "/var/run/tailscale/tailscaled.sock",
        "/var/snap/tailscale/common/socket/tailscaled.sock",
    ];
    CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .unwrap_or_else(|| CANDIDATES[0].into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(vars: &[(&str, &str)]) -> Result<Config, String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_vars(|name| map.get(name).cloned())
    }

    #[test]
    fn defaults() {
        let c = config(&[]).unwrap();
        assert_eq!(c.bind, "127.0.0.1:8100".parse().unwrap());
        assert_eq!(c.data_dir, PathBuf::from("./data"));
        assert_eq!(c.disnans_dir(), PathBuf::from("./data/disnans"));
        assert_eq!(c.offsave_dir(), PathBuf::from("./data/offsave"));
        assert_eq!(c.pinohub_dir(), PathBuf::from("./data/pinohub"));
        assert!(!c.dev && !c.auto_update && !c.sync);
        assert_eq!(c.origin_check, OriginCheckMode::Enforce);
        assert!(c.local_bind.is_none());
        assert!(c.legacy_disnans.is_empty() && c.legacy_offsave.is_empty());
    }

    #[test]
    fn origin_check_mode_defaults_to_enforce_and_accepts_log() {
        assert_eq!(
            config(&[("PINO_ORIGIN_CHECK", "enforce")])
                .unwrap()
                .origin_check,
            OriginCheckMode::Enforce
        );
        assert_eq!(
            config(&[("PINO_ORIGIN_CHECK", "log")])
                .unwrap()
                .origin_check,
            OriginCheckMode::Log
        );
        assert_eq!(
            config(&[("PINO_ORIGIN_CHECK", "LOG")])
                .unwrap()
                .origin_check,
            OriginCheckMode::Log
        );
        assert_eq!(
            config(&[("PINO_ORIGIN_CHECK", "invalid")])
                .unwrap()
                .origin_check,
            OriginCheckMode::Enforce
        );
        assert_eq!(
            config(&[("PINO_ORIGIN_CHECK", "  ")])
                .unwrap()
                .origin_check,
            OriginCheckMode::Enforce
        );
    }

    #[test]
    fn legacy_binds_are_comma_separated() {
        let c = config(&[
            ("PINO_LEGACY_DISNANS_BIND", "100.1.2.3:8080, 127.0.0.1:8080"),
            ("PINO_LEGACY_OFFSAVE_BIND", "100.1.2.3:8090"),
        ])
        .unwrap();
        assert_eq!(c.legacy_disnans.len(), 2);
        assert_eq!(c.legacy_offsave, vec!["100.1.2.3:8090".parse().unwrap()]);
        assert!(config(&[("PINO_LEGACY_OFFSAVE_BIND", "nope")]).is_err());
    }

    #[test]
    fn local_bind_must_be_loopback() {
        assert!(
            config(&[("PINO_LOCAL_BIND", "127.0.0.1:8100")])
                .unwrap()
                .local_bind
                .is_some()
        );
        assert!(config(&[("PINO_LOCAL_BIND", "0.0.0.0:8100")]).is_err());
    }

    #[test]
    fn a_command_finds_the_data_beside_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("bin/pino-works-server");
        assert_eq!(command_data_dir(None, Some(&exe)), PathBuf::from("./data"));
        std::fs::create_dir_all(dir.path().join("data/pinohub")).unwrap();
        assert_eq!(command_data_dir(None, Some(&exe)), dir.path().join("data"));
        assert_eq!(
            command_data_dir(Some("/srv/pino".into()), Some(&exe)),
            PathBuf::from("/srv/pino")
        );
    }

    #[test]
    fn flags() {
        let c = config(&[
            ("PINO_DEV", "1"),
            ("PINO_AUTO_UPDATE", "true"),
            ("PINOHUB_SYNC", "1"),
        ])
        .unwrap();
        assert!(c.dev && c.auto_update && c.sync);
        assert!(!config(&[("PINO_DEV", "0")]).unwrap().dev);
    }
}
