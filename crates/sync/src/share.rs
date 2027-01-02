//! The share: held open while it is read or written, and the file operations which lose nothing: a
//! file is replaced or removed only when what it holds is known, and what is taken away stays aside
//! for a while ([`crate::aside`]).

use std::collections::HashSet;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pinohub_sync_protocol::Content;
use pinohub_sync_protocol::exclude::Excludes;
use pinohub_sync_protocol::hash;
use pinohub_sync_protocol::path as names;
use pinohub_sync_protocol::rules;

/// The part of the share which the users and the apps see.
pub const PUBLIC: &str = "public";
/// The server's own files on the share: hidden over SMB, not in the apps' lists.
const SYNC_DIR: &str = ".disnans-sync";
/// Files being put into a sync folder. The prefix is reserved for the server.
const TEMP_PREFIX: &str = ".disnans-tmp-sync-";
/// Added while a temporary file is being written: what has it may be cut off, and is never taken
/// for a file.
const PART_SUFFIX: &str = ".part";

/// The shared storage.
#[derive(Clone)]
pub struct Share {
    /// The share's directory: the storage marker, `public/` and `.disnans-sync/` are in it.
    pub root: PathBuf,
    /// Whether the directory (held open) is the storage: its marker is there and matches.
    pub check: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    /// Held while files of the share change: the lock of the share's other writers.
    pub lock: Arc<tokio::sync::Mutex<()>>,
    /// Names right under `public/` which the other apps use themselves.
    pub reserved: Vec<String>,
}

/// The share, held open for one piece of work: a lazy unmount does not redirect what is written
/// through it to the directory under the mount point.
pub(crate) struct Held {
    root: PathBuf,
    #[cfg(target_os = "linux")]
    _dir: std::os::fd::OwnedFd,
}

impl Share {
    /// None: the storage is not there.
    pub(crate) fn hold(&self) -> Option<Held> {
        let held = Held::open(&self.root).ok()?;
        let there = (self.check)(&held.root) && is_real_dir(&held.public());
        there.then_some(held)
    }
}

impl Held {
    fn open(path: &Path) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Mode, OFlags, open};
            use std::os::fd::AsRawFd;
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let dir = open(path, flags, Mode::empty())?;
            Ok(Self {
                root: PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())),
                _dir: dir,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            if !is_real_dir(path) {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok(Self {
                root: path.to_path_buf(),
            })
        }
    }

    pub(crate) fn public(&self) -> PathBuf {
        self.root.join(PUBLIC)
    }

    pub(crate) fn sync_dir(&self) -> PathBuf {
        self.root.join(SYNC_DIR)
    }

    /// A sync folder, when it is there: every part of its path a real directory. It is never made
    /// again here.
    pub(crate) fn folder(&self, path: &str) -> Option<PathBuf> {
        let mut dir = self.public();
        for part in path.split('/') {
            dir.push(part);
            if !is_real_dir(&dir) {
                return None;
            }
        }
        Some(dir)
    }

    pub(crate) fn free_space(&self) -> io::Result<u64> {
        #[cfg(target_os = "linux")]
        {
            let stat = rustix::fs::statvfs(&self.root)?;
            Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
        }
        #[cfg(not(target_os = "linux"))]
        Ok(u64::MAX)
    }
}

pub(crate) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// A relative path of the protocol under `base`.
pub(crate) fn join(base: &Path, rel: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    path.extend(rel.split('/'));
    path
}

/// What a file looks like without reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stat {
    pub size: u64,
    pub modified_ms: i64,
    /// When anything of it last changed (the inode's time, which programs cannot set).
    pub changed_ms: i64,
    pub executable: bool,
    /// Differs when the file does.
    pub signature: String,
}

pub(crate) fn time_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

impl Stat {
    pub(crate) fn of(meta: &Metadata) -> Self {
        let modified_ms = meta.modified().map(time_ms).unwrap_or_default();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // the owner's bit only: with an ACL the group's bits are its mask, not permissions
            let executable = meta.mode() & 0o100 != 0;
            let changed_ms = meta
                .ctime()
                .saturating_mul(1000)
                .saturating_add(meta.ctime_nsec() / 1_000_000);
            Self {
                size: meta.len(),
                modified_ms,
                changed_ms,
                executable,
                signature: format!(
                    "{}:{}.{}:{}.{}:{}:{}",
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                    meta.ino(),
                    u8::from(executable),
                ),
            }
        }
        #[cfg(not(unix))]
        Self {
            size: meta.len(),
            modified_ms,
            changed_ms: modified_ms,
            executable: false,
            signature: format!("{}:{modified_ms}", meta.len()),
        }
    }
}

