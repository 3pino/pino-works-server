//! The shared folder which holds the files. A configured share is identified by its marker and is
//! never created here: an unmounted disk must stay unavailable.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use crate::config::{APP_DATA_DIR, ATTACHMENTS_STORE, Config, LOCAL_SHARE, PUBLIC_DIR};
use crate::trash::NAMESPACE;

pub(crate) const MARKER: &str = ".pino-shared-id";
const MAX_ID_LEN: usize = 128;
/// The marker of the local share in the data directory.
const LOCAL_ID: &str = "local";
/// What a share holds. SMB shows the first two.
const FOLDERS: [&str; 3] = [PUBLIC_DIR, ATTACHMENTS_STORE, NAMESPACE];

#[derive(Debug, Clone)]
pub struct SharedStorage {
    dir: PathBuf,
    id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageStatus {
    NotConfigured,
    Ready,
    Unavailable,
}

impl SharedStorage {
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// The share inside the data directory, for a server without a configured one.
    pub(crate) fn local(dir: PathBuf) -> Self {
        Self {
            dir,
            id: LOCAL_ID.into(),
        }
    }

    /// Creates the local share.
    pub(crate) fn create_local(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let marker = self.dir.join(MARKER);
        if std::fs::symlink_metadata(&marker).is_err() {
            std::fs::write(marker, &self.id)?;
        }
        self.create_folders()
    }

