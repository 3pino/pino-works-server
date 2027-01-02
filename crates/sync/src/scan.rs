//! Reading the share: what was written there over SMB or by other programs goes into the index.
//!
//! A deletion is recorded only when the file is surely not there. A file which is being written is
//! left for later. A change which leaves the folder without a file waits for a person; undoing it
//! is [`crate::undo`]. What is added while it waits is not part of it
//! ([`FirstSeen`]). Every other change is recorded as it is read; the history takes it back.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pinohub_sync_protocol::api::{PendingAction, PendingRequest};
use pinohub_sync_protocol::exclude::Excludes;
use pinohub_sync_protocol::path as names;
use pinohub_sync_protocol::{Content, EntryKind, FolderSettings, MassCounts, hash, rules};
use server_kit::error::{AppError, AppResult};
use sqlx::SqliteConnection;

use crate::aside::share_author;
use crate::commit::Changing;
use crate::db::{self, Folder, Indexed};
use crate::history::Log;
use crate::share::{self, Disk, Stat};
use crate::{State, Waiting, blocking, error, lock, objects, undo};

/// The content of a file written to the share. `synced_ms`: when the index last recorded the path.
fn share_content(hash: String, stat: &Stat, synced_ms: Option<i64>) -> Content {
    let now = db::now_ms();
    Content {
        hash,
        size: stat.size,
        executable: stat.executable,
        // the share does not tell it: see [`keep_permissions`]
        mode: None,
        modified_ms: stat.modified_ms,
        edited_ms: rules::edit_age(stat.modified_ms, synced_ms, now, now)
            .map(|age| now.saturating_sub(i64::try_from(age).unwrap_or(i64::MAX))),
    }
}

/// The permissions of a file of the share which was changed: of the permissions, only the
/// execute one is taken from the share.
fn keep_permissions(content: &mut Content, stat: &Stat, from: Option<&Indexed>) {
    let Some((from, was)) = from.and_then(|i| Some((i, i.entry.content.as_ref()?))) else {
        return;
    };
    content.executable = stat.executable_after(was.executable, from.disk.as_deref());
    content.mode = was
        .mode
        .map(|mode| rules::with_execute(mode, content.executable));
}

/// The entry which a new file of the share was moved from: a deleted one with its content,
/// rather one of its name.
fn moved_from<'a>(
    index: &'a BTreeMap<String, Indexed>,
    gone: &[(String, Option<String>)],
    path: &str,
    content: &str,
) -> Option<&'a Indexed> {
    // empty files are not taken for one another
    if content == hash::EMPTY_HASH {
        return None;
    }
    let mut same = gone
        .iter()
        .filter(|(_, hash)| hash.as_deref() == Some(content))
        .map(|(path, _)| path.as_str());
    let named = |old: &&str| names::file_name(old) == names::file_name(path);
    let from = same.clone().find(named).or_else(|| same.next())?;
    index.get(from)
}

/// The numbers of a change, and whether it waits for a person: it leaves the folder without a
/// file. `deleted`, `added`: the contents; a deletion and an addition of the same content are a
/// move. The new files are counted by the caller.
fn count(deleted: Vec<&str>, added: Vec<&str>, changed: u64, total: u64) -> (MassCounts, bool) {
    let empties = rules::empties(total, added.len() as u64, deleted.len() as u64);
    let moves = rules::moves(deleted.iter().copied(), added);
    let counts = MassCounts {
        deleted: moves.iter().filter(|m| m.is_none()).count() as u64,
        changed,
        total,
        added: 0,
    };
    (counts, empties)
}

/// The numbers of a change, if it waits for a person.
pub(crate) fn mass(
    deleted: Vec<&str>,
    added: Vec<&str>,
    changed: u64,
    total: u64,
) -> Option<MassCounts> {
    let (counts, waits) = count(deleted, added, changed, total);
    waits.then_some(counts)
}

/// One difference between the share and the index.
enum Change {
    Delete {
        path: String,
        /// For a file.
        hash: Option<String>,
    },
    Folder {
        path: String,
    },
    File {
        path: String,
        content: Content,
        stat: Stat,
        /// What the index had there.
        replaces: Option<String>,
    },
    /// The same content; only what the file looks like changed.
    Same {
        path: String,
        stat: Stat,
    },
}

