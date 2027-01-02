//! The changes which devices ask for: a commit, the choice of a conflict, the restore of a version,
//! the taking back of an entry of the history.
//!
//! The share is changed first and the index after it, one path at a time. A file is replaced or
//! removed only when it holds what the index says (or what is being written anyway): anything else
//! is a write to the share which is not read yet, and the operation is answered as `stale`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use pinohub_sync_protocol::api::{
    Choice, CommitRequest, CommitResponse, NewContent, Op, OpResult, ResolveRequest,
    RestoreRequest, RevertMode, RevertRequest, RevertResponse, code,
};
use pinohub_sync_protocol::exclude::Excludes;
use pinohub_sync_protocol::history::{self as past, Step};
use pinohub_sync_protocol::path as names;
use pinohub_sync_protocol::rules::{self, Current, DeleteDecision, MkdirDecision, PutDecision};
use pinohub_sync_protocol::{
    Author, ChangeKind, Conflict, Content, Entry, EntryKind, Failure, MassCounts, Via,
};
use pinohub_sync_protocol::{app_settings, hash, lines};
use server_kit::error::{AppError, AppResult};
use sqlx::SqliteConnection;

use crate::db::{self, Folder, Indexed};
use crate::history::{self, Log};
use crate::naming::Names;
use crate::share::{self, Disk, Held, Place, Placed, Removal, Taken};
use crate::{State, blocking, error, objects, scan};

/// The outcome of making a content the file of a path.
// made once for a write, and taken apart at once
#[allow(clippy::large_enum_variant)]
pub(crate) enum Written {
    Done(Entry),
    /// The path is not as expected: a folder is there, or a write to the share is not read yet.
    Stale,
    /// A name differing only by case is on the share.
    NameTaken,
    /// A link or a special file is on the way.
    Unusable,
}