impl Stat {
    /// The execute permission of a file which the index has as `was`, read before as `read` (the
    /// signature of then).
    pub(crate) fn executable_after(&self, was: bool, read: Option<&str>) -> bool {
        let read = read.and_then(inode_and_execute);
        match read.zip(inode_and_execute(&self.signature)) {
            // Another file at the path, as of an app which saves by writing a new one: that one
            // lacks the permission though nobody took it away.
            Some(((old, _), (new, _))) if old != new => was || self.executable,
            // The same file, not chmod-ed since: also where the permission could not be set on it.
            Some(((_, read), _)) if read == self.executable => was,
            _ => self.executable,
        }
    }

    /// Whether this is another file than the one of the signature `read`.
    pub(crate) fn is_another_file(&self, read: Option<&str>) -> bool {
        read.and_then(inode_and_execute)
            .zip(inode_and_execute(&self.signature))
            .is_some_and(|((old, _), (new, _))| old != new)
    }
}

/// Of a [`Stat::signature`], what a change of permissions leaves: all but the time of the status
/// and the execute permission.
fn of_content(signature: &str) -> impl Iterator<Item = &str> {
    let parts = signature.split(':').enumerate();
    parts
        .filter(|(at, _)| !matches!(at, 2 | 4))
        .map(|(_, part)| part)
}

/// Of a [`Stat::signature`]; None where it tells neither.
fn inode_and_execute(signature: &str) -> Option<(&str, bool)> {
    let mut parts = signature.split(':').skip(3);
    Some((parts.next()?, parts.next()? == "1"))
}

/// Sets the execute permission of the file at `rel` in place, where it is still as it was read
/// (`read`, its [`Stat::signature`]). None: it is not. Where the permission cannot be set (another
/// user's file), it stays.
pub(crate) fn set_execute_as_read(
    root: &Path,
    rel: &str,
    read: &str,
    executable: bool,
) -> io::Result<Option<Stat>> {
    if !matches!(look(root, rel)?, Disk::File) {
        return Ok(None);
    }
    let path = join(root, rel);
    let before = Stat::of(&fs::symlink_metadata(&path)?);
    if before.signature != read {
        return Ok(None);
    }
    if before.executable != executable {
        let _ = set_execute(&path, executable);
    }
    let after = Stat::of(&fs::symlink_metadata(&path)?);
    // written meanwhile: what the index would record of it was not read
    let untouched = of_content(&after.signature).eq(of_content(&before.signature));
    Ok(untouched.then_some(after))
}

/// Lets those who can read a file of the share execute it, or takes that from all. Not of a link
/// which took its place. Fails for a file of another user, as one written over SMB.
pub(crate) fn set_execute(path: &Path, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let seen = fs::symlink_metadata(path)?;
        let file = File::open(path)?;
        let opened = file.metadata()?;
        if seen.is_file() && (seen.dev(), seen.ino()) == (opened.dev(), opened.ino()) {
            let mode = rules::with_execute(opened.mode(), executable);
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, executable, rules::with_execute);
    Ok(())
}

/// What is at a path of a sync folder.
#[derive(Debug)]
pub(crate) enum Disk {
    Missing,
    File,
    Dir,
    /// A link or a special file, at the path or on the way to it.
    Other,
    /// A file is where a folder on the way should be.
    Blocked,
}

/// Looks without following links.
pub(crate) fn look(root: &Path, rel: &str) -> io::Result<Disk> {
    let mut path = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Disk::Missing),
            Err(e) => return Err(e),
        };
        let kind = meta.file_type();
        if parts.peek().is_some() {
            if kind.is_dir() {
                continue;
            }
            return Ok(if kind.is_file() {
                Disk::Blocked
            } else {
                Disk::Other
            });
        }
        return Ok(if kind.is_dir() {
            Disk::Dir
        } else if kind.is_file() {
            Disk::File
        } else {
            Disk::Other
        });
    }
    Ok(Disk::Missing)
}

/// Opens an ordinary file for reading: never a link's target, and never waits (a pipe).
pub(crate) fn open_file(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        File::from(open(path, flags, Mode::empty())?)
    };
    #[cfg(not(target_os = "linux"))]
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not an ordinary file"));
    }
    Ok(file)
}

pub(crate) fn hash_file(path: &Path) -> io::Result<String> {
    Ok(hash::hash_reader(open_file(path)?)?.0)
}