/// What a waiting change of the share added and deleted when it was first seen. What is added
/// later is not part of it: it is neither counted nor undone.
#[derive(Debug, Default)]
pub(crate) struct FirstSeen {
    /// The new files, with their hash, and the new folders (None).
    pub added: HashMap<String, Option<String>>,
    pub deleted: HashSet<String>,
}

impl FirstSeen {
    /// Whether a difference came after: a new file or folder, also one under a deleted name.
    fn later(&self, change: &Change) -> bool {
        match change {
            Change::Folder { path } => !matches!(self.added.get(path), Some(None)),
            Change::File {
                path,
                content,
                replaces: None,
                ..
            } => self.added.get(path).and_then(Option::as_deref) != Some(content.hash.as_str()),
            Change::File { path, .. } => self.deleted.contains(path),
            Change::Delete { .. } | Change::Same { .. } => false,
        }
    }
}

/// The differences which are judged as one change.
#[derive(Default)]
struct Tally<'a> {
    /// The contents; of a folder none.
    deleted: Vec<&'a str>,
    added: Vec<&'a str>,
    changed: u64,
    /// One for each difference, for the token.
    lines: Vec<String>,
}

impl<'a> Tally<'a> {
    fn delete(&mut self, path: &str, hash: Option<&'a str>) {
        self.deleted.extend(hash);
        self.lines
            .push(format!("D\t{path}\t{}", hash.unwrap_or_default()));
    }
}

/// A file of the share of which no copy could be kept.
#[derive(Clone, Copy)]
enum Skipped {
    NoRoom,
    Unreadable,
}

struct Reading {
    /// When the reading began.
    at_ms: i64,
    /// Deletions (the deepest first), then folders (parents first), then files.
    changes: Vec<Change>,
    /// Kept folders which are gone, or have something to synchronise again.
    unkept: Vec<String>,
    /// Something was still being written: read again later.
    busy: bool,
    /// The new files which are being written, and since when.
    arriving: HashMap<String, Instant>,
    /// Deletions are left out for a new file which is not ready.
    held: bool,
    /// Some file is not among the changes because no copy of it could be kept.
    skipped: Option<Skipped>,
    /// The files in the index before.
    total: u64,
}

impl Reading {
    /// Whether the share is as the index says, as far as it was read.
    fn unchanged(&self) -> bool {
        self.changes
            .iter()
            .all(|change| matches!(change, Change::Same { .. }))
    }

    /// `first`: what the waiting change held when it was first seen; what came later is left out.
    fn tally(&self, first: Option<&FirstSeen>) -> Tally<'_> {
        let mut tally = Tally::default();
        for change in &self.changes {
            if first.is_some_and(|f| f.later(change)) {
                // a new file under a deleted name: the old one stays deleted by the change
                if let Change::File {
                    path,
                    replaces: Some(old),
                    ..
                } = change
                {
                    tally.delete(path, Some(old));
                }
                continue;
            }
            match change {
                Change::Delete { path, hash } => tally.delete(path, hash.as_deref()),
                Change::Folder { path } => tally.lines.push(format!("F\t{path}")),
                Change::File {
                    path,
                    content,
                    replaces,
                    ..
                } => {
                    match replaces {
                        Some(old) => tally.changed += u64::from(*old != content.hash),
                        None => tally.added.push(content.hash.as_str()),
                    }
                    tally.lines.push(format!("W\t{path}\t{}", content.hash));
                }
                Change::Same { .. } => {}
            }
        }
        tally
    }

    /// What a waiting change which is seen now holds.
    fn first_seen(&self) -> FirstSeen {
        let mut first = FirstSeen::default();
        for change in &self.changes {
            match change {
                Change::Delete { path, .. } => {
                    first.deleted.insert(path.clone());
                }
                Change::Folder { path } => {
                    first.added.insert(path.clone(), None);
                }
                Change::File {
                    path,
                    content,
                    replaces: None,
                    ..
                } => {
                    first.added.insert(path.clone(), Some(content.hash.clone()));
                }
                Change::File { .. } | Change::Same { .. } => {}
            }
        }
        first
    }

    /// The change which waits for a person, if this is one. `undoing`: an undo of one did not
    /// finish, and whatever differs still waits.
    fn waiting(&self, undoing: bool, first: Option<&FirstSeen>) -> Option<Waiting> {
        let Tally {
            deleted,
            added,
            changed,
            mut lines,
        } = self.tally(first);
        let new_files = added.len() as u64;
        let (mut counts, waits) = count(deleted, added, changed, self.total);
        if !waits && !(undoing && !lines.is_empty()) {
            return None;
        }
        counts.added = new_files;
        // a folder which is left to take away, say
        if counts.deleted == 0 && counts.changed == 0 && counts.added == 0 {
            counts.changed = lines.len() as u64;
        }
        lines.sort();
        Some(Waiting {
            counts,
            token: hash::hash_bytes(lines.join("\n").as_bytes()),
        })
    }
}

