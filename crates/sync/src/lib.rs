//! Pinohub Sync, the server side (`/pinohub/api/sync`): folders in the share's `public/` which the
//! devices keep the same. Their files stay ordinary files of the share (SMB and the other apps see
//! them); this crate keeps the index, the earlier versions and the conflicts. The API and the
//! server's duties are in pinohub's `development/sync.md`; the decisions are those of
//! `pinohub_sync_protocol::rules`.
//!
//! The one rule of everything here: a file of the share is replaced or removed only when the server
//! has what it holds. A change which the server cannot make safely is answered as `stale`, and the
//! share is read again.
//!
//! 「アプリの設定」 is served the same way for each user, apart from the share ([`private`]).

mod aside;
mod commit;
mod db;
mod devices;
mod error;
mod folders;
mod history;
mod journal;
mod naming;
mod objects;
mod private;
mod routes;
mod scan;
mod share;
mod undo;
mod watch;

#[cfg(feature = "test-support")]
pub mod testing;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Router;
use pinohub_server::Pinohub;
use pinohub_sync_protocol::api::{Notice, PUSH_APP, PUSH_TTL_SECONDS};
use pinohub_sync_protocol::exclude::{ExcludeError, Excludes};
use pinohub_sync_protocol::{FolderSettings, MassCounts};
use server_kit::error::{AppError, AppResult};
use server_kit::origin::OriginCheckMode;
use sqlx::SqlitePool;

pub use share::{PUBLIC, Share};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Less free space than this on the share: no more content is taken.
pub const MIN_FREE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// How long a file written to the share has to be still before it is read.
pub const SETTLE: Duration = Duration::from_secs(5);
/// The most entries of one page of changes.
pub const CHANGES_PAGE: usize = 5_000;
/// The most versions of one page of a path's history.
pub const VERSIONS_PAGE: usize = 100;
/// The most entries of one page of a folder's history.
pub const HISTORY_PAGE: usize = 50;
/// The most files of one page of an entry of the history.
pub const FILES_PAGE: usize = 500;
/// How long after a change the file it took off the share is looked at.
const ASIDE_AGE: Duration = Duration::from_secs(10 * 60);
/// A device which has not asked for a folder's changes for this long is no longer told.
const WATCHER_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// How many copies of the DB are kept in the data directory (before an update).
const KEEP_BACKUPS: usize = 5;

#[derive(Clone)]
pub struct Config {
    /// `<PINO_DATA_DIR>/pinohub`: the database `sync.db`, and `private/` for 「アプリの設定」.
    pub data_dir: PathBuf,
    pub share: Share,
    pub min_free_bytes: u64,
    pub settle: Duration,
    /// Watch the share and compare it with the index from time to time. Off only in tests, which
    /// ask for it ([`SyncServer::reconcile`]).
    pub watch: bool,
    pub changes_page: usize,
    pub versions_page: usize,
    pub history_page: usize,
    pub files_page: usize,
    pub origin_check: OriginCheckMode,
    /// The server of one user's 「アプリの設定」 ([`private`]).
    app_settings: bool,
}

impl Config {
    pub fn new(data_dir: PathBuf, share: Share) -> Self {
        Self {
            data_dir,
            share,
            min_free_bytes: MIN_FREE_BYTES,
            settle: SETTLE,
            watch: true,
            changes_page: CHANGES_PAGE,
            versions_page: VERSIONS_PAGE,
            history_page: HISTORY_PAGE,
            files_page: FILES_PAGE,
            origin_check: OriginCheckMode::Enforce,
            app_settings: false,
        }
    }
}

/// A change of the share which waits for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub counts: MassCounts,
    /// Names exactly the change which was shown.
    pub token: String,
}

pub(crate) struct State {
    pub config: Config,
    pub pool: SqlitePool,
    pub pinohub: Pinohub,
    /// One change of a sync folder at a time (a commit, a reading of the share, ...).
    folder_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// One registration or removal of a folder at a time.
    pub registry: tokio::sync::Mutex<()>,
    /// Folder id -> the new files of its share which are being written, and since when.
    pub arriving: Mutex<HashMap<String, HashMap<String, Instant>>>,
    /// Folder id -> the change of its share which waits.
    pub waiting: Mutex<HashMap<String, Waiting>>,
    /// Folders whose share is not read yet since the start.
    unread: Mutex<HashSet<String>>,
    pub activity: watch::Activity,
}

/// Runs file work away from the async threads.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> AppResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(AppError::internal)
}