/// One sync folder while it is changed. Holds its lock.
pub(crate) struct Changing<'a> {
    pub state: &'a State,
    pub folder: Folder,
    pub excludes: Excludes,
    pub held: Held,
    /// Who records what is changed, and in which entry of the history.
    pub log: Log,
    /// Folder of the share -> its names by their form without case, as first read.
    names: HashMap<String, HashMap<String, String>>,
    /// None: the caller holds the folder's lock.
    _lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl<'a> Changing<'a> {
    /// Takes the folder's lock and checks that it can be changed: it is registered, the storage is
    /// there, and the folder is where it was.
    pub(crate) async fn open(state: &'a State, id: &str) -> AppResult<Self> {
        let lock = state.lock_folder(id).await;
        let mut changing = Self::held(state, id).await?;
        changing._lock = Some(lock);
        Ok(changing)
    }

    /// [`Changing::open`] for a caller which holds the folder's lock.
    pub(crate) async fn held(state: &'a State, id: &str) -> AppResult<Self> {
        let folder = db::folder(&mut *state.pool.acquire().await?, id)
            .await?
            .ok_or_else(error::folder_not_found)?;
        let held = state
            .config
            .share
            .hold()
            .ok_or_else(error::storage_unavailable)?;
        objects::prepare(&held.sync_dir()).map_err(error::io)?;
        if held.folder(&folder.path).is_none() {
            return Err(error::folder_missing());
        }
        let excludes = state
            .excludes(&folder.settings)
            .map_err(|_| error::bad_request("除外の書式が正しくありません"))?;
        Ok(Self {
            state,
            folder,
            excludes,
            held,
            log: Log::unlisted(),
            names: HashMap::new(),
            _lock: None,
        })
    }

    /// The folder on the share. Asked before each change: it is never made again.
    pub(crate) fn root(&self) -> AppResult<PathBuf> {
        if self.state.config.share.hold().is_none() {
            return Err(error::storage_unavailable());
        }
        self.held
            .folder(&self.folder.path)
            .ok_or_else(error::folder_missing)
    }

    /// The content of an operation, when it was received.
    fn uploaded(&self, new: &NewContent) -> Option<Content> {
        (objects::size(&self.held.sync_dir(), &new.hash)? == new.size).then(|| content_of(new))
    }

    /// The bytes of an uploaded content.
    fn object(&self, hash: &str) -> AppResult<Vec<u8>> {
        fs::read(objects::path(&self.held.sync_dir(), hash)).map_err(error::io)
    }

    /// What to answer when the share has, at or above `path`, a name differing only by case which
    /// the index does not have. `Stale` while it is still to be read; `NameTaken` when it is never
    /// read (excluded, a link).
    fn share_clash(&mut self, root: &Path, path: &str) -> AppResult<Option<Written>> {
        let mut dir = root.to_path_buf();
        let mut rel = String::new();
        for part in path.split('/') {
            let exact = dir.join(part);
            if fs::symlink_metadata(&exact).is_err() {
                if !self.names.contains_key(&rel) {
                    let listing = names_in(&dir).map_err(error::io)?;
                    self.names.insert(rel.clone(), listing);
                }
                let other = self
                    .names
                    .get(&rel)
                    .and_then(|l| l.get(&names::name_key(part)));
                let Some(other) = other.filter(|n| *n != part) else {
                    return Ok(None);
                };
                let Ok(meta) = fs::symlink_metadata(dir.join(other)) else {
                    return Ok(None);
                };
                let other_path = names::join((!rel.is_empty()).then_some(rel.as_str()), other);
                let read_later = (meta.is_file() || meta.is_dir())
                    && names::check_name(other).is_ok()
                    && !self.excludes.is_excluded(&other_path, meta.is_dir());
                return Ok(Some(if read_later {
                    Written::Stale
                } else {
                    Written::NameTaken
                }));
            }
            dir = exact;
            rel = names::join((!rel.is_empty()).then_some(rel.as_str()), part);
        }
        Ok(None)
    }

    /// The note of a file which is about to be taken off the share.
    fn aside(&self, path: &str, hash: String) -> db::Aside {
        db::Aside {
            id: db::new_id(),
            folder: self.folder.id.clone(),
            path: path.to_owned(),
            hash,
            at_ms: db::now_ms(),
            disk: None,
        }
    }

    /// Puts a content where `path` is on the share, if the file there holds one of `expected`.
    /// `known`: what the index says it holds.
    async fn place(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        content: &Content,
        known: Option<String>,
        expected: Vec<String>,
    ) -> AppResult<Placed> {
        let root = self.root()?;
        let hash = known.unwrap_or_else(|| content.hash.clone());
        let aside = self.aside(path, hash);
        // Noted before the file is touched: after a stop half way the old file is found.
        db::add_aside(conn, &aside).await?;
        let sync_dir = self.held.sync_dir();
        let place = Place {
            root,
            rel: path.to_owned(),
            object: objects::path(&sync_dir, &content.hash),
            content: content.clone(),
            expected,
            id: aside.id.clone(),
            aside: objects::asides(&sync_dir).join(&aside.id),
        };
        // on an error the note stays, for the look at the files kept aside
        let kept = place.aside.clone();
        let placed = blocking(move || share::place(&place))
            .await?
            .map_err(error::io)?;
        // nothing was taken off the share
        if fs::symlink_metadata(&kept).is_err() {
            db::remove_aside(conn, &aside.id).await?;
        }
        Ok(placed)
    }

    /// Takes the file at `path` off the share, if it holds `expected`.
    async fn take(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        expected: &str,
    ) -> AppResult<Taken> {
        let root = self.root()?;
        let aside = self.aside(path, expected.to_owned());
        db::add_aside(conn, &aside).await?;
        let kept = objects::asides(&self.held.sync_dir()).join(&aside.id);
        let (rel, hash, to) = (path.to_owned(), expected.to_owned(), kept.clone());
        let taken = blocking(move || share::take(&root, &rel, &hash, &to))
            .await?
            .map_err(error::io)?;
        // A file which could not go back stays aside, and keeps its note.
        if taken != Taken::Moved && fs::symlink_metadata(&kept).is_err() {
            db::remove_aside(conn, &aside.id).await?;
        }
        Ok(taken)
    }

    /// Makes `content` the file at `path`: on the share, then in the index.
    pub(crate) async fn write_file(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        content: &Content,
    ) -> AppResult<Written> {
        let row = db::entry(conn, &self.folder.id, path).await?;
        let live = row.as_ref().filter(|i| i.entry.is_live());
        if live.is_some_and(|i| i.entry.kind == EntryKind::Dir)
            || db::file_above(conn, &self.folder.id, path).await?
        {
            return Ok(Written::Stale);
        }
        // also for a conflict's or a version's path: another spelling may have taken its place
        if live.is_none() && db::clashes(conn, &self.folder.id, path).await? {
            return Ok(Written::NameTaken);
        }
        let root = self.root()?;
        if let Some(clash) = self.share_clash(&root, path)? {
            return Ok(clash);
        }
        let current = live.and_then(|i| i.entry.content.as_ref());
        let content = &as_current(content.clone(), None, current);
        let known = live.and_then(Indexed::file_hash).map(str::to_owned);
        // A change of permissions alone writes nothing: the file of the share stays.
        let read = live
            .filter(|_| known.as_deref() == Some(content.hash.as_str()))
            .and_then(|i| i.disk.clone());
        let kept = match read {
            Some(read) => {
                let (root, rel) = (root.clone(), path.to_owned());
                let executable = content.executable;
                blocking(move || share::set_execute_as_read(&root, &rel, &read, executable))
                    .await?
                    .map_err(error::io)?
            }
            None => None,
        };
        let stat = match kept {
            Some(stat) => stat,
            // not as it was read: as for a new content, whatever is there is looked at
            None => {
                let expected = known
                    .iter()
                    .cloned()
                    .chain([content.hash.clone()])
                    .collect();
                match self.place(conn, path, content, known, expected).await? {
                    Placed::Created(stat) | Placed::Replaced(stat) => stat,
                    Placed::Changed => return Ok(Written::Stale),
                    Placed::Unusable => return Ok(Written::Unusable),
                }
            }
        };
        let mut tx = db::write(conn).await?;
        db::make_parents(&mut tx, &self.folder.id, path, &mut self.log).await?;
        let entry = db::record(
            &mut tx,
            &self.folder.id,
            path,
            EntryKind::File,
            Some(content),
            &mut self.log,
            Some((&stat, db::now_ms())),
        )
        .await?;
        for dir in names::ancestors(path) {
            db::forget_kept(&mut tx, &self.folder.id, dir).await?;
        }
        tx.commit().await?;
        Ok(Written::Done(entry))
    }

    /// Puts what the index has for `path` back onto the share, where the file now holds `found`
    /// (None: there is no file).
    pub(crate) async fn put_back(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        content: &Content,
        found: Option<String>,
    ) -> AppResult<()> {
        let expected = found
            .iter()
            .cloned()
            .chain([content.hash.clone()])
            .collect();
        match self.place(conn, path, content, found, expected).await? {
            Placed::Created(stat) | Placed::Replaced(stat) => {
                db::seen(conn, &self.folder.id, path, &stat, db::now_ms()).await?;
                Ok(())
            }
            Placed::Changed | Placed::Unusable => Err(error::stale()),
        }
    }

    /// Takes a file which the index does not have off the share.
    pub(crate) async fn take_added(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        hash: &str,
    ) -> AppResult<()> {
        match self.take(conn, path, hash).await? {
            Taken::Moved | Taken::Gone => Ok(()),
            Taken::Changed | Taken::Unusable => Err(error::stale()),
        }
    }

    async fn live_entry(
        &self,
        conn: &mut SqliteConnection,
        path: &str,
    ) -> AppResult<Option<Entry>> {
        Ok(db::entry(conn, &self.folder.id, path)
            .await?
            .map(|i| i.entry)
            .filter(Entry::is_live))
    }

    /// What an operation which could not be written is answered.
    fn refused(&self, written: &Written, current: Option<Entry>) -> OpResult {
        match written {
            Written::NameTaken => rejected(code::NAME_TAKEN),
            Written::Unusable => rejected(code::INVALID_PATH),
            Written::Stale | Written::Done(_) => {
                // the share is not as the index says: read it
                self.state.activity.touch(&self.folder.id);
                OpResult::Stale { current }
            }
        }
    }

    async fn put(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        new: &NewContent,
        base: Option<&str>,
    ) -> AppResult<OpResult> {
        let Some(content) = self.uploaded(new) else {
            return Ok(OpResult::MissingContent);
        };
        let live = self.live_entry(conn, path).await?;
        let decision = self
            .decide(conn, path, &content, base, live.as_ref())
            .await?;
        Ok(match (decision, live) {
            (PutDecision::Unchanged, Some(entry)) => OpResult::Applied { entry },
            (PutDecision::Write, replaced) => {
                // what the change did not touch of the permissions stays as it is now
                let older = match (base, &replaced) {
                    (Some(base), Some(current)) if current.version != base => {
                        db::version_content(conn, &self.folder.id, path, base).await?
                    }
                    _ => None,
                };
                let current = replaced.as_ref().and_then(|e| e.content.as_ref());
                let content = as_current(content, older.as_ref(), current);
                match self.write_file(conn, path, &content).await? {
                    Written::Done(entry) => {
                        if let Some(old) = replaced
                            .as_ref()
                            .filter(|e| base != Some(e.version.as_str()))
                        {
                            db::mark_lost(conn, &self.folder.id, path, &old.version).await?;
                        }
                        OpResult::Applied { entry }
                    }
                    other => self.refused(&other, replaced),
                }
            }
            (PutDecision::KeepAsConflict, Some(current)) => {
                let mut tx = db::write(conn).await?;
                let conflict_id =
                    db::add_conflict(&mut tx, &self.folder.id, path, &content, &self.log.by)
                        .await?;
                tx.commit().await?;
                OpResult::Conflict {
                    current,
                    conflict_id,
                }
            }
            (PutDecision::KeepInHistory, Some(current)) => {
                db::keep_version(conn, &self.folder.id, path, &content, &self.log.by).await?;
                OpResult::Superseded { current }
            }
            (PutDecision::Merge, Some(current)) => {
                self.merge(conn, path, &content, base, current).await?
            }
            (_, current) => OpResult::Stale { current },
        })
    }

    /// Both sides changed a list of lines: the file gets the lines of both, without those which either removed. What
    /// was sent stays a version, on which the device's later changes are based.
    async fn merge(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        sent: &Content,
        base: Option<&str>,
        current: Entry,
    ) -> AppResult<OpResult> {
        // Without a base, as where a device joins, or with one the history has not any more: the lines of both.
        let before = match base {
            Some(base) => db::version_content(conn, &self.folder.id, path, base).await?,
            None => None,
        };
        let Some(theirs) = current.content.clone() else {
            return Ok(OpResult::Stale {
                current: Some(current),
            });
        };
        let older = before
            .clone()
            .filter(|_| base != Some(current.version.as_str()));
        let before = match &before {
            Some(before) => self.object(&before.hash)?,
            None => Vec::new(),
        };
        let merged = lines::three_way(
            &before,
            &self.object(&theirs.hash)?,
            &self.object(&sent.hash)?,
        );
        let sync_dir = self.held.sync_dir();
        let kept = db::sent_version(conn, &self.folder.id, path, sent, &self.log.by).await?;
        let found = hash::hash_bytes(&merged);
        if found == theirs.hash {
            return Ok(OpResult::Merged { current, kept });
        }
        let temporary = objects::temporary(&sync_dir).join(db::new_id());
        let stored = fs::File::create_new(&temporary)
            .and_then(|mut to| to.write_all(&merged).and_then(|()| to.sync_all()))
            .and_then(|()| objects::adopt(&sync_dir, &temporary, &found));
        if let Err(e) = stored {
            let _ = fs::remove_file(&temporary);
            return Err(error::io(e));
        }
        let content = Content {
            hash: found,
            size: merged.len() as u64,
            executable: sent.executable,
            mode: sent.mode,
            modified_ms: db::now_ms(),
            edited_ms: theirs.edited_ms.max(sent.edited_ms),
        };
        let content = as_current(content, older.as_ref(), Some(&theirs));
        Ok(match self.write_file(conn, path, &content).await? {
            Written::Done(current) => OpResult::Merged { current, kept },
            other => self.refused(&other, Some(current)),
        })
    }

    /// What becomes of a content sent for `path`, where `live` is now.
    async fn decide(
        &self,
        conn: &mut SqliteConnection,
        path: &str,
        content: &Content,
        base: Option<&str>,
        live: Option<&Entry>,
    ) -> AppResult<PutDecision> {
        let based_on = match base {
            Some(base) => db::version_content(conn, &self.folder.id, path, base).await?,
            None => None,
        };
        let incoming = rules::Incoming {
            path,
            hash: &content.hash,
            executable: content.executable,
            mode: content.mode,
            base,
            base_hash: based_on.as_ref().map(|c| c.hash.as_str()),
            edited_ms: content.edited_ms,
            merge: self.state.config.app_settings && app_settings::is_merged(path),
        };
        Ok(rules::decide_put(
            self.folder.settings.conflict,
            &incoming,
            live.map(current),
        ))
    }

    async fn mkdir(&mut self, conn: &mut SqliteConnection, path: &str) -> AppResult<OpResult> {
        let live = self.live_entry(conn, path).await?;
        match rules::decide_mkdir(live.as_ref().map(current)) {
            MkdirDecision::Unchanged => {
                return Ok(match live {
                    Some(entry) => OpResult::Applied { entry },
                    None => OpResult::Stale { current: None },
                });
            }
            MkdirDecision::Stale => return Ok(OpResult::Stale { current: live }),
            MkdirDecision::Create => {}
        }
        if db::file_above(conn, &self.folder.id, path).await? {
            return Ok(OpResult::Stale { current: live });
        }
        let root = self.root()?;
        if let Some(clash) = self.share_clash(&root, path)? {
            return Ok(self.refused(&clash, live));
        }
        match share::look(&root, path).map_err(error::io)? {
            Disk::Missing => share::make_dirs(&root, path).map_err(error::io)?,
            Disk::Dir => {}
            Disk::Other => return Ok(rejected(code::INVALID_PATH)),
            Disk::File | Disk::Blocked => return Ok(self.refused(&Written::Stale, live)),
        }
        let mut tx = db::write(conn).await?;
        db::make_parents(&mut tx, &self.folder.id, path, &mut self.log).await?;
        let entry = db::record(
            &mut tx,
            &self.folder.id,
            path,
            EntryKind::Dir,
            None,
            &mut self.log,
            None,
        )
        .await?;
        for dir in names::ancestors(path).chain([path]) {
            db::forget_kept(&mut tx, &self.folder.id, dir).await?;
        }
        tx.commit().await?;
        Ok(OpResult::Applied { entry })
    }

    async fn delete(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        base: &str,
    ) -> AppResult<OpResult> {
        let row = db::entry(conn, &self.folder.id, path)
            .await?
            .map(|i| i.entry);
        let live = row.clone().filter(Entry::is_live);
        let has_children = db::has_children(conn, &self.folder.id, path).await?;
        match rules::decide_delete(base, live.as_ref().map(current), has_children) {
            DeleteDecision::Unchanged => {
                let entry = row.unwrap_or_else(|| Entry {
                    path: path.to_owned(),
                    kind: EntryKind::Deleted,
                    content: None,
                    version: String::new(),
                    seq: 0,
                    at_ms: db::now_ms(),
                    author: self.log.by.clone(),
                });
                return Ok(OpResult::Applied { entry });
            }
            DeleteDecision::Stale => return Ok(OpResult::Stale { current: live }),
            DeleteDecision::Delete => {}
        }
        let Some(current) = live else {
            return Ok(OpResult::Stale { current: None });
        };
        let mut leftovers = false;
        if let Some(content) = &current.content
            && current.kind == EntryKind::File
        {
            match self.take(conn, path, &content.hash).await? {
                Taken::Moved | Taken::Gone => {}
                Taken::Changed => return Ok(self.refused(&Written::Stale, Some(current))),
                Taken::Unusable => return Ok(rejected(code::INVALID_PATH)),
            }
        } else {
            let root = self.root()?;
            let kept = db::kept(conn, &self.folder.id).await?;
            match share::remove_folder(&root, path, &self.excludes, &kept).map_err(error::io)? {
                Removal::Removed | Removal::Gone => {}
                Removal::Leftovers => leftovers = true,
                Removal::Changed => return Ok(self.refused(&Written::Stale, Some(current))),
                Removal::Unusable => return Ok(rejected(code::INVALID_PATH)),
            }
        }
        let mut tx = db::write(conn).await?;
        let entry = db::record(
            &mut tx,
            &self.folder.id,
            path,
            EntryKind::Deleted,
            None,
            &mut self.log,
            None,
        )
        .await?;
        if leftovers {
            db::keep_folder(&mut tx, &self.folder.id, path).await?;
        } else {
            db::forget_kept(&mut tx, &self.folder.id, path).await?;
        }
        tx.commit().await?;
        Ok(OpResult::Applied { entry })
    }

    async fn apply(&mut self, conn: &mut SqliteConnection, op: &Op) -> AppResult<OpResult> {
        let path = op.path();
        if names::check_path(path).is_err() {
            return Ok(rejected(code::INVALID_PATH));
        }
        if self
            .excludes
            .is_excluded(path, matches!(op, Op::Mkdir { .. }))
        {
            return Ok(rejected(code::EXCLUDED));
        }
        if matches!(op, Op::Put { .. } | Op::Mkdir { .. })
            && self.live_entry(conn, path).await?.is_none()
            && db::clashes(conn, &self.folder.id, path).await?
        {
            return Ok(rejected(code::NAME_TAKEN));
        }
        // A list of words which is empty, broken or half written would take every word from the other devices.
        if let Op::Put { content, .. } | Op::Archive { content, .. } = op
            && self.state.config.app_settings
            && app_settings::is_merged(path)
            && self.uploaded(content).is_some()
            && !app_settings::is_word_list(&self.object(&content.hash)?)
        {
            return Ok(rejected(code::BAD_REQUEST));
        }
        match op {
            Op::Put { content, base, .. } => self.put(conn, path, content, base.as_deref()).await,
            Op::Mkdir { .. } => self.mkdir(conn, path).await,
            Op::Delete { base, .. } => self.delete(conn, path, base).await,
            Op::Archive { content, .. } => {
                let Some(content) = self.uploaded(content) else {
                    return Ok(OpResult::MissingContent);
                };
                db::keep_version(conn, &self.folder.id, path, &content, &self.log.by).await?;
                Ok(OpResult::Archived)
            }
        }
    }

    /// The numbers of the change these operations make, if it waits for a person.
    async fn mass_change(
        &self,
        conn: &mut SqliteConnection,
        ops: &[Op],
    ) -> AppResult<Option<MassCounts>> {
        let live = db::live(conn, &self.folder.id).await?;
        let file = |path: &str| live.get(path).filter(|i| i.entry.kind == EntryKind::File);
        // only what the folder synchronises: what it leaves out is not sent and not deleted, so it
        // would keep a folder which is emptied from looking empty
        let left_out = |path: &str, dir| self.excludes.is_excluded(path, dir);
        let total = live
            .values()
            .filter(|i| i.entry.kind == EntryKind::File && !left_out(&i.entry.path, false))
            .count() as u64;
        let (mut deleted, mut added, mut changed) = (Vec::new(), Vec::new(), 0);
        for op in ops {
            // refused below
            if left_out(op.path(), matches!(op, Op::Mkdir { .. })) {
                continue;
            }
            match (op, file(op.path())) {
                (Op::Delete { base, .. }, Some(known)) if known.entry.version == *base => {
                    deleted.extend(known.file_hash());
                }
                // also one which would replace it without being based on it ("latest")
                (Op::Put { content, base, .. }, Some(known))
                    if known.file_hash() != Some(content.hash.as_str()) =>
                {
                    let content = content_of(content);
                    let decision = self
                        .decide(
                            conn,
                            op.path(),
                            &content,
                            base.as_deref(),
                            Some(&known.entry),
                        )
                        .await?;
                    changed +=
                        u64::from(matches!(decision, PutDecision::Write | PutDecision::Merge));
                }
                (Op::Put { content, .. }, None) => added.push(content.hash.as_str()),
                _ => {}
            }
        }
        Ok(scan::mass(deleted, added, changed, total))
    }

    async fn check_space(&self, conn: &mut SqliteConnection, ops: &[Op]) -> AppResult<()> {
        let total = ops.iter().fold(0u64, |sum, op| match op {
            Op::Put { content, .. } => sum.saturating_add(content.size),
            _ => sum,
        });
        if self.check_room(total).is_ok() {
            return Ok(());
        }
        // What only changes the permissions of a file writes nothing.
        let live = db::live(conn, &self.folder.id).await?;
        let wanted = ops.iter().fold(0u64, |sum, op| match op {
            Op::Put { path, content, .. }
                if live.get(path).and_then(Indexed::file_hash) != Some(content.hash.as_str()) =>
            {
                sum.saturating_add(content.size)
            }
            _ => sum,
        });
        self.check_room(wanted)
    }

    /// Refuses when `wanted` bytes would leave too little room on the share.
    fn check_room(&self, wanted: u64) -> AppResult<()> {
        if wanted > 0
            && self
                .held
                .free_space()
                .map_err(error::io)?
                .saturating_sub(wanted)
                < self.state.config.min_free_bytes
        {
            return Err(error::insufficient_storage());
        }
        Ok(())
    }

    async fn must_write(
        &mut self,
        conn: &mut SqliteConnection,
        path: &str,
        content: &Content,
    ) -> AppResult<Entry> {
        match self.write_file(conn, path, content).await? {
            Written::Done(entry) => Ok(entry),
            Written::NameTaken => Err(error::name_taken()),
            _ => {
                self.state.activity.touch(&self.folder.id);
                Err(error::stale())
            }
        }
    }

    /// A free name beside a conflict's file for its content.
    async fn copy_name(
        &mut self,
        conn: &mut SqliteConnection,
        conflict: &Conflict,
    ) -> AppResult<String> {
        let parent = names::parent(&conflict.path);
        let name = names::file_name(&conflict.path);
        // no device: it was written to the share itself
        let label = match conflict.author.device.as_str() {
            "" => "共有",
            device => device,
        };
        let stamp = stamp(conflict.at_ms);
        let root = self.root()?;
        for n in 1..=100 {
            let copy = names::join(parent, &names::conflict_name(name, label, &stamp, n));
            let taken = self.live_entry(conn, &copy).await?.is_some()
                || db::clashes(conn, &self.folder.id, &copy).await?
                || !matches!(share::look(&root, &copy), Ok(Disk::Missing));
            if !taken {
                return Ok(copy);
            }
        }
        Err(error::stale())
    }

    /// One thing of the taking back of entries. False: it could not be done now.
    async fn take_back(&mut self, conn: &mut SqliteConnection, step: Step) -> AppResult<bool> {
        let done = match step {
            Step::RemoveFile(current) => {
                let live = self.live_entry(conn, &current.path).await?;
                if live.is_none_or(|e| e.version != current.version) {
                    return Ok(false);
                }
                let removed = self.delete(conn, &current.path, &current.version).await?;
                matches!(removed, OpResult::Applied { .. })
            }
            // one which holds something stays
            Step::RemoveDir(current) => {
                if !db::has_children(conn, &self.folder.id, &current.path).await? {
                    self.delete(conn, &current.path, &current.version).await?;
                }
                true
            }
            Step::MakeDir(path) => {
                let taken = self.live_entry(conn, &path).await?.is_none()
                    && db::clashes(conn, &self.folder.id, &path).await?;
                !taken && matches!(self.mkdir(conn, &path).await?, OpResult::Applied { .. })
            }
            Step::Write(path, content) => {
                match self.write_file(conn, &path, &content).await? {
                    Written::Done(_) => true,
                    Written::Stale => {
                        // the share is not as the index says: read it
                        self.state.activity.touch(&self.folder.id);
                        false
                    }
                    Written::NameTaken | Written::Unusable => false,
                }
            }
        };
        Ok(done)
    }
}