/// What is on the share.
#[derive(Default)]
struct Walk {
    files: BTreeMap<String, Stat>,
    dirs: BTreeSet<String>,
    /// Paths which could not be read, or hold a link: what the index has there and below stays.
    unknown: Vec<String>,
    /// The server's own files which were not written to their end.
    parts: Vec<String>,
}

impl Walk {
    fn unreadable(&self, path: &str) -> bool {
        self.unknown
            .iter()
            .any(|u| u == path || names::is_under(path, u))
    }
}

fn list(dir: &Path) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        // a name which is not text cannot be synchronised
        if let Ok(name) = entry?.file_name().into_string() {
            found.push(name);
        }
    }
    Ok(found)
}

fn walk(root: &Path, excludes: &Excludes, index: &BTreeMap<String, Indexed>) -> io::Result<Walk> {
    let mut found = Walk::default();
    let mut stack = vec![None::<String>];
    while let Some(dir) = stack.pop() {
        let at = match &dir {
            Some(d) => share::join(root, d),
            None => root.to_path_buf(),
        };
        let entries = match (list(&at), &dir) {
            (Ok(entries), _) => entries,
            (Err(_), Some(d)) => {
                found.unknown.push(d.clone());
                continue;
            }
            (Err(e), None) => return Err(e),
        };
        // of names which differ only by case, one is synchronised: the one the index has
        let mut by_key: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in entries {
            if share::is_part(&name) {
                found.parts.push(names::join(dir.as_deref(), &name));
                continue;
            }
            by_key.entry(names::name_key(&name)).or_default().push(name);
        }
        for mut same in by_key.into_values() {
            same.sort();
            let chosen = same
                .iter()
                .find(|n| index.contains_key(&names::join(dir.as_deref(), n)))
                .unwrap_or(&same[0]);
            if names::check_name(chosen).is_err() {
                continue;
            }
            let path = names::join(dir.as_deref(), chosen);
            let Ok(meta) = fs::symlink_metadata(at.join(chosen)) else {
                found.unknown.push(path);
                continue;
            };
            if excludes.is_excluded(&path, meta.is_dir()) {
                continue;
            }
            if meta.is_dir() {
                found.dirs.insert(path.clone());
                stack.push(Some(path));
            } else if meta.is_file() {
                found.files.insert(path, Stat::of(&meta));
            } else {
                found.unknown.push(path);
            }
        }
    }
    Ok(found)
}

/// A new file which is being written may be the other half of a move, so deletions wait for it:
/// for this many times the quiet time. One which is written for longer is a file of its own (a
/// log), and holds nothing back.
const ARRIVING_SETTLES: i64 = 6;

/// The files of a folder of the share which would be synchronised, and their bytes.
pub(crate) fn count_files(root: &Path) -> io::Result<(u64, u64)> {
    let excludes = Excludes::of(&FolderSettings::default()).map_err(io::Error::other)?;
    let found = walk(root, &excludes, &BTreeMap::new())?;
    let bytes = found.files.values().map(|stat| stat.size).sum();
    Ok((found.files.len() as u64, bytes))
}

