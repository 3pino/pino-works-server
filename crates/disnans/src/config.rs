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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedMode {
    Legacy,
    ReadRehearsal,
    WriteRehearsal,
    /// The library was moved to the share by `cutover-disnans-share`.
    External,
}

fn smb_group(value: Option<String>, mode: SharedMode) -> Result<Option<String>, String> {
    let Some(group) = value else { return Ok(None) };
    if mode == SharedMode::Legacy {
        return Err("DISNANS_SMB_GROUP needs DISNANS_SHARED_MODE".into());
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
    /// `DISNANS_SHARED_DIR` and `DISNANS_SHARED_ID`.
    pub shared_storage: Option<SharedStorage>,
    /// The original layout, the share after the cutover, or a disposable rehearsal of it.
    pub shared_mode: SharedMode,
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
        let shared_mode = match var("DISNANS_SHARED_MODE").as_deref() {
            None => SharedMode::Legacy,
            Some("rehearsal") if dev && shared_storage.is_some() => SharedMode::ReadRehearsal,
            Some("write-rehearsal") if dev && shared_storage.is_some() => {
                SharedMode::WriteRehearsal
            }
            Some("external") if shared_storage.is_some() => SharedMode::External,
            Some("rehearsal" | "write-rehearsal" | "external") => {
                return Err("DISNANS_SHARED_MODE needs a configured storage marker; rehearsals also need PINO_DEV=1".into());
            }
            Some(_) => return Err("Invalid DISNANS_SHARED_MODE".into()),
        };

        Ok(Self {
            data_dir,
            dev,
            shared_storage,
            shared_mode,
            smb_group: smb_group(var("DISNANS_SMB_GROUP"), shared_mode)?,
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

    pub fn external_share(&self) -> bool {
        self.shared_mode != SharedMode::Legacy
    }

    /// The share, for another writer of its `public/` (Pinohub Sync). None: there is no share
    /// which can be written.
    pub fn writable_share(&self) -> Option<&SharedStorage> {
        self.shared_storage
            .as_ref()
            .filter(|_| self.external_share() && !self.shared_read_only())
    }

    pub(crate) fn shared_read_only(&self) -> bool {
        self.shared_mode == SharedMode::ReadRehearsal
    }

    /// Disposable copies only: dev mode, loopback listeners and no automatic update.
    pub fn rehearsal(&self) -> bool {
        matches!(
            self.shared_mode,
            SharedMode::ReadRehearsal | SharedMode::WriteRehearsal
        )
    }

    pub async fn shared_storage_status(&self) -> StorageStatus {
        let status = SharedStorage::status(self.shared_storage.as_ref()).await;
        if status == StorageStatus::Ready && self.external_share() {
            let root = self.share_root();
            for folder in [PUBLIC_DIR, ATTACHMENTS_STORE, crate::trash::NAMESPACE] {
                if !tokio::fs::symlink_metadata(root.join(folder))
                    .await
                    .is_ok_and(|m| m.is_dir())
                {
                    return StorageStatus::Unavailable;
                }
            }
        }
        status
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

    /// ディスク上の共有の直下。外部モードでは Pinohub Share で、直下には何も作らせない。
    pub fn share_root(&self) -> PathBuf {
        if self.external_share()
            && let Some(storage) = &self.shared_storage
        {
            return storage.dir().to_owned();
        }
        self.data_dir.join("shared")
    }

    /// Disnans の「ファイル」のルート（WebDAV の `/dav/`、REST の `/api/shared`）。
    /// Pinohub Share では `public/`。
    pub fn shared_dir(&self) -> PathBuf {
        if self.external_share() {
            self.share_root().join(PUBLIC_DIR)
        } else {
            self.share_root()
        }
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
        if self.external_share() {
            self.share_root().join(crate::trash::NAMESPACE)
        } else {
            self.data_dir.join("trash")
        }
    }

    /// アップロード中の一時ファイル。
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }
}
