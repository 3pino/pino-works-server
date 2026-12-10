//! Settings. The host (pino-works-server) decides the data directory, dev mode and the
//! tailscaled socket; the offsave-only settings still come from `OFFSAVE_*` variables.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    /// DB を置くディレクトリ（ホストの `<データ>/offsave`）。
    pub data_dir: PathBuf,
    /// 開発モード（ホストの `PINO_DEV=1`）。whois を使わず、ヘッダーかクエリでユーザーを指定する。
    pub dev: bool,
    /// tailscaled の LocalAPI のソケット（ホストの `PINO_TAILSCALE_SOCKET`）。
    pub tailscale_socket: PathBuf,
    /// 新しいユーザーのタイムゾーンの既定（`OFFSAVE_DEFAULT_TZ`）。
    pub default_timezone: String,
    /// ハートビートがこの時間（ミリ秒）途絶えたら「疑い」にする（`OFFSAVE_SUSPECT_AFTER_SECS`、既定 600 秒）。
    pub suspect_after_ms: i64,
    /// 監視が外れてから友達に知らせるまでの猶予（ミリ秒、`OFFSAVE_PROTECTION_GRACE_SECS`、既定 15 秒）。
    /// アプリの更新や再起動で、一瞬外れてすぐ戻るときに、知らせないため。
    pub protection_grace_ms: u64,
    /// 一時解除の長さ（分）。
    pub unlock_minutes: u32,
}

impl Config {
    /// `data_dir`, `dev` and `tailscale_socket` are given by the host; the rest is read from
    /// `OFFSAVE_*` environment variables.
    pub fn from_env(data_dir: PathBuf, dev: bool, tailscale_socket: PathBuf) -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());

        let suspect_secs = match var("OFFSAVE_SUSPECT_AFTER_SECS") {
            Some(v) => v
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or_else(|| format!("OFFSAVE_SUSPECT_AFTER_SECS が不正です（{v}）"))?,
            None => 600,
        };

        let grace_secs = match var("OFFSAVE_PROTECTION_GRACE_SECS") {
            Some(v) => v
                .parse::<u64>()
                .map_err(|_| format!("OFFSAVE_PROTECTION_GRACE_SECS が不正です（{v}）"))?,
            None => 15,
        };

        Ok(Self {
            data_dir,
            dev,
            tailscale_socket,
            default_timezone: var("OFFSAVE_DEFAULT_TZ").unwrap_or_else(|| "Asia/Tokyo".into()),
            suspect_after_ms: suspect_secs * 1000,
            protection_grace_ms: grace_secs * 1000,
            unlock_minutes: offsave_core::protocol::UNLOCK_MINUTES,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("offsave.db")
    }
}
