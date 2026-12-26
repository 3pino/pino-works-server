//! Noticing what is written to the share: a watch on each sync folder, and a comparison of all of
//! them from time to time for what a watch misses (too many folders, the share mounted again).
//! Also the other things done from time to time.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{Event, EventKind, EventKindMask, RecursiveMode, Watcher};
use pinohub_sync_protocol::exclude::Excludes;
use server_kit::error::{AppError, AppResult};
use tokio::sync::mpsc;

use crate::scan::{self, Reconciled};
use crate::share::{self, PUBLIC};
use crate::{ASIDE_AGE, State, aside, db, error, lock, objects};

/// A file which was not closed after being written is read once it was still this long.
const OPEN_FOR: Duration = Duration::from_secs(10 * 60);
const TICK: Duration = Duration::from_secs(1);
/// How often the watched folders are looked over.
const WATCH_EVERY: Duration = Duration::from_secs(5);
const COMPARE_EVERY: Duration = Duration::from_secs(5 * 60);
const ASIDE_EVERY: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How many daily copies of the DB stay on the share.
const DAILY_COPIES: usize = 7;

#[derive(Default)]
struct Seen {
    /// Folder -> since when its share is to be read: when a path not yet among `paths` changed.
    changed: HashMap<String, Instant>,
    /// Folder -> the paths which changed since it was last read. One which keeps changing does
    /// not put the reading off again; it is left out of it while it is written.
    paths: HashMap<String, HashSet<String>>,
    /// (folder, path) written and not closed -> when last written.
    open: HashMap<(String, String), Instant>,
    /// A folder was registered: watch it now.
    rewatch: bool,
}

/// What the watch has seen.
#[derive(Default)]
pub(crate) struct Activity(Mutex<Seen>);

impl Activity {
    /// The folder's share is to be read.
    pub(crate) fn touch(&self, folder: &str) {
        lock(&self.0)
            .changed
            .insert(folder.to_owned(), Instant::now());
    }

    fn changed(&self, folder: &str, path: &str) {
        let mut seen = lock(&self.0);
        let paths = seen.paths.entry(folder.to_owned()).or_default();
        if paths.insert(path.to_owned()) {
            seen.changed.insert(folder.to_owned(), Instant::now());
        } else {
            seen.changed
                .entry(folder.to_owned())
                .or_insert_with(Instant::now);
        }
    }

    pub(crate) fn rewatch(&self) {
        lock(&self.0).rewatch = true;
    }

    fn take_rewatch(&self) -> bool {
        std::mem::take(&mut lock(&self.0).rewatch)
    }

    pub(crate) fn open_in(&self, folder: &str) -> HashSet<String> {
        lock(&self.0)
            .open
            .iter()
            .filter(|((f, _), at)| f == folder && at.elapsed() < OPEN_FOR)
            .map(|((_, path), _)| path.clone())
            .collect()
    }

    fn written(&self, folder: &str, path: &str) {
        lock(&self.0)
            .open
            .insert((folder.to_owned(), path.to_owned()), Instant::now());
    }

    fn closed(&self, folder: &str, path: &str) {
        lock(&self.0)
            .open
            .remove(&(folder.to_owned(), path.to_owned()));
    }

    /// The folders which changed and have been quiet for `quiet` since.
    fn take_quiet(&self, quiet: Duration) -> Vec<String> {
        let mut seen = lock(&self.0);
        seen.open.retain(|_, at| at.elapsed() < OPEN_FOR);
        let ready: Vec<String> = seen
            .changed
            .iter()
            .filter(|(_, at)| at.elapsed() >= quiet)
            .map(|(folder, _)| folder.clone())
            .collect();
        for folder in &ready {
            seen.changed.remove(folder);
            seen.paths.remove(folder);
        }
        ready
    }
}

/// A watched folder.
struct Root {
    path: PathBuf,
    /// Which directory is there.
    directory: u64,
    /// What is not synchronised: its changes are nothing to read.
    excludes: Excludes,
}

type Watched = HashMap<String, Root>;

pub(crate) fn spawn(state: Arc<State>) {
    tokio::spawn(run(state));
}

fn watcher(
    events: mpsc::UnboundedSender<notify::Result<Event>>,
) -> notify::Result<notify::RecommendedWatcher> {
    notify::RecommendedWatcher::new(
        move |event| {
            let _ = events.send(event);
        },
        notify::Config::default()
            .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE),
    )
}

async fn run(state: Arc<State>) {
    let (send, mut events) = mpsc::unbounded_channel();
    // the sender stays, so that the channel does not close without a watcher
    let mut watcher = match watcher(send.clone()) {
        Ok(watcher) => Some(watcher),
        Err(e) => {
            tracing::warn!("sync: changes of the share are only found from time to time: {e}");
            None
        }
    };
    let mut watched = Watched::new();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let start = Instant::now();
    let (mut watch_at, mut compare_at) = (start, start);
    let (mut aside_at, mut daily_at) = (start + ASIDE_EVERY, start + Duration::from_secs(60));
    loop {
        tokio::select! {
            Some(event) = events.recv() => {
                seen(&state.activity, &watched, event);
                continue;
            }
            _ = tick.tick() => {}
        }
        while let Ok(event) = events.try_recv() {
            seen(&state.activity, &watched, event);
        }
        let now = Instant::now();
        if state.activity.take_rewatch() || now >= watch_at {
            watch_at = now + WATCH_EVERY;
            if let Err(e) = watch_folders(&state, watcher.as_mut(), &mut watched).await {
                tracing::warn!("sync: cannot watch the share: {}", e.message);
            }
        }
        if now >= compare_at {
            compare_at = now + COMPARE_EVERY;
            match folder_ids(&state).await {
                Ok(ids) => ids.iter().for_each(|id| state.activity.touch(id)),
                Err(e) => tracing::warn!("sync: cannot list the folders: {}", e.message),
            }
        }
        for folder in state.activity.take_quiet(state.config.settle) {
            match scan::reconcile(&state, &folder).await {
                Ok(Reconciled::Done) => {}
                Ok(Reconciled::Again) => state.activity.touch(&folder),
                Err(e) => {
                    tracing::warn!("sync: cannot read a folder of the share: {}", e.message);
                }
            }
        }
        if now >= aside_at {
            aside_at = now + ASIDE_EVERY;
            if let Err(e) = aside::check(&state, ASIDE_AGE).await {
                tracing::warn!("sync: cannot look at the files kept aside: {}", e.message);
            }
        }
        if now >= daily_at {
            daily_at = now + DAY;
            if let Err(e) = daily(&state).await {
                tracing::warn!("sync: the daily work failed: {}", e.message);
            }
        }
    }
}