fn names_in(dir: &Path) -> io::Result<HashMap<String, String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e),
    };
    let mut found = HashMap::new();
    for entry in entries {
        if let Ok(name) = entry?.file_name().into_string() {
            found.insert(names::name_key(&name), name);
        }
    }
    Ok(found)
}

/// The content a device sends, received now.
fn content_of(new: &NewContent) -> Content {
    Content {
        hash: new.hash.clone(),
        size: new.size,
        executable: new.executable,
        mode: new.mode.map(rules::synced_mode),
        modified_ms: new.modified_ms,
        edited_ms: new
            .edit_age_ms
            .map(|age| db::now_ms().saturating_sub(i64::try_from(age).unwrap_or(i64::MAX))),
    }
}

fn permissions(content: &Content) -> rules::Permissions {
    rules::Permissions {
        executable: content.executable,
        mode: content.mode,
    }
}

/// A content which becomes current over `current`, where `base` is what it was based on if that
/// is older.
fn as_current(mut content: Content, base: Option<&Content>, current: Option<&Content>) -> Content {
    let after = rules::written(
        permissions(&content),
        base.map(permissions),
        current.map(permissions),
    );
    content.executable = after.executable;
    content.mode = after.mode;
    // the permissions alone: the content was not edited
    if let Some(current) = current.filter(|c| c.hash == content.hash) {
        content.edited_ms = current.edited_ms;
    }
    content
}

