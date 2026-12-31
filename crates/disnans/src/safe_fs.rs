//! File operations which never follow a link or replace a published file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::noreplace::rename_no_replace;

pub(crate) fn checked_dir(path: &Path) -> io::Result<PathBuf> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other(format!(
            "Not a directory: {}",
            path.display()
        )));
    }
    path.canonicalize()
}

pub(crate) fn regular(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "Not a regular file: {}",
            path.display()
        )));
    }
    Ok(meta)
}

/// Writes a temporary file in `work` and moves it to `dest`. An existing `dest` stays as it is.
pub(crate) fn publish(
    work: &Path,
    dest: &Path,
    write: impl FnOnce(&mut File, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Keep unfinished writes out of the attachments directory. Never replace a published file.
    let tmp = work.join(format!(".disnans-stage-{}", crate::db::new_id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = (|| {
        write(&mut file, &tmp)?;
        file.sync_all()?;
        drop(file);
        match rename_no_replace(&tmp, dest) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    })();
    let _ = fs::remove_file(&tmp);
    result
}

#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn same_file(src: &Path, dest: &Path, mut size: u64) -> io::Result<bool> {
    if regular(dest)?.len() != size {
        return Ok(false);
    }
    let mut a = BufReader::new(File::open(src)?);
    let mut b = BufReader::new(File::open(dest)?);
    let mut left = [0; 8192];
    let mut right = [0; 8192];
    while size > 0 {
        let n = size.min(left.len() as u64) as usize;
        a.read_exact(&mut left[..n])?;
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
        size -= n as u64;
    }
    Ok(a.read(&mut left[..1])? == 0 && b.read(&mut right[..1])? == 0)
}
