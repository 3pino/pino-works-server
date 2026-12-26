//! The stored contents (`.disnans-sync/objects/`), named by their hash. They are copies of their
//! own, never links: SMB writes files in place.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use pinohub_sync_protocol::hash;

use crate::share::{self, Stat};

/// Makes the server's folders on the share (not the share itself).
pub(crate) fn prepare(sync_dir: &Path) -> io::Result<()> {
    for dir in [
        sync_dir.to_path_buf(),
        sync_dir.join("objects"),
        uploads(sync_dir),
        temporary(sync_dir),
        asides(sync_dir),
        databases(sync_dir),
    ] {
        match fs::create_dir(&dir) {
            Ok(()) => {
                if let Some(parent) = dir.parent() {
                    share::sync_dir(parent)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && share::is_real_dir(&dir) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Contents being received from devices.
pub(crate) fn uploads(sync_dir: &Path) -> PathBuf {
    sync_dir.join("uploads")
}

/// Contents being copied from the share.
pub(crate) fn temporary(sync_dir: &Path) -> PathBuf {
    sync_dir.join("tmp")
}

/// Files taken off the share by a change.
pub(crate) fn asides(sync_dir: &Path) -> PathBuf {
    sync_dir.join("aside")
}

/// The daily copy of the database.
pub(crate) fn databases(sync_dir: &Path) -> PathBuf {
    sync_dir.join("db")
}

/// Where a content is. `hash` must be a hash ([`hash::is_hash`]).
pub(crate) fn path(sync_dir: &Path, hash: &str) -> PathBuf {
    sync_dir.join("objects").join(&hash[..2]).join(hash)
}

/// The size of a stored content; None: it is not stored.
pub(crate) fn size(sync_dir: &Path, wanted: &str) -> Option<u64> {
    if !hash::is_hash(wanted) {
        return None;
    }
    let meta = fs::symlink_metadata(path(sync_dir, wanted)).ok()?;
    meta.is_file().then_some(meta.len())
}

/// Takes a complete file, already on the disk, as the content `hash`.
pub(crate) fn adopt(sync_dir: &Path, file: &Path, hash: &str) -> io::Result<()> {
    let target = path(sync_dir, hash);
    if target.is_file() {
        return fs::remove_file(file);
    }
    let parent = target.parent().map(Path::to_path_buf).unwrap_or_default();
    match fs::create_dir(&parent) {
        Ok(()) => share::sync_dir(&sync_dir.join("objects"))?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    fs::rename(file, &target)?;
    share::sync_dir(&parent)
}

/// Stores a file of the share. None: it changed while it was read (it is being written).
pub(crate) fn store(sync_dir: &Path, file: &Path) -> io::Result<Option<(String, Stat)>> {
    let mut from = share::open_file(file)?;
    let before = Stat::of(&from.metadata()?);
    let copy = temporary(sync_dir).join(ulid::Ulid::new().to_string());
    let result = store_into(sync_dir, &mut from, &copy, file, &before);
    if !matches!(result, Ok(Some(_))) {
        let _ = fs::remove_file(&copy);
    }
    result
}

fn store_into(
    sync_dir: &Path,
    from: &mut File,
    copy: &Path,
    file: &Path,
    before: &Stat,
) -> io::Result<Option<(String, Stat)>> {
    let mut to = OpenOptions::new().write(true).create_new(true).open(copy)?;
    let found = share::copy_hashed(from, &mut to)?;
    to.sync_all()?;
    // the same file, and not written meanwhile
    let after = Stat::of(&from.metadata()?);
    let at_path = fs::symlink_metadata(file).ok().map(|m| Stat::of(&m));
    if after.signature != before.signature || at_path.is_none_or(|s| s.signature != after.signature)
    {
        return Ok(None);
    }
    adopt(sync_dir, copy, &found)?;
    Ok(Some((found, after)))
}
