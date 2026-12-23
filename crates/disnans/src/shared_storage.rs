//! Read-only check of the future share. Never creates the directory or its marker.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(crate) const MARKER: &str = ".pino-shared-id";
const MAX_ID_LEN: usize = 128;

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
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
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
    pub(crate) fn check_marker(&self, dir: &std::path::Path) -> bool {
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
        let bodies = PinnedDirectory::open(&root.path().join(crate::config::ATTACHMENTS_STORE))
            .map_err(|_| unavailable())?;
        Ok((root, bodies))
    }

    pub(crate) async fn status(storage: Option<&Self>) -> StorageStatus {
        let Some(storage) = storage.cloned() else {
            return StorageStatus::NotConfigured;
        };
        match tokio::task::spawn_blocking(move || storage.check()).await {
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
            path: crate::attachment_stage::checked_dir(path)?,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

pub(crate) async fn require_ready(config: &crate::config::Config) -> crate::error::AppResult<()> {
    if config.external_share() && config.shared_storage_status().await != StorageStatus::Ready {
        return Err(unavailable());
    }
    Ok(())
}

pub(crate) fn unavailable() -> crate::error::AppError {
    crate::error::AppError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "shared_storage_unavailable",
        "共有フォルダに接続できません",
    )
}

pub(crate) fn read_only() -> crate::error::AppError {
    crate::error::AppError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "shared_storage_read_only",
        "共有フォルダは読み取り専用です",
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
