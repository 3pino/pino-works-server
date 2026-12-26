//! アプリケーション全体で共有する状態。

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
    /// 通話の参加者。
    pub calls: Calls,
    /// セッションを開いている人の一覧（メモリだけ）。
    pub presence: Presence,
    /// Who sent a request (dev mode, or the host's `Identify`).
    pub auth: Auth,
    /// 起動した時刻（診断の稼働時間に使う）。
    pub started: Instant,
    /// 書き込みを1つずつ行うためのロック。
    ///
    /// 少人数なので並列に書く必要はない。直列にすると SQLite のロックの競合を避けられ、
    /// さらに配信の順番も DB に書いた順番と一致する（ロックを持ったまま配信する）。
    write_lock: Arc<Mutex<()>>,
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
            publication_io: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) async fn publication_io(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.publication_io.clone().lock_owned().await
    }

    pub async fn write_lock(&self) -> MutexGuard<'_, ()> {
        self.write_lock.lock().await
    }

    /// [`AppState::write_lock`], for another writer of the share in this process (Pinohub Sync).
    pub fn write_lock_handle(&self) -> Arc<Mutex<()>> {
        self.write_lock.clone()
    }
}
