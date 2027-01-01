//! アプリケーション全体で共有する状態。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use server_kit::auth::{Auth, Identify};
use sqlx::SqlitePool;

use crate::config::Config;
use crate::hub::Hub;
use crate::push::PushSink;
use crate::up::UpRoutes;

pub struct AppState {
    pub config: Config,
    pub pool: SqlitePool,
    pub hub: Hub,
    /// Who sent a request (dev mode, or the host's `Identify`).
    pub auth: Auth,
    /// 監視が外れたが、まだ友達に通知していない（猶予中の）デバイス。
    pub pending_loss: Mutex<HashSet<String>>,
    /// 友達に通知した「制限に達しました」の（利用者, 制限のキー）。メモリのみなので、再起動の直後は、もう一度通知することがある。
    pub reported_limits: Mutex<HashSet<(String, String)>>,
    /// pinohub の push（ホストがつなぐ）。無ければ WebSocket だけで送る。
    pub push: Option<Arc<dyn PushSink>>,
    /// pinohub 経由（`up`）のデバイスへの道。
    pub up_routes: UpRoutes,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    /// `identify`: the host's (whois); not used in dev mode.
    pub fn new(config: Config, pool: SqlitePool, identify: Option<Identify>) -> Self {
        let auth = Auth::new(config.dev, identify);
        Self {
            config,
            pool,
            hub: Hub::default(),
            auth,
            pending_loss: Mutex::default(),
            reported_limits: Mutex::default(),
            push: None,
            up_routes: UpRoutes::default(),
        }
    }

    /// 友達へのイベントを、pinohub の push にも送る。
    pub fn with_push(mut self, push: Option<Arc<dyn PushSink>>) -> Self {
        self.push = push;
        self
    }
}