    /// Creates the missing folders of a share. Only the server reads the trash.
    fn create_folders(&self) -> io::Result<()> {
        for folder in FOLDERS {
            let path = self.dir.join(folder);
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    if folder == NAMESPACE {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub(crate) fn from_vars(
        dir: Option<String>,
        id: Option<String>,
    ) -> Result<Option<Self>, String> {
        let (dir, id) = match (dir, id) {
            (None, None) => return Ok(None),
            (Some(dir), Some(id)) => (PathBuf::from(dir), id),
            _ => return Err("Set DISNANS_SHARED_DIR and DISNANS_SHARED_ID together".into()),
        };
        if !dir.is_absolute()
            || dir.file_name().is_none()
            || dir
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err("DISNANS_SHARED_DIR must be absolute and contain no '..'".into());
        }
        if id.is_empty()
            || id.len() > MAX_ID_LEN
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("Invalid DISNANS_SHARED_ID".into());
        }
        Ok(Some(Self { dir, id }))
    }

    pub(crate) fn check(&self) -> bool {
        std::fs::symlink_metadata(&self.dir).is_ok_and(|root| root.is_dir())
            && self.check_marker(&self.dir)
    }

    /// The caller has already checked or pinned this directory.
    pub fn check_marker(&self, dir: &std::path::Path) -> bool {
        let marker = dir.join(MARKER);
        let Ok(meta) = std::fs::symlink_metadata(&marker) else {
            return false;
        };
        if !meta.is_file() || meta.len() > (MAX_ID_LEN + 1) as u64 {
            return false;
        }
        let Ok(file) = std::fs::File::open(marker) else {
            return false;
        };
        let mut bytes = Vec::new();
        if file
            .take((MAX_ID_LEN + 2) as u64)
            .read_to_end(&mut bytes)
            .is_err()
        {
            return false;
        }
        bytes.strip_suffix(b"\n").unwrap_or(&bytes) == self.id.as_bytes()
    }

    pub(crate) fn pin_attachments(
        &self,
    ) -> crate::error::AppResult<(PinnedDirectory, PinnedDirectory)> {
        let root = PinnedDirectory::open(self.dir()).map_err(|_| unavailable())?;
        if !self.check_marker(root.path()) {
            return Err(unavailable());
        }
        let bodies = PinnedDirectory::open(&root.path().join(ATTACHMENTS_STORE))
            .map_err(|_| unavailable())?;
        Ok((root, bodies))
    }

    pub(crate) async fn status(storage: Option<&Self>) -> StorageStatus {
        let Some(storage) = storage.cloned() else {
            return StorageStatus::NotConfigured;
        };
        let ready = move || {
            storage.check()
                && FOLDERS.iter().all(|folder| {
                    std::fs::symlink_metadata(storage.dir.join(folder)).is_ok_and(|m| m.is_dir())
                })
        };
        match tokio::task::spawn_blocking(ready).await {
            Ok(true) => StorageStatus::Ready,
            _ => StorageStatus::Unavailable,
        }
    }
}

/// A lazy unmount must not redirect an in-flight write to the directory under the mount.
/// Keep this handle alive for the duration of the filesystem operation and recheck the marker
/// at the configured path before committing metadata.
pub(crate) struct PinnedDirectory {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _dir: std::os::fd::OwnedFd,
}

impl PinnedDirectory {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Mode, OFlags, open};
            use std::os::fd::AsRawFd;
            let dir = open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(Self {
                path: PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())),
                _dir: dir,
            })
        }
        #[cfg(not(target_os = "linux"))]
        Ok(Self {
            path: crate::safe_fs::checked_dir(path)?,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

pub(crate) async fn require_ready(config: &Config) -> crate::error::AppResult<()> {
    if SharedStorage::status(Some(&config.storage())).await != StorageStatus::Ready {
        return Err(unavailable());
    }
    Ok(())
}

/// Refuses a database which belongs to another shared folder, or which still has the layout of
/// v0.3.22 and earlier. Remembers the configured share, and creates its folders the first time.
pub(crate) async fn bind(
    pool: &SqlitePool,
    config: &Config,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let bound: Option<String> =
        sqlx::query_scalar("SELECT shared_id FROM shared_layout WHERE slot = 1")
            .fetch_optional(pool)
            .await?;
    let configured = config.shared_storage.as_ref();
    if let Some(bound) = bound {
        return match configured {
            Some(storage) if storage.id == bound => Ok(()),
            Some(_) => Err("This database belongs to a different shared folder".into()),
            None => Err("This database belongs to a shared folder: set DISNANS_SHARED_DIR and DISNANS_SHARED_ID".into()),
        };
    }
    if has_old_layout(pool, &config.data_dir).await? {
        return Err("The data has the layout of v0.3.22 and earlier. Move it with cutover-disnans-share of v0.3.22 (see its CONTRIBUTING.md), then start this version".into());
    }
    let Some(storage) = configured else {
        return Ok(());
    };
    // Files which were kept in the data directory would be missing on the share.
    let local = config.data_dir.join(LOCAL_SHARE);
    for folder in FOLDERS {
        if has_entries(&local.join(folder))? {
            return Err(format!(
                "Move the contents of public/, disnans-attachments/ and .trash/ in {} to the shared folder first",
                local.display()
            )
            .into());
        }
    }
    // An absent disk is bound at a later start.
    if !storage.check() {
        return Ok(());
    }
    let data = std::fs::canonicalize(&config.data_dir)?;
    let root = std::fs::canonicalize(&storage.dir)?;
    if root.starts_with(&data) || (data.starts_with(&root) && !data.starts_with(root.join(APP_DATA_DIR))) {
        return Err("The data folder and the shared folder must be apart (or the data in .pino-data)".into());
    }
    storage.create_folders()?;
    sqlx::query("INSERT INTO shared_layout (slot, shared_id) VALUES (1, ?)")
        .bind(&storage.id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Files of v0.3.22 and earlier which were never moved to a share: `shared/`, `trash/`, or
/// posted attachments in `files/`. Only that layout made `shared/`.
async fn has_old_layout(
    pool: &SqlitePool,
    data: &Path,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let shared = data.join("shared");
    if !shared.is_dir() {
        return Ok(false);
    }
    if has_entries(&shared)? || has_entries(&data.join("trash"))? {
        return Ok(true);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM files f
           WHERE f.deleted_at IS NULL AND f.path IS NULL
             AND (f.message_id IS NOT NULL OR f.library = 1)
             AND NOT EXISTS(SELECT 1 FROM attachment_publication j WHERE j.file_id = f.id))",
    )
    .fetch_one(pool)
    .await?)
}

fn has_entries(dir: &Path) -> io::Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn unavailable() -> crate::error::AppError {
    crate::error::AppError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "shared_storage_unavailable",
        "共有フォルダに接続できません",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_requires_an_absolute_directory_and_an_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = || Some(tmp.path().join("shared").to_str().unwrap().to_owned());
        let id = || Some("disk-123".into());
        assert!(SharedStorage::from_vars(None, None).unwrap().is_none());
        assert!(SharedStorage::from_vars(dir(), None).is_err());
        assert!(SharedStorage::from_vars(None, id()).is_err());
        assert!(SharedStorage::from_vars(Some("./shared".into()), id()).is_err());
        assert!(SharedStorage::from_vars(dir(), Some("disk\n123".into())).is_err());
        assert!(SharedStorage::from_vars(dir(), id()).unwrap().is_some());
    }

    #[tokio::test]
    async fn checks_the_candidate_again_without_creating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("external");
        let storage = SharedStorage::from_vars(
            Some(dir.to_str().unwrap().to_owned()),
            Some("disk-123".into()),
        )
        .unwrap();
        let status = || SharedStorage::status(storage.as_ref());
        assert_eq!(
            SharedStorage::status(None).await,
            StorageStatus::NotConfigured
        );
        assert_eq!(status().await, StorageStatus::Unavailable);
        assert!(!dir.exists());
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join(MARKER);
        assert_eq!(status().await, StorageStatus::Unavailable);
        assert!(!marker.exists());
        std::fs::write(&marker, "disk-456\n").unwrap();
        assert_eq!(status().await, StorageStatus::Unavailable);
        std::fs::write(&marker, "disk-123\n").unwrap();
        assert_eq!(status().await, StorageStatus::Unavailable);
        storage.as_ref().unwrap().create_folders().unwrap();
        assert_eq!(status().await, StorageStatus::Ready);
        std::fs::remove_file(marker).unwrap();
        assert_eq!(status().await, StorageStatus::Unavailable);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlink_marker_or_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let target = tmp.path().join("marker");
        std::fs::write(&target, "disk-123").unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let storage = |dir| SharedStorage {
            dir,
            id: "disk-123".into(),
        };
        let marker = real.join(MARKER);
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert!(!storage(real.clone()).check());
        std::fs::remove_file(&marker).unwrap();
        std::fs::write(&marker, "disk-123").unwrap();
        assert!(!storage(alias).check());
    }
}
