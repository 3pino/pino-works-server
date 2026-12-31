//! Settings. The host (pino-works-server) decides the data directory and dev mode (and who sent a
//! request: its `Identify`); the disnans-only settings still come from `DISNANS_*` variables.

use std::path::PathBuf;

use crate::shared_storage::{SharedStorage, StorageStatus};

/// Pinohub Share の、利用者が自由に使うフォルダ。
pub const PUBLIC_DIR: &str = "public";
/// Pinohub Share の、Disnans の添付の本体を置くフォルダ。
pub const ATTACHMENTS_STORE: &str = "disnans-attachments";
/// The only place inside the share where the host's data (`PINO_DATA_DIR`) may be. SMB hides it.
pub const APP_DATA_DIR: &str = ".pino-data";
/// Without a configured share, the files are kept in this folder of the data directory.
pub(crate) const LOCAL_SHARE: &str = "share";

fn smb_group(value: Option<String>, share: bool) -> Result<Option<String>, String> {
    let Some(group) = value else { return Ok(None) };
    if !share {
        return Err("DISNANS_SMB_GROUP needs DISNANS_SHARED_DIR".into());
    }
    // It becomes part of a `setfacl` argument.
    if !group
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err("Invalid DISNANS_SMB_GROUP".into());
    }
    Ok(Some(group))
}

#[derive(Debug, Clone)]
pub struct Config {
    /// DB とアップロードされたファイルを置くディレクトリ（ホストの `<データ>/disnans`）。
    pub data_dir: PathBuf,
    /// 開発モード（ホストの `PINO_DEV=1`）。whois を使わず、ヘッダーかクエリでユーザーを指定する。
    pub dev: bool,
    /// 保存する画像の長辺の最大（`DISNANS_IMAGE_MAX_EDGE`、既定 800px）。
    pub image_max_edge: u32,
    /// `DISNANS_SHARED_DIR` and `DISNANS_SHARED_ID`: Pinohub Share.
    pub shared_storage: Option<SharedStorage>,
    /// `DISNANS_SMB_GROUP`: the Unix group through which Samba writes to the share.
    pub smb_group: Option<String>,
}

impl Config {
    /// `data_dir` and `dev` are given by the host; the rest is read from `DISNANS_*` environment
    /// variables.
    pub fn from_env(data_dir: PathBuf, dev: bool) -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());

        let shared_storage =
            SharedStorage::from_vars(var("DISNANS_SHARED_DIR"), var("DISNANS_SHARED_ID"))?;

        Ok(Self {
            data_dir,
            dev,
            smb_group: smb_group(var("DISNANS_SMB_GROUP"), shared_storage.is_some())?,
            shared_storage,
            image_max_edge: match var("DISNANS_IMAGE_MAX_EDGE") {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("invalid DISNANS_IMAGE_MAX_EDGE ({v})"))?,
                None => crate::image_proc::DEFAULT_MAX_EDGE,
            },
        })
    }

    /// The share which holds the files: Pinohub Share, or the local one in the data directory.
    pub(crate) fn storage(&self) -> SharedStorage {
        self.shared_storage
            .clone()
            .unwrap_or_else(|| SharedStorage::local(self.data_dir.join(LOCAL_SHARE)))
    }

    /// The state of Pinohub Share, for the health check.
    pub async fn shared_storage_status(&self) -> StorageStatus {
        SharedStorage::status(self.shared_storage.as_ref()).await
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("disnans.db")
    }

    /// 保存済みのファイル（本体とサムネイル）。
    pub fn files_dir(&self) -> PathBuf {
        self.data_dir.join("files")
    }

    /// 共有の実体から作り直せるサムネイルの置き場。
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

    /// ディスク上の共有の直下。直下には何も作らせない。
    pub fn share_root(&self) -> PathBuf {
        self.storage().dir().to_owned()
    }

    /// Disnans の「ファイル」のルート（WebDAV の `/dav/`、REST の `/api/shared`）。
    pub fn shared_dir(&self) -> PathBuf {
        self.share_root().join(PUBLIC_DIR)
    }

    /// Pinohub Share の添付の本体。画面と API では `attachments/`。
    pub fn attachments_dir(&self) -> PathBuf {
        self.share_root().join(ATTACHMENTS_STORE)
    }

    /// バックアップの置き場所（`backup/`。DB のマイグレーション前のものも同じ場所）。
    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backup")
    }

    /// ゴミ箱の実体。HTTP 上の名前とアクセスは DB で管理する。
    pub fn trash_dir(&self) -> PathBuf {
        self.share_root().join(crate::trash::NAMESPACE)
    }

    /// アップロード中の一時ファイル。
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }
}