fn current(entry: &Entry) -> Current<'_> {
    match &entry.content {
        Some(c) if entry.kind == EntryKind::File => Current::File {
            version: &entry.version,
            hash: &c.hash,
            executable: c.executable,
            mode: c.mode,
            edited_ms: c.edited_ms,
        },
        _ => Current::Dir {
            version: &entry.version,
        },
    }
}

fn rejected(why: &str) -> OpResult {
    let message = match why {
        code::INVALID_PATH => "このパスは使えません",
        code::NAME_TAKEN => "大文字と小文字のみ違う名前があります",
        code::EXCLUDED => "除外されています",
        _ => "反映できません",
    };
    OpResult::Rejected {
        code: why.to_owned(),
        message: message.to_owned(),
    }
}

/// "MM-DD HH.MM" in the server's time zone, for the name of a copy.
fn stamp(at_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(at_ms)
        .map(|at| {
            at.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%m-%d %H.%M")
                .to_string()
        })
        .unwrap_or_else(|_| at_ms.to_string())
}

/// Why one operation could not be applied, for an error which leaves the other operations of a
/// commit possible.
fn failure(refused: &AppError) -> Option<Failure> {
    match refused.status {
        StatusCode::INSUFFICIENT_STORAGE => Some(Failure::NoSpace),
        StatusCode::INTERNAL_SERVER_ERROR if refused.code == error::PERMISSION => {
            Some(Failure::Permission)
        }
        StatusCode::INTERNAL_SERVER_ERROR => Some(Failure::Other),
        _ => None,
    }
}