struct Input {
    root: PathBuf,
    sync_dir: PathBuf,
    excludes: Excludes,
    index: BTreeMap<String, Indexed>,
    kept: HashSet<String>,
    settle_ms: i64,
    open: HashSet<String>,
    /// How many bytes may still be stored.
    room: u64,
    /// [`Reading::arriving`] of the reading before.
    arriving: HashMap<String, Instant>,
}

/// Compares the share with the index, storing the new contents.
fn compare(input: Input) -> io::Result<Reading> {
    let Input {
        root,
        sync_dir,
        excludes,
        index,
        kept,
        settle_ms,
        open,
        mut room,
        arriving: before,
    } = input;
    let found = walk(&root, &excludes, &index)?;
    // the caller holds the folder's lock, so none of these is being written
    for part in &found.parts {
        if let Err(e) = fs::remove_file(share::join(&root, part)) {
            tracing::warn!("sync: cannot remove a half written file: {e}");
        }
    }
    let now = db::now_ms();
    // only what the folder synchronises: a file which it leaves out stays in the index, and would
    // keep an emptied share from looking empty
    let total = index
        .iter()
        .filter(|(path, i)| i.entry.kind == EntryKind::File && !excludes.is_excluded(path, false))
        .count() as u64;

    let mut changes = Vec::new();
    let mut gone = Vec::new();
    for (path, known) in &index {
        let is_dir = known.entry.kind == EntryKind::Dir;
        let seen = if is_dir {
            found.dirs.contains(path)
        } else {
            found.files.contains_key(path)
        };
        if seen || found.unreadable(path) || excludes.is_excluded(path, is_dir) {
            continue;
        }
        // only what is surely not there is deleted
        let deleted = match share::look(&root, path) {
            Ok(Disk::Missing | Disk::Blocked) => true,
            Ok(Disk::Dir) => !is_dir,
            Ok(Disk::File) => is_dir,
            Ok(Disk::Other) | Err(_) => false,
        };
        if deleted {
            gone.push((path.clone(), known.file_hash().map(str::to_owned)));
        }
    }
    gone.sort_by_key(|(path, _)| Reverse(names::depth(path)));

    let mut unkept: Vec<String> = kept
        .iter()
        .filter(|k| !found.dirs.contains(*k) && !found.unreadable(k))
        .cloned()
        .collect();
    let mut folders = Vec::new();
    for dir in &found.dirs {
        if index
            .get(dir)
            .is_some_and(|i| i.entry.kind == EntryKind::Dir)
        {
            continue;
        }
        if kept.contains(dir) {
            // deleted on a device: back only with something to synchronise
            let has_content = found.files.keys().any(|f| names::is_under(f, dir))
                || found
                    .dirs
                    .iter()
                    .any(|d| names::is_under(d, dir) && !kept.contains(d));
            if !has_content {
                continue;
            }
            unkept.push(dir.clone());
        }
        folders.push(Change::Folder { path: dir.clone() });
    }

    let mut files = Vec::new();
    let mut busy = false;
    let mut skipped = None;
    // a new file which is not ready may be the other half of a move
    let mut hold = false;
    let mut arriving = HashMap::new();
    let arriving_for = Duration::from_millis(
        u64::try_from(settle_ms.saturating_mul(ARRIVING_SETTLES)).unwrap_or_default(),
    );
    let mut written = |path: &str| {
        let since = before.get(path).copied().unwrap_or_else(Instant::now);
        arriving.insert(path.to_owned(), since);
        since.elapsed() <= arriving_for
    };
    for (path, looks) in &found.files {
        let known = index.get(path).filter(|i| i.entry.kind == EntryKind::File);
        if known.is_some_and(|i| i.read_as(looks)) {
            continue;
        }
        if settle_ms > 0
            && (now.saturating_sub(looks.changed_ms) < settle_ms || open.contains(path))
        {
            busy = true;
            if known.is_none() {
                hold |= written(path);
            }
            continue;
        }
        let file = share::join(&root, path);
        let mut looks = looks.clone();
        let was = known.and_then(|i| Some((i, i.entry.content.as_ref()?)));
        // another file which lacks what the one before it had: it is given that again
        if let Some((known, was)) = was
            && was.executable
            && !looks.executable
            && looks.is_another_file(known.disk.as_deref())
        {
            let again = share::set_execute(&file, true).and_then(|()| fs::symlink_metadata(&file));
            match again {
                Ok(meta) => looks = Stat::of(&meta),
                Err(e) => tracing::debug!("sync: cannot keep a file of the share executable: {e}"),
            }
        }
        // Read only to see that nothing changed, without copying it again.
        if let Some((known, was)) = was
            && let Some(old) = known.file_hash()
            && was.executable == looks.executable_after(was.executable, known.disk.as_deref())
            && objects::size(&sync_dir, old) == Some(looks.size)
            && share::hash_file(&file).is_ok_and(|h| h == old)
            && fs::symlink_metadata(&file).is_ok_and(|m| Stat::of(&m) == looks)
        {
            files.push(Change::Same {
                path: path.clone(),
                stat: looks,
            });
            continue;
        }
        if looks.size > room {
            tracing::warn!("sync: not enough free space to read a file of the share");
            hold |= known.is_none();
            skipped = Some(Skipped::NoRoom);
            continue;
        }
        match objects::store(&sync_dir, &file) {
            Ok(Some((hash, stat))) => {
                room = room.saturating_sub(stat.size);
                let from = known.or_else(|| moved_from(&index, &gone, path, &hash));
                let mut content = share_content(hash, &stat, known.map(|i| i.entry.at_ms));
                if known.is_some() {
                    keep_permissions(&mut content, &stat, from);
                } else {
                    // a moved file has its execute permission with it
                    let was = from.and_then(|i| i.entry.content.as_ref());
                    content.mode = was
                        .and_then(|c| c.mode)
                        .map(|mode| rules::with_execute(mode, content.executable));
                }
                files.push(Change::File {
                    path: path.clone(),
                    content,
                    replaces: known.and_then(Indexed::file_hash).map(str::to_owned),
                    stat,
                });
            }
            Ok(None) => {
                busy = true;
                if known.is_none() {
                    hold |= written(path);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => busy = true,
            // Unreadable: what the index has stays. A new one does not hold back deletions, as
            // it would do so for as long as it is there (a moved file keeps its permissions).
            Err(e) => {
                tracing::warn!("sync: cannot read a file of the share: {e}");
                if known.is_some() {
                    skipped = Some(Skipped::Unreadable);
                }
            }
        }
    }

    if hold {
        // What takes the place of a held deletion waits with it: the index never has two
        // spellings of one name, nor a folder where a file has not been deleted.
        let held: HashSet<String> = gone.iter().map(|(path, _)| names::path_key(path)).collect();
        let free = |change: &Change| match change {
            Change::Folder { path } | Change::File { path, .. } => !names::ancestors(path)
                .chain([path.as_str()])
                .any(|p| held.contains(&names::path_key(p))),
            Change::Delete { .. } | Change::Same { .. } => true,
        };
        folders.retain(free);
        files.retain(free);
    } else {
        changes.extend(
            gone.into_iter()
                .map(|(path, hash)| Change::Delete { path, hash }),
        );
    }
    changes.append(&mut folders);
    changes.append(&mut files);
    Ok(Reading {
        at_ms: now,
        changes,
        unkept,
        busy,
        arriving,
        held: hold,
        skipped,
        total,
    })
}

/// None: the storage or the folder is not there; nothing is concluded from that.
async fn read(
    state: &State,
    conn: &mut SqliteConnection,
    folder: &Folder,
) -> AppResult<Option<Reading>> {
    let Some(held) = state.config.share.hold() else {
        return Ok(None);
    };
    objects::prepare(&held.sync_dir()).map_err(error::io)?;
    let Some(root) = held.folder(&folder.path) else {
        return Ok(None);
    };
    let excludes = state
        .excludes(&folder.settings)
        .map_err(|_| error::bad_request("除外の書式が正しくありません"))?;
    let input = Input {
        root,
        sync_dir: held.sync_dir(),
        excludes,
        index: db::live(conn, &folder.id).await?,
        kept: db::kept(conn, &folder.id).await?,
        settle_ms: i64::try_from(state.config.settle.as_millis()).unwrap_or(i64::MAX),
        open: state.activity.open_in(&folder.id),
        room: held
            .free_space()
            .map_err(error::io)?
            .saturating_sub(state.config.min_free_bytes),
        arriving: lock(&state.arriving)
            .get(&folder.id)
            .cloned()
            .unwrap_or_default(),
    };
    let reading = blocking(move || {
        // the paths go through the held share
        let _held = held;
        compare(input)
    })
    .await?;
    match reading {
        Ok(reading) => {
            lock(&state.arriving).insert(folder.id.clone(), reading.arriving.clone());
            Ok(Some(reading))
        }
        Err(e) => {
            tracing::warn!("sync: cannot read a folder of the share: {e}");
            Ok(None)
        }
    }
}

/// Records what was read. Returns whether the index changed.
async fn record(conn: &mut SqliteConnection, folder: &str, reading: &Reading) -> AppResult<bool> {
    let changes: Vec<&Change> = reading.changes.iter().collect();
    record_changes(conn, folder, &changes, reading).await
}

/// Records what was added since the waiting change was first seen: it is not part of it. Returns
/// whether the index changed.
async fn take_in(
    conn: &mut SqliteConnection,
    folder: &str,
    reading: &Reading,
    first: &FirstSeen,
) -> AppResult<bool> {
    let later: Vec<&Change> = reading.changes.iter().filter(|c| first.later(c)).collect();
    if later.is_empty() {
        return Ok(false);
    }
    record_changes(conn, folder, &later, reading).await
}

async fn record_changes(
    conn: &mut SqliteConnection,
    folder: &str,
    changes: &[&Change],
    reading: &Reading,
) -> AppResult<bool> {
    let mut log = Log::share();
    let mut recorded = false;
    let mut tx = db::write(conn).await?;
    for &change in changes {
        match change {
            Change::Delete { path, .. } => {
                let live = db::entry(&mut tx, folder, path)
                    .await?
                    .is_some_and(|i| i.entry.is_live());
                if live {
                    let kind = EntryKind::Deleted;
                    db::record(&mut tx, folder, path, kind, None, &mut log, None).await?;
                    recorded = true;
                }
            }
            Change::Folder { path } => {
                let there = db::entry(&mut tx, folder, path)
                    .await?
                    .is_some_and(|i| i.entry.kind == EntryKind::Dir);
                if !there && db::make_parents(&mut tx, folder, path, &mut log).await? {
                    let kind = EntryKind::Dir;
                    db::record(&mut tx, folder, path, kind, None, &mut log, None).await?;
                    recorded = true;
                }
            }
            Change::File {
                path,
                content,
                stat,
                ..
            } => {
                let is_dir = db::entry(&mut tx, folder, path)
                    .await?
                    .is_some_and(|i| i.entry.kind == EntryKind::Dir);
                if !is_dir && db::make_parents(&mut tx, folder, path, &mut log).await? {
                    db::record(
                        &mut tx,
                        folder,
                        path,
                        EntryKind::File,
                        Some(content),
                        &mut log,
                        Some((stat, reading.at_ms)),
                    )
                    .await?;
                    recorded = true;
                }
            }
            Change::Same { path, stat } => {
                db::seen(&mut tx, folder, path, stat, reading.at_ms).await?;
            }
        }
    }
    for path in &reading.unkept {
        db::forget_kept(&mut tx, folder, path).await?;
    }
    tx.commit().await?;
    Ok(recorded)
}

/// How a reading of a folder ended.
pub(crate) enum Reconciled {
    Done,
    /// Something was still being written.
    Again,
}

/// Reads a folder's share into the index.
pub(crate) async fn reconcile(state: &State, id: &str) -> AppResult<Reconciled> {
    let _folder = state.lock_folder(id).await;
    reconcile_locked(state, id).await
}

/// [`reconcile`] for a caller which holds the folder's lock.
pub(crate) async fn reconcile_locked(state: &State, id: &str) -> AppResult<Reconciled> {
    // an undo which did not finish goes on first
    let mut undoing = undo::resume(state, id).await?;
    let mut conn = state.pool.acquire().await?;
    let Some(folder) = db::folder(&mut conn, id).await? else {
        lock(&state.waiting).remove(id);
        return Ok(Reconciled::Done);
    };
    let Some(reading) = read(state, &mut conn, &folder).await? else {
        lock(&state.waiting).remove(id);
        return Ok(Reconciled::Done);
    };
    let after = if reading.busy {
        Reconciled::Again
    } else {
        Reconciled::Done
    };
    if undoing && reading.unchanged() && !reading.busy && reading.skipped.is_none() {
        // nothing differs any more
        db::clear_undos(&mut conn, id).await?;
        db::forget_first_seen(&mut conn, id).await?;
        undoing = false;
    }
    let first = db::first_seen(&mut conn, id).await?;
    // While an undo is stopped, what was added since is not held back with it.
    let taken = match &first {
        Some(first) if undoing => take_in(&mut conn, id, &reading, first).await?,
        _ => false,
    };
    if let Some(waiting) = reading.waiting(undoing, first.as_ref()) {
        if first.is_none() {
            db::set_first_seen(&mut conn, id, &reading.first_seen()).await?;
        }
        let old = lock(&state.waiting).insert(id.to_owned(), waiting.clone());
        drop(conn);
        let new = old.as_ref() != Some(&waiting);
        if new {
            tracing::info!(
                deleted = waiting.counts.deleted,
                changed = waiting.counts.changed,
                added = waiting.counts.added,
                "sync: a change on the share which empties a folder waits for a person"
            );
        }
        if new || taken {
            state.notify(id, None).await;
        }
        return Ok(after);
    }
    // The waiting change is held back while deletions are left out of the reading.
    if undoing || (first.is_some() && reading.held) {
        drop(conn);
        if taken {
            state.notify(id, None).await;
        }
        return Ok(Reconciled::Again);
    }
    lock(&state.waiting).remove(id);
    // the storage may have gone while it was read
    if state.config.share.hold().is_none() {
        return Ok(Reconciled::Done);
    }
    let recorded = record(&mut conn, id, &reading).await?;
    if first.is_some() && reading.skipped.is_none() {
        db::forget_first_seen(&mut conn, id).await?;
    }
    drop(conn);
    if recorded {
        state.notify(id, None).await;
    }
    Ok(after)
}

/// Records what an undo of this reading puts back, before any of it is. What is on the share now
/// is kept in the history. `first`: what came after the change was first seen stays.
async fn begin_undo(
    conn: &mut SqliteConnection,
    folder: &str,
    reading: &Reading,
    first: Option<&FirstSeen>,
) -> AppResult<()> {
    let by = share_author();
    // path -> what the file there holds
    let mut paths: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    // what is taken away again is not part of the history
    let mut unlisted = Log::unlisted();
    let mut tx = db::write(conn).await?;
    for change in &reading.changes {
        if first.is_some_and(|f| f.later(change)) {
            continue;
        }
        match change {
            Change::Delete { path, .. } | Change::Folder { path } => {
                paths.entry(path).or_insert(None);
            }
            Change::File {
                path,
                content,
                replaces,
                ..
            } => {
                db::keep_version(&mut tx, folder, path, content, &by).await?;
                // A new file is taken away. The record of its deletion lists it among the
                // changes, so that a person reaches its history.
                let live = db::entry(&mut tx, folder, path)
                    .await?
                    .is_some_and(|i| i.entry.is_live());
                if replaces.is_none() && !live {
                    let kind = EntryKind::Deleted;
                    db::record(&mut tx, folder, path, kind, None, &mut unlisted, None).await?;
                }
                paths.insert(path, Some(&content.hash));
            }
            Change::Same { path, stat } => {
                db::seen(&mut tx, folder, path, stat, reading.at_ms).await?;
            }
        }
    }
    for (path, found) in paths {
        db::add_undo(&mut tx, folder, path, found).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A person's answer to a large change of the share.
pub(crate) async fn answer(state: &State, id: &str, request: PendingRequest) -> AppResult<()> {
    let mut changing = Changing::open(state, id).await?;
    let mut conn = state.pool.acquire().await?;
    let undoing = !db::undos(&mut conn, id).await?.is_empty();
    let reading = read(state, &mut conn, &changing.folder)
        .await?
        .ok_or_else(error::storage_unavailable)?;
    let first = db::first_seen(&mut conn, id).await?;
    let waiting = reading.waiting(undoing, first.as_ref());
    let shown = waiting.as_ref().is_some_and(|w| w.token == request.token);
    // A file which is written all the time does not stop the answer: it is judged by itself,
    // later.
    let partly = first.is_some() && reading.held;
    if partly || !shown {
        // what waits now is shown the next time the folder is asked for
        match waiting {
            Some(waiting) => lock(&state.waiting).insert(id.to_owned(), waiting),
            None => lock(&state.waiting).remove(id),
        };
        state.activity.touch(id);
        return Err(error::stale());
    }
    let share = state.config.share.lock.clone().lock_owned().await;
    let undone = match request.action {
        PendingAction::Apply => {
            record(&mut conn, id, &reading).await?;
            db::clear_undos(&mut conn, id).await?;
            db::forget_first_seen(&mut conn, id).await?;
            None
        }
        // only when everything written to the share is in the history first
        PendingAction::Restore => match reading.skipped {
            Some(Skipped::NoRoom) => return Err(error::insufficient_storage()),
            Some(Skipped::Unreadable) => {
                return Err(AppError::internal("a file of the share cannot be read"));
            }
            None => {
                // what was added since the change was first seen stays, and is taken in
                if let Some(first) = &first {
                    take_in(&mut conn, id, &reading, first).await?;
                }
                begin_undo(&mut conn, id, &reading, first.as_ref()).await?;
                Some(match undo::run(&mut changing, &mut conn).await {
                    Ok(true) => db::forget_first_seen(&mut conn, id)
                        .await
                        .map_err(AppError::from),
                    Ok(false) => Err(error::stale()),
                    Err(e) => Err(e),
                })
            }
        },
    };
    lock(&state.waiting).remove(id);
    drop((share, conn, changing));
    // what is left of an undo, and what else differs, is shown from now on
    if undone.is_some()
        && let Err(e) = reconcile(state, id).await
    {
        tracing::warn!("sync: cannot read a folder of the share: {}", e.message);
    }
    state.notify(id, None).await;
    undone.unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use pinohub_sync_protocol::Entry;

    use super::*;

    #[test]
    fn a_new_spelling_waits_with_the_held_deletion_of_the_old() {
        let dir = tempfile::tempdir().unwrap();
        let (root, sync_dir) = (dir.path().join("root"), dir.path().join("sync"));
        fs::create_dir(&root).unwrap();
        objects::prepare(&sync_dir).unwrap();
        fs::write(root.join("note.md"), "new").unwrap();
        // does not fit, so it is still on its way: nothing is taken as deleted yet
        fs::write(root.join("big.bin"), [0; 100]).unwrap();
        let old = Indexed {
            entry: Entry {
                path: "Note.md".into(),
                kind: EntryKind::File,
                content: Some(Content {
                    hash: hash::hash_bytes(b"old"),
                    size: 3,
                    executable: false,
                    mode: None,
                    modified_ms: 0,
                    edited_ms: None,
                }),
                version: "1".into(),
                seq: 1,
                at_ms: 0,
                author: share_author(),
            },
            disk: None,
            checked_ms: 0,
        };
        let reading = compare(Input {
            root,
            sync_dir,
            excludes: Excludes::new::<String>(&[]).unwrap(),
            index: BTreeMap::from([("Note.md".to_owned(), old)]),
            kept: HashSet::new(),
            settle_ms: 0,
            open: HashSet::new(),
            room: 10,
            arriving: HashMap::new(),
        })
        .unwrap();
        assert!(reading.changes.is_empty());
    }
}
