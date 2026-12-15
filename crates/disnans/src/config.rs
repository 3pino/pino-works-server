//! Settings. The host (pino-works-server) decides the data directory, dev mode and the
//! tailscaled socket; the disnans-only settings still come from `DISNANS_*` variables.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    /// DB とアップロードされたファイルを置くディレクトリ（ホストの `<データ>/disnans`）。
    pub data_dir: PathBuf,
    /// 開発モード（ホストの `PINO_DEV=1`）。whois を使わず、ヘッダーかクエリでユーザーを指定する。
    pub dev: bool,
    /// tailscaled の LocalAPI のソケット（ホストの `PINO_TAILSCALE_SOCKET`）。
    pub tailscale_socket: PathBuf,
    /// 保存する画像の長辺の最大（`DISNANS_IMAGE_MAX_EDGE`、既定 800px）。
    pub image_max_edge: u32,
}

impl Config {
    /// `data_dir`, `dev` and `tailscale_socket` are given by the host; the rest is read from
    /// `DISNANS_*` environment variables.
    pub fn from_env(data_dir: PathBuf, dev: bool, tailscale_socket: PathBuf) -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());

        Ok(Self {
            data_dir,
            dev,
            tailscale_socket,
            image_max_edge: match var("DISNANS_IMAGE_MAX_EDGE") {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("DISNANS_IMAGE_MAX_EDGE が不正です（{v}）"))?,
                None => crate::image_proc::DEFAULT_MAX_EDGE,
            },
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("disnans.db")
    }

    /// 保存済みのファイル（本体とサムネイル）。
    pub fn files_dir(&self) -> PathBuf {
        self.data_dir.join("files")
    }

    /// 共有フォルダの PDF のサムネイルの置き場（作り直せるので、消えても困らない）。
    pub fn thumbs_dir(&self) -> PathBuf {
        self.data_dir.join("thumbs")
    }

    /// 配布されたプラグインのファイル（`plugins/<id>/`）。
    pub fn plugins_dir(&self) -> PathBuf {
        self.data_dir.join("plugins")
    }

    /// 自分で設定したアバター（`avatars/<id>.webp`）。
    pub fn avatars_dir(&self) -> PathBuf {
        self.data_dir.join("avatars")
    }

    /// 共有フォルダ（WebDAV の `/dav/`）。全員で共有する 1 つのフォルダ。
    pub fn shared_dir(&self) -> PathBuf {
        self.data_dir.join("shared")
    }

    /// バックアップの置き場所（`backup/`。DB のマイグレーション前のものも同じ場所）。
    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backup")
    }

    /// 共有フォルダのゴミ箱（`trash/<ID>/`）。共有フォルダの外にあるので、一覧・WebDAV・共有の HTTP からは読めない。
    pub fn trash_dir(&self) -> PathBuf {
        self.data_dir.join("trash")
    }

    /// アップロード中の一時ファイル。
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }
}