/// Applies the operations in their order, each by itself and recorded at once. `sender`: the
/// device which asks (it is not told about its own change).
pub(crate) async fn commit(
    state: &State,
    id: &str,
    login: String,
    sender: Option<String>,
    request: CommitRequest,
) -> AppResult<CommitResponse> {
    let mut changing = Changing::open(state, id).await?;
    let mut conn = state.pool.acquire().await?;
    changing.check_space(&mut conn, &request.ops).await?;
    if !request.allow_mass_change
        && let Some(counts) = changing.mass_change(&mut conn, &request.ops).await?
    {
        return Ok(CommitResponse {
            results: Vec::new(),
            refused: Some(counts),
            head: db::head(&mut conn, id).await?,
        });
    }
    let by = Author {
        device: request.device.clone(),
        device_id: sender.clone().unwrap_or_default(),
        user: login,
        via: Via::Device,
    };
    changing.log = Log::new(ChangeKind::Sync, sender.as_deref(), by);
    let before = db::head(&mut conn, id).await?;
    let mut results = Vec::with_capacity(request.ops.len());
    let mut conflicted = false;
    let mut failed = None;
    for op in &request.ops {
        let _share = state.config.share.lock.clone().lock_owned().await;
        match changing.apply(&mut conn, op).await {
            Ok(result) => {
                conflicted |= matches!(result, OpResult::Conflict { .. });
                results.push(result);
            }
            Err(e) => match failure(&e) {
                Some(reason) => results.push(OpResult::Failed {
                    reason,
                    message: e.message,
                }),
                None => {
                    failed = Some(e);
                    break;
                }
            },
        }
    }
    let head = db::head(&mut conn, id).await?;
    drop(conn);
    if head != before || conflicted {
        state.notify(id, sender.as_deref()).await;
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(CommitResponse {
            results,
            refused: None,
            head,
        }),
    }
}