/// Copies and returns the hash of what was copied.
pub(crate) fn copy_hashed(from: &mut impl Read, to: &mut impl Write) -> io::Result<String> {
    let mut hasher = hash::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(hasher.finish()),
            Ok(n) => {
                hasher.update(&buffer[..n]);
                to.write_all(&buffer[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Writes a directory's entries to the disk.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Makes the directories of `rel` below `root`, which is never made itself.
pub(crate) fn make_dirs(root: &Path, rel: &str) -> io::Result<()> {
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        let parent = path.clone();
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => sync_dir(&parent)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if !is_real_dir(&path) {
                    return Err(io::Error::other("something is where a folder belongs"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        if fs::symlink_metadata(to).is_ok() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        fs::rename(from, to)
    }
}

/// Swaps two files of one directory in one step: neither path is ever missing.
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let held = a.with_extension("swap");
        fs::rename(b, &held)?;
        fs::rename(a, b)?;
        fs::rename(held, a)
    }
}

/// The temporary file of a change in the directory of its target, where it gets the permissions of
/// that directory (the SMB group's access).
pub(crate) fn temp_path(root: &Path, rel: &str, id: &str) -> PathBuf {
    let parent = match names::parent(rel) {
        Some(dir) => join(root, dir),
        None => root.to_path_buf(),
    };
    parent.join(format!("{TEMP_PREFIX}{id}"))
}

pub(crate) fn is_temp(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX)
}

/// A temporary file which was not written to its end.
pub(crate) fn is_part(name: &str) -> bool {
    is_temp(name) && name.ends_with(PART_SUFFIX)
}

/// The name under which the temporary file `temp` is written.
pub(crate) fn part_path(temp: &Path) -> PathBuf {
    let mut name = temp.as_os_str().to_owned();
    name.push(PART_SUFFIX);
    name.into()
}

/// Makes the temporary file `temp` with the content, its time and mode. It gets the name only
/// when it is whole and on the disk.
fn write_temp(object: &Path, temp: &Path, content: &Content) -> io::Result<()> {
    let part = part_path(temp);
    let written = write_part(object, &part, content).and_then(|()| fs::rename(&part, temp));
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written
}

fn write_part(object: &Path, part: &Path, content: &Content) -> io::Result<()> {
    let mut from = File::open(object)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if content.executable { 0o777 } else { 0o666 });
    }
    let mut to = options.open(part)?;
    if copy_hashed(&mut from, &mut to)? != content.hash {
        return Err(io::Error::other("a stored content is damaged"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = to.metadata()?.permissions();
        let mode = permissions.mode();
        let wanted = if content.executable {
            mode | ((mode & 0o444) >> 2)
        } else {
            mode & !0o111
        };
        if wanted != mode {
            permissions.set_mode(wanted);
            to.set_permissions(permissions)?;
        }
    }
    let modified = u64::try_from(content.modified_ms)
        .ok()
        .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
    if let Some(modified) = modified {
        to.set_times(FileTimes::new().set_modified(modified))?;
    }
    to.sync_all()?;
    if to.metadata()?.len() != content.size {
        return Err(io::Error::other("a written file has another size"));
    }
    Ok(())
}

/// A file to put into a sync folder.
pub(crate) struct Place {
    /// The sync folder.
    pub root: PathBuf,
    pub rel: String,
    /// Where the content is stored.
    pub object: PathBuf,
    pub content: Content,
    /// The contents which the file there may have. Any other stays.
    pub expected: Vec<String>,
    /// Names the temporary file, and the file kept aside.
    pub id: String,
    /// Where a replaced file goes.
    pub aside: PathBuf,
}

#[derive(Debug)]
pub(crate) enum Placed {
    /// Nothing was there.
    Created(Stat),
    /// The old file is kept aside.
    Replaced(Stat),
    /// What is there is not what was expected: nothing changed.
    Changed,
    /// A link or a special file is there: nothing changed.
    Unusable,
}

pub(crate) fn place(place: &Place) -> io::Result<Placed> {
    match look(&place.root, &place.rel)? {
        Disk::Other => return Ok(Placed::Unusable),
        Disk::Dir | Disk::Blocked => return Ok(Placed::Changed),
        Disk::Missing | Disk::File => {}
    }
    if let Some(dir) = names::parent(&place.rel) {
        make_dirs(&place.root, dir)?;
    }
    let target = join(&place.root, &place.rel);
    let temp = temp_path(&place.root, &place.rel, &place.id);
    let parent = temp.parent().map(Path::to_path_buf).unwrap_or_default();
    write_temp(&place.object, &temp, &place.content)?;
    let replaced = match swap_in(&temp, &target, &place.expected) {
        Ok(Some(replaced)) => replaced,
        Ok(None) => {
            // It was swapped in and out again: a program may have written to it meanwhile, and
            // then it is kept aside.
            if hash_file(&temp)? == place.content.hash {
                fs::remove_file(&temp)?;
            } else {
                fs::rename(&temp, &place.aside)?;
            }
            return Ok(Placed::Changed);
        }
        Err(e) => {
            // Only our own copy is removed; anything else there is what was on the share.
            if hash_file(&temp).is_ok_and(|h| h == place.content.hash) {
                let _ = fs::remove_file(&temp);
            }
            return Err(e);
        }
    };
    if replaced {
        fs::rename(&temp, &place.aside)?;
    }
    sync_dir(&parent)?;
    let stat = Stat::of(&fs::symlink_metadata(&target)?);
    Ok(if replaced {
        Placed::Replaced(stat)
    } else {
        Placed::Created(stat)
    })
}

/// Puts `new` where `target` is. Some(true): `new` now holds the old file. None: what is there is
/// not expected, and stays.
fn swap_in(new: &Path, target: &Path, expected: &[String]) -> io::Result<Option<bool>> {
    match fs::symlink_metadata(target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => match rename_no_replace(new, target) {
            Ok(()) => Ok(Some(false)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
        Ok(meta) if meta.is_file() => {
            // A file which is not expected is not touched: moving it would make it look written
            // just now, and so keep it from being read.
            if !expected.contains(&hash_file(target)?) {
                return Ok(None);
            }
            // Swap first and check afterwards: whatever was there is then in our hands.
            exchange(new, target)?;
            match hash_file(new) {
                Ok(found) if expected.contains(&found) => Ok(Some(true)),
                other => {
                    exchange(new, target)?;
                    other.map(|_| None)
                }
            }
        }
        Ok(_) => Ok(None),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken {
    /// Moved aside.
    Moved,
    /// There was no file.
    Gone,
    Changed,
    Unusable,
}

/// Takes the file at `rel` off the share, into `aside`, if it holds `expected`.
pub(crate) fn take(root: &Path, rel: &str, expected: &str, aside: &Path) -> io::Result<Taken> {
    match look(root, rel)? {
        Disk::Missing | Disk::Blocked => return Ok(Taken::Gone),
        Disk::Dir => return Ok(Taken::Changed),
        Disk::Other => return Ok(Taken::Unusable),
        Disk::File => {}
    }
    let target = join(root, rel);
    // as in [`swap_in`]
    match hash_file(&target) {
        Ok(found) if found != expected => return Ok(Taken::Changed),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Taken::Gone),
        Err(e) => return Err(e),
    }
    match fs::rename(&target, aside) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Taken::Gone),
        Err(e) => return Err(e),
    }
    let found = hash_file(aside);
    if found.as_ref().is_ok_and(|h| h == expected) {
        if let Some(parent) = target.parent() {
            sync_dir(parent)?;
        }
        return Ok(Taken::Moved);
    }
    // Back it goes. When something new is there already, it stays aside and is looked at later.
    match rename_no_replace(aside, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    found.map(|_| Taken::Changed)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    Removed,
    Gone,
    /// It stays: it holds only files which are not synchronised.
    Leftovers,
    Changed,
    Unusable,
}

/// Removes an empty folder. Nothing is removed with it.
pub(crate) fn remove_folder(
    root: &Path,
    rel: &str,
    excludes: &Excludes,
    kept: &HashSet<String>,
) -> io::Result<Removal> {
    match look(root, rel)? {
        Disk::Missing | Disk::Blocked => return Ok(Removal::Gone),
        Disk::File => return Ok(Removal::Changed),
        Disk::Other => return Ok(Removal::Unusable),
        Disk::Dir => {}
    }
    let target = join(root, rel);
    match fs::remove_dir(&target) {
        Ok(()) => {
            if let Some(parent) = target.parent() {
                sync_dir(parent)?;
            }
            Ok(Removal::Removed)
        }
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
            Ok(if only_leftovers(root, rel, excludes, kept)? {
                Removal::Leftovers
            } else {
                Removal::Changed
            })
        }
        Err(e) => Err(e),
    }
}

/// Whether a folder holds nothing which the index would take.
fn only_leftovers(
    root: &Path,
    rel: &str,
    excludes: &Excludes,
    kept: &HashSet<String>,
) -> io::Result<bool> {
    for item in fs::read_dir(join(root, rel))? {
        let item = item?;
        let name = item.file_name();
        let Some(name) = name.to_str().filter(|n| names::check_name(n).is_ok()) else {
            continue;
        };
        let path = names::join(Some(rel), name);
        let kind = item.file_type()?;
        if excludes.is_excluded(&path, kind.is_dir()) || !(kind.is_dir() || kind.is_file()) {
            continue;
        }
        if kind.is_dir() && kept.contains(&path) && only_leftovers(root, &path, excludes, kept)? {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use pinohub_sync_protocol::FolderSettings;

    use super::*;

    fn content(bytes: &[u8]) -> Content {
        Content {
            hash: hash::hash_bytes(bytes),
            size: bytes.len() as u64,
            executable: false,
            mode: None,
            modified_ms: 1_000_000,
            edited_ms: None,
        }
    }

    fn placing(dir: &Path, rel: &str, bytes: &[u8], expected: &[&[u8]]) -> Place {
        let object = dir.join("object");
        fs::write(&object, bytes).unwrap();
        Place {
            root: dir.join("folder"),
            rel: rel.into(),
            object,
            content: content(bytes),
            expected: expected.iter().map(|b| hash::hash_bytes(b)).collect(),
            id: "1".into(),
            aside: dir.join("aside"),
        }
    }

    #[test]
    fn only_what_was_expected_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let made = place(&placing(tmp.path(), "a/b.md", b"one", &[])).unwrap();
        assert!(matches!(made, Placed::Created(ref s) if s.modified_ms == 1_000_000));

        let changed = place(&placing(tmp.path(), "a/b.md", b"two", &[b"other"])).unwrap();
        assert!(matches!(changed, Placed::Changed), "{changed:?}");
        assert_eq!(fs::read(folder.join("a/b.md")).unwrap(), b"one");

        let replaced = place(&placing(tmp.path(), "a/b.md", b"two", &[b"one"])).unwrap();
        assert!(matches!(replaced, Placed::Replaced(_)), "{replaced:?}");
        assert_eq!(fs::read(folder.join("a/b.md")).unwrap(), b"two");
        assert_eq!(fs::read(tmp.path().join("aside")).unwrap(), b"one");
        // no temporary file stays
        assert_eq!(fs::read_dir(folder.join("a")).unwrap().count(), 1);
    }

    /// Touching a file would make it look written just now, and keep it from being read.
    #[test]
    fn a_file_which_is_not_expected_is_not_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("a.md");
        fs::write(&file, b"written").unwrap();
        let signature = || Stat::of(&fs::symlink_metadata(&file).unwrap()).signature;
        let before = signature();
        std::thread::sleep(Duration::from_millis(50));

        let changed = place(&placing(tmp.path(), "a.md", b"two", &[b"other"])).unwrap();
        assert!(matches!(changed, Placed::Changed), "{changed:?}");
        assert_eq!(signature(), before);
        let other = hash::hash_bytes(b"other");
        let taken = take(&folder, "a.md", &other, &tmp.path().join("aside")).unwrap();
        assert_eq!(taken, Taken::Changed);
        assert_eq!(signature(), before);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    }

    #[test]
    fn only_what_was_expected_is_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let aside = tmp.path().join("aside");
        fs::write(tmp.path().join("a"), b"written meanwhile").unwrap();
        let old = hash::hash_bytes(b"old");
        assert_eq!(take(tmp.path(), "a", &old, &aside).unwrap(), Taken::Changed);
        assert_eq!(
            fs::read(tmp.path().join("a")).unwrap(),
            b"written meanwhile"
        );
        let now = hash::hash_bytes(b"written meanwhile");
        assert_eq!(take(tmp.path(), "a", &now, &aside).unwrap(), Taken::Moved);
        assert!(!tmp.path().join("a").exists());
        assert_eq!(fs::read(&aside).unwrap(), b"written meanwhile");
        assert_eq!(take(tmp.path(), "a", &now, &aside).unwrap(), Taken::Gone);
    }

    #[test]
    fn a_folder_is_removed_only_when_nothing_of_it_is_synchronised() {
        let tmp = tempfile::tempdir().unwrap();
        let excludes = Excludes::of(&FolderSettings::default()).unwrap();
        let none = HashSet::new();
        let remove = || remove_folder(tmp.path(), "d", &excludes, &none).unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("d/new.md"), b"x").unwrap();
        assert_eq!(remove(), Removal::Changed);
        fs::remove_file(tmp.path().join("d/new.md")).unwrap();
        fs::write(tmp.path().join("d/Thumbs.db"), b"x").unwrap();
        assert_eq!(remove(), Removal::Leftovers);
        assert!(tmp.path().join("d/Thumbs.db").exists());
        fs::remove_file(tmp.path().join("d/Thumbs.db")).unwrap();
        assert_eq!(remove(), Removal::Removed);
        assert_eq!(remove(), Removal::Gone);
    }
}