/// A mutex of plain data: what a panic left behind is still whole.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    /// What a folder does not synchronise: what its list says. 「アプリの設定」 has no list: everything
    /// but what is fixed for it.
    pub(crate) fn excludes(&self, settings: &FolderSettings) -> Result<Excludes, ExcludeError> {
        if self.config.app_settings {
            Ok(Excludes::app_settings::<&str>(&[]))
        } else {
            Excludes::of(settings)
        }
    }

    pub(crate) async fn lock_folder(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let folder = lock(&self.folder_locks)
            .entry(id.to_owned())
            .or_default()
            .clone();
        folder.lock_owned().await
    }

    /// Waits until the folder's share has been read since the start: after an older copy of the
    /// DB was put back, the devices get what is on the share, not the older state.
    pub(crate) async fn read_since_start(&self, id: &str) {
        if lock(&self.unread).contains(id) {
            drop(self.lock_folder(id).await);
        }
    }

    /// After a change from a device: what waits for a person is read again, as the change may be
    /// part of it.
    pub(crate) async fn after_change(&self, id: &str) {
        if !lock(&self.waiting).contains_key(id) {
            return;
        }
        if let Err(e) = scan::reconcile(self, id).await {
            tracing::warn!("sync: cannot read a folder of the share: {}", e.message);
        }
    }

    /// Tells the devices which read the folder that it changed, except `sender`. A push which
    /// does not arrive does no harm: the devices also ask from time to time.
    pub(crate) async fn notify(&self, folder: &str, sender: Option<&str>) {
        let watchers = async {
            let mut conn = self.pool.acquire().await?;
            let since = db::now_ms().saturating_sub(WATCHER_AGE.as_millis() as i64);
            db::watchers(&mut conn, folder, since).await
        };
        let watchers = match watchers.await {
            Ok(watchers) => watchers,
            Err(e) => {
                tracing::warn!("sync: cannot list the devices to tell: {e}");
                return;
            }
        };
        let data = serde_json::json!(Notice::Sync {
            folder: folder.to_owned()
        });
        let ttl = Duration::from_secs(PUSH_TTL_SECONDS);
        for (device, login) in watchers {
            if sender == Some(device.as_str()) {
                continue;
            }
            if let Err(e) = self
                .pinohub
                .send_to_device(&login, &device, PUSH_APP, &data, ttl)
                .await
            {
                tracing::warn!("sync: cannot tell a device: {e}");
            }
        }
    }
}

/// What the host keeps.
#[derive(Clone)]
pub struct SyncServer(Arc<State>, Arc<private::Users>);

impl SyncServer {
    /// Reads the changes of a folder's share into the index now.
    pub async fn reconcile(&self, folder: &str) -> Result<(), String> {
        scan::reconcile(&self.0, folder)
            .await
            .map(|_| ())
            .map_err(|e| e.message)
    }

    /// Looks at the files which changes took off the share at least `older_than` ago, keeps what
    /// the index does not know, and drops them.
    pub async fn check_asides(&self, older_than: Duration) -> Result<(), String> {
        aside::check(&self.0, older_than)
            .await
            .map_err(|e| e.message)
    }

    /// Copies the DB into `<data>/pinohub/backup/` (before an update), and each user's of
    /// 「アプリの設定」 beside it. Returns the copy of the share's.
    pub async fn backup(&self) -> Result<PathBuf, String> {
        for user in self.1.states().await {
            if let Err(e) = copy_db(&user).await {
                tracing::warn!("sync: cannot copy the DB of a user's app settings: {e}");
            }
        }
        copy_db(&self.0).await
    }
}

async fn copy_db(state: &State) -> Result<PathBuf, String> {
    let dir = state.config.data_dir.join("backup");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create the backup directory: {e}"))?;
    let path = dir.join(format!("sync-{}.db", db::now_ms()));
    sqlx::query("VACUUM INTO ?")
        .bind(path.to_string_lossy().into_owned())
        .execute(&state.pool)
        .await
        .map_err(|e| format!("cannot copy the DB: {e}"))?;
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("sync-") && n.ends_with(".db"))
        })
        .collect();
    files.sort();
    while files.len() > KEEP_BACKUPS {
        let _ = std::fs::remove_file(files.remove(0));
    }
    Ok(path)
}

/// Reads every folder's share once, without holding up the server's start: each folder stays
/// locked until it is read.
async fn read_at_start(state: &Arc<State>) -> Result<(), sqlx::Error> {
    let folders = db::folders(&mut *state.pool.acquire().await?).await?;
    for folder in folders {
        let guard = state.lock_folder(&folder.id).await;
        lock(&state.unread).insert(folder.id.clone());
        let state = state.clone();
        tokio::spawn(async move {
            let _folder = guard;
            if let Err(e) = scan::reconcile_locked(&state, &folder.id).await {
                tracing::warn!("sync: cannot read a folder of the share: {}", e.message);
            }
            lock(&state.unread).remove(&folder.id);
        });
    }
    Ok(())
}

/// Opens the index, finishes what a stop may have left half done, and starts watching the share;
/// the same for the users who have 「アプリの設定」. The router is that of `/pinohub/api/sync` (mount it
/// there). The data directory is pinohub's.
pub async fn build(config: Config, pinohub: Pinohub) -> Result<(Router, SyncServer), BoxError> {
    let state = open(config, pinohub.clone()).await?;
    let users = private::Users::new(&state.config, pinohub).await;
    let router =
        routes::router(state.clone()).nest_service("/private", private::router(users.clone()));
    Ok((router, SyncServer(state, users)))
}

/// The state of one server: the share's, or one user's.
async fn open(config: Config, pinohub: Pinohub) -> Result<Arc<State>, BoxError> {
    std::fs::create_dir_all(&config.data_dir).map_err(|e| {
        format!(
            "cannot create the data directory ({}): {e}",
            config.data_dir.display()
        )
    })?;
    let pool = db::connect(&config.data_dir.join("sync.db")).await?;
    let watch = config.watch;
    let state = Arc::new(State {
        config,
        pool,
        pinohub,
        folder_locks: Mutex::default(),
        registry: Default::default(),
        arriving: Mutex::default(),
        waiting: Mutex::default(),
        unread: Mutex::default(),
        activity: watch::Activity::default(),
    });
    // Before any request: what was taken off the share and not finished is looked at.
    if let Err(e) = aside::check(&state, Duration::ZERO).await {
        tracing::warn!(
            "sync: could not look at the files kept aside: {}",
            e.message
        );
    }
    read_at_start(&state).await?;
    if watch {
        watch::spawn(state.clone());
    }
    Ok(state)
}