/// A person chose what becomes of a conflict.
pub(crate) async fn resolve(
    state: &State,
    id: &str,
    conflict_id: &str,
    request: ResolveRequest,
    by: Author,
    sender: Option<String>,
) -> AppResult<()> {
    let mut changing = Changing::open(state, id).await?;
    let mut conn = state.pool.acquire().await?;
    let share = state.config.share.lock.clone().lock_owned().await;
    let mut chosen = db::conflict(&mut conn, id, conflict_id)
        .await?
        .ok_or_else(error::not_found)?;
    // for the name of a copy
    Names::load(state).await.author(&mut chosen.author);
    let current = changing.live_entry(&mut conn, &chosen.path).await?;
    if current.as_ref().map(|e| &e.version) != request.current_version.as_ref() {
        return Err(error::stale());
    }
    changing.log = Log::new(ChangeKind::Resolve, sender.as_deref(), by);
    match request.choice {
        Choice::Current => {}
        Choice::Conflict => {
            changing
                .must_write(&mut conn, &chosen.path, &chosen.content)
                .await?;
            if let Some(old) = &current {
                db::mark_lost(&mut conn, id, &chosen.path, &old.version).await?;
            }
        }
        Choice::Both => {
            // no name in a folder which is now spelled otherwise can be used
            if let Some(parent) = names::parent(&chosen.path)
                && db::clashes(&mut conn, id, parent).await?
            {
                return Err(error::name_taken());
            }
            let copy = changing.copy_name(&mut conn, &chosen).await?;
            // a copy of an app's settings is not one of the files synchronised: no device would get it
            if state.config.app_settings && changing.excludes.is_excluded(&copy, false) {
                return Err(error::bad_request("除外されています"));
            }
            changing
                .must_write(&mut conn, &copy, &chosen.content)
                .await?;
        }
    }
    db::remove_conflict(&mut conn, conflict_id).await?;
    drop((share, conn));
    state.notify(id, sender.as_deref()).await;
    Ok(())
}

