use std::sync::Arc;
use std::time::Instant;

use server_kit::auth::{Auth, Identify};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, MutexGuard};

use crate::calls::Calls;
use crate::config::Config;
use crate::hub::Hub;
use crate::notify::Notifier;
use crate::presence::Presence;

pub struct AppState {
    pub config: Config,
    pub pool: SqlitePool,
    pub hub: Arc<Hub>,
    pub notifier: Arc<dyn Notifier>,
    pub calls: Calls,
    pub presence: Presence,
    pub auth: Auth,
    pub started: Instant,
    /// 書き込みを1つずつ行うためのロック。
    ///
    /// 少人数なので並列に書く必要はない。直列にすると SQLite のロックの競合を避けられ、
    /// さらに配信の順番も DB に書いた順番と一致する（ロックを持ったまま配信する）。
    write_lock: Arc<Mutex<()>>,
    // A lock of its own for replacing a file of the shared folder: the backup holds `write_lock` for minutes,
    // longer than a client waits for the answer to its PUT
    replace_lock: Arc<Mutex<()>>,
    // A cancelled request must not let a second publish race its in-flight blocking copy.
    publication_io: Arc<Mutex<()>>,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    pub fn new(
        config: Config,
        pool: SqlitePool,
        hub: Arc<Hub>,
        notifier: Arc<dyn Notifier>,
        identify: Option<Identify>,
    ) -> Self {
        let auth = Auth::new(config.dev, identify);
        Self {
            config,
            pool,
            hub,
            notifier,
            calls: Calls::new(),
            presence: Presence::default(),
            auth,
            started: Instant::now(),
            write_lock: Arc::new(Mutex::new(())),
            replace_lock: Arc::new(Mutex::new(())),
            publication_io: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) async fn publication_io(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.publication_io.clone().lock_owned().await
    }

    /// Held while a file of the shared folder is replaced, moved or removed, so that a conditional write can
    /// check the file and replace it without another write of this server in between.
    pub(crate) async fn replace_lock(&self) -> MutexGuard<'_, ()> {
        self.replace_lock.lock().await
    }

    pub async fn write_lock(&self) -> MutexGuard<'_, ()> {
        self.write_lock.lock().await
    }

    /// [`AppState::write_lock`], for another writer of the share in this process.
    pub fn write_lock_handle(&self) -> Arc<Mutex<()>> {
        self.write_lock.clone()
    }
}