async fn folder_ids(state: &State) -> AppResult<Vec<String>> {
    let mut conn = state.pool.acquire().await?;
    Ok(db::folders(&mut conn)
        .await?
        .into_iter()
        .map(|f| f.id)
        .collect())
}

fn directory(path: &Path) -> Option<u64> {
    let meta = fs::symlink_metadata(path).ok().filter(|m| m.is_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.ino() ^ meta.dev().rotate_left(48))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some(0)
    }
}

async fn watch_folders(
    state: &State,
    watcher: Option<&mut notify::RecommendedWatcher>,
    watched: &mut Watched,
) -> AppResult<()> {
    let Some(watcher) = watcher else {
        return Ok(());
    };
    let folders = db::folders(&mut *state.pool.acquire().await?).await?;
    let public = state.config.share.root.join(PUBLIC);
    let mut wanted = Watched::new();
    if state.config.share.hold().is_some() {
        for folder in folders {
            let path = share::join(&public, &folder.path);
            // checked when the folder was registered or changed
            let Ok(excludes) = Excludes::new(&folder.settings.excludes) else {
                continue;
            };
            if let Some(directory) = directory(&path) {
                let root = Root {
                    path,
                    directory,
                    excludes,
                };
                wanted.insert(folder.id, root);
            }
        }
    }
    watched.retain(|id, old| {
        let keep = wanted
            .get(id)
            .is_some_and(|new| new.path == old.path && new.directory == old.directory);
        if !keep {
            // gone already, when the directory was removed
            let _ = watcher.unwatch(&old.path);
            state.activity.touch(id);
        }
        keep
    });
    for (id, new) in wanted {
        if let Some(old) = watched.get_mut(&id) {
            old.excludes = new.excludes;
            continue;
        }
        if let Err(e) = watcher.watch(&new.path, RecursiveMode::Recursive) {
            // tried again the next time; the comparisons go on meanwhile
            tracing::warn!("sync: a folder of the share is not watched: {e}");
            continue;
        }
        state.activity.touch(&id);
        watched.insert(id, new);
    }
    Ok(())
}

/// Takes one event of the watch.
fn seen(activity: &Activity, watched: &Watched, event: notify::Result<Event>) {
    let event = match event {
        Ok(event) => event,
        Err(e) => {
            tracing::warn!("sync: watching the share failed: {e}");
            return;
        }
    };
    if event.need_rescan() {
        watched.keys().for_each(|id| activity.touch(id));
        return;
    }
    if matches!(event.kind, EventKind::Access(kind) if kind != AccessKind::Close(AccessMode::Write))
    {
        return;
    }
    for path in &event.paths {
        for (folder, root) in watched {
            let Ok(relative) = path.strip_prefix(&root.path) else {
                continue;
            };
            let parts: Vec<String> = relative
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            // the server's own temporary files
            if parts.iter().any(|p| share::is_temp(p)) {
                continue;
            }
            let relative = parts.join("/");
            let is_dir = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
            if !relative.is_empty() && root.excludes.is_excluded(&relative, is_dir) {
                continue;
            }
            match event.kind {
                EventKind::Modify(ModifyKind::Data(_)) => activity.written(folder, &relative),
                EventKind::Access(_)
                | EventKind::Remove(_)
                | EventKind::Modify(ModifyKind::Name(_)) => activity.closed(folder, &relative),
                _ => {}
            }
            activity.changed(folder, &relative);
        }
    }
}

/// Removes files left by receiving or copying which did not finish, and copies the DB to the share.
async fn daily(state: &State) -> AppResult<()> {
    let Some(held) = state.config.share.hold() else {
        return Ok(());
    };
    let sync_dir = held.sync_dir();
    objects::prepare(&sync_dir).map_err(error::io)?;
    for dir in [objects::uploads(&sync_dir), objects::temporary(&sync_dir)] {
        for entry in fs::read_dir(&dir).map_err(error::io)?.flatten() {
            let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > DAY)
            });
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let copies = objects::databases(&sync_dir);
    // one a day, however often the server is started: the copies reach a week back
    let target = copies.join(format!(
        "sync-{}.db",
        jiff::Zoned::now().strftime("%Y-%m-%d")
    ));
    if !target.exists() {
        // named only when whole
        let part = target.with_extension("part");
        let _ = fs::remove_file(&part);
        sqlx::query("VACUUM INTO ?")
            .bind(part.to_string_lossy().into_owned())
            .execute(&state.pool)
            .await
            .map_err(AppError::from)?;
        fs::rename(&part, &target).map_err(error::io)?;
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&copies)
        .map_err(error::io)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "db"))
        .collect();
    files.sort();
    while files.len() > DAILY_COPIES {
        fs::remove_file(files.remove(0)).map_err(error::io)?;
    }
    Ok(())
}