/// Makes an earlier version of a path current.
pub(crate) async fn restore(
    state: &State,
    id: &str,
    request: RestoreRequest,
    by: Author,
    sender: Option<String>,
) -> AppResult<Entry> {
    if names::check_path(&request.path).is_err() {
        return Err(error::bad_request("このパスは使えません"));
    }
    let mut changing = Changing::open(state, id).await?;
    let mut conn = state.pool.acquire().await?;
    let share = state.config.share.lock.clone().lock_owned().await;
    let current = changing.live_entry(&mut conn, &request.path).await?;
    if current.as_ref().map(|e| &e.version) != request.current_version.as_ref() {
        return Err(error::stale());
    }
    let content = db::version_content(&mut conn, id, &request.path, &request.version)
        .await?
        .ok_or_else(error::not_found)?;
    changing.log = Log::new(ChangeKind::Version, sender.as_deref(), by);
    let entry = changing
        .must_write(&mut conn, &request.path, &content)
        .await?;
    drop((share, conn));
    state.notify(id, sender.as_deref()).await;
    Ok(entry)
}

/// Takes an entry of the history back, or one file of it, or puts the folder back to right after
/// it. What this does is an entry of its own. After a stop half way, the same request does the
/// rest.
pub(crate) async fn revert(
    state: &State,
    id: &str,
    change: &str,
    request: RevertRequest,
    by: Author,
    sender: Option<String>,
) -> AppResult<RevertResponse> {
    if request.mode == RevertMode::File && request.path.is_none() {
        return Err(error::bad_request("ファイルの指定がありません"));
    }
    let mut changing = Changing::open(state, id).await?;
    let mut conn = state.pool.acquire().await?;
    let entry = history::record(&mut conn, id, change)
        .await?
        .ok_or_else(error::not_found)?;
    if entry.gap_after && request.mode == RevertMode::Point {
        return Err(error::bad_request("この時点には戻せません"));
    }
    let items = match request.mode {
        RevertMode::Point => history::items_after(&mut conn, id, entry.n).await?,
        RevertMode::Undo | RevertMode::File => history::items(&mut conn, entry.n).await?,
    };
    let current: BTreeMap<String, Entry> = db::live(&mut conn, id)
        .await?
        .into_iter()
        .map(|(path, indexed)| (path, indexed.entry))
        .collect();
    let plan = past::plan(
        request.mode,
        request.path.as_deref(),
        &items,
        &current,
        &changing.excludes,
    );
    let mut response = RevertResponse {
        reverted: plan.reverted,
        skipped: plan.skipped,
        failed: 0,
        removed: plan.removed,
        later: plan.later,
    };
    if request.preview {
        return Ok(response);
    }
    let wanted = plan.steps.iter().fold(0u64, |sum, step| match step {
        Step::Write(_, content) => sum.saturating_add(content.size),
        _ => sum,
    });
    changing.check_room(wanted)?;
    let kind = match request.mode {
        RevertMode::Undo => ChangeKind::Undo,
        RevertMode::Point => ChangeKind::Point,
        RevertMode::File => ChangeKind::File,
    };
    changing.log = Log::new(kind, sender.as_deref(), by).taking_back(entry.at_ms);
    let before = db::head(&mut conn, id).await?;
    let mut failed = None;
    for step in plan.steps {
        let _share = state.config.share.lock.clone().lock_owned().await;
        match changing.take_back(&mut conn, step).await {
            Ok(done) => response.failed += u64::from(!done),
            Err(e) if failure(&e).is_some() => response.failed += 1,
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    response.reverted = response.reverted.saturating_sub(response.failed);
    if request.mode == RevertMode::Undo && response.failed == 0 && failed.is_none() {
        history::set_reverted(&mut conn, entry.n).await?;
    }
    let head = db::head(&mut conn, id).await?;
    drop(conn);
    if head != before {
        state.notify(id, sender.as_deref()).await;
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(response),
    }
}
