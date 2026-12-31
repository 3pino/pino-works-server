//! pinohub's part of 3pino Works Server (`/pinohub/...`).
//!
//! - **push**: each device's pinohub keeps one WebSocket here (`/api/ws`). The other apps of the
//!   server hand their messages to [`Pinohub::send`]; pinohub on the device passes them on to the
//!   app (in place of Google's FCM). Messages wait in SQLite until the device confirms them.
//! - **clips**: the shared clipboard and files of the server's users (`/api/clips`), kept 30 days.
//! - **reports**: the apps' diagnostic reports (`/api/reports`), kept 30 days, seen by their
//!   sender only.
//! - **share index**, **indexes**: the names of places, for the apps' Jump search. Of the share they
//!   are read here (`/api/share-index`); of other places a user's devices keep what they read
//!   (`/api/indexes`).
//! - **versions**: what each device has installed, for the server's owner ([`versions`]).
//!
//! Users are known by their Tailscale login name, like in the other apps. The host decides who
//! sent a request ([`Identify`]); in dev mode `X-Dev-User` / `?dev_user=` does.

pub mod auth;
pub mod backup;
pub mod clips;
pub mod db;
pub mod error;
pub mod hub;
pub mod indexes;
pub mod push;
pub mod reports;
pub mod share_index;
pub mod up;
pub mod versions;
pub mod ws;

#[cfg(feature = "test-support")]
pub mod testing;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, post};
use sqlx::SqlitePool;

use crate::hub::Hub;
use crate::share_index::{MarkerCheck, ShareIndex};
use crate::up::{UpHandler, UpHandlers};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Config {
    /// `<PINO_DATA_DIR>/pinohub`: `pinohub.db`, `clips/`, `reports/` and `indexes/`.
    pub data_dir: PathBuf,
    /// The host's dev mode: the user comes from `X-Dev-User` / `?dev_user=`.
    pub dev: bool,
}

impl Config {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("pinohub.db")
    }

    pub fn clips_dir(&self) -> PathBuf {
        self.data_dir.join("clips")
    }

    pub fn reports_dir(&self) -> PathBuf {
        self.data_dir.join("reports")
    }

    pub fn indexes_dir(&self) -> PathBuf {
        self.data_dir.join("indexes")
    }
}

/// A user of the server, as the host identified them (server-kit's).
pub use server_kit::Profile;

/// Who sent a request (the peer address and the headers): the host's whois, or the headers of
/// Tailscale Serve. `Ok(None)`: not a user of the tailnet. Not used in dev mode.
pub use server_kit::auth::{Identify, IdentifyFuture};

pub struct AppState {
    pub config: Config,
    pub pool: SqlitePool,
    pub hub: Hub,
    /// Who sent a request (dev mode, or the host's [`Identify`]).
    pub auth: server_kit::auth::Auth,
    /// The apps' handlers of what their devices send up ([`Pinohub::on_up`]).
    pub up: UpHandlers,
    /// Held while a report's row and file change ([`reports`]).
    pub reports_lock: tokio::sync::Mutex<()>,
    /// The slots of the reports being received ([`reports::MAX_UPLOADS`]).
    pub report_uploads: Arc<tokio::sync::Semaphore>,
    /// Held while a kept index is replaced or removed ([`indexes`]).
    indexes_lock: indexes::Removed,
    /// The list of the share's names, when the host has a share ([`Pinohub::serve_share_index`]).
    share_index: OnceLock<ShareIndex>,
}

pub type SharedState = Arc<AppState>;

/// What the host and the other apps keep: sends messages to a user's devices.
#[derive(Clone)]
pub struct Pinohub(SharedState);

impl Pinohub {
    /// Sends `data` to the app `app` (`disnans`, ...) on every device of the user. Kept for
    /// `ttl` (at most 30 days) for the devices that are not connected now. Returns the message's
    /// number, or None when the user has no device with pinohub (then nothing is kept).
    pub async fn send(
        &self,
        login_name: &str,
        app: &str,
        data: &serde_json::Value,
        ttl: Duration,
    ) -> Result<Option<i64>, sqlx::Error> {
        push::send(&self.0, login_name, None, app, data, ttl).await
    }

    /// Sends `data` to one device of the user only (`device`: pinohub's device id), as
    /// [`Pinohub::send`] does. None when the user has no device with pinohub.
    pub async fn send_to_device(
        &self,
        login_name: &str,
        device: &str,
        app: &str,
        data: &serde_json::Value,
        ttl: Duration,
    ) -> Result<Option<i64>, sqlx::Error> {
        push::send(&self.0, login_name, Some(device), app, data, ttl).await
    }

    /// Registers what handles the `up` messages for the app `app` (from its app on the devices,
    /// through their pinohub). The handler's replies go to the device that sent it. One handler
    /// per app; a second call replaces the first.
    pub fn on_up(&self, app: &str, handler: UpHandler) {
        self.0.up.set(app, handler);
    }

    /// Whether the user has a device with pinohub (the apps keep their own delivery otherwise).
    pub async fn has_device(&self, login_name: &str) -> Result<bool, sqlx::Error> {
        push::has_device(&self.0.pool, login_name).await
    }

    /// Serves the names under `root` (the share) at `/api/share-index`, while `check` finds the share
    /// there. Only the first call counts.
    pub fn serve_share_index(&self, root: PathBuf, check: MarkerCheck) {
        let _ = self.0.share_index.set(ShareIndex::new(root, check));
    }

    pub fn state(&self) -> &SharedState {
        &self.0
    }

    /// Closes the WebSocket connections (before a restart or a shutdown).
    pub fn close_connections(&self) {
        self.0.hub.close_all();
    }
}

/// The router with `/api`. Run it with `into_make_service_with_connect_info::<SocketAddr>()`.
/// No CORS or browser `Origin` is allowed: every app calls pinohub from native code (Rust,
/// Kotlin, or a CLI), and a web page in the user's browser must not read or change its data.
pub fn app(state: SharedState) -> Router {
    app_with_origin_check(state, server_kit::origin::OriginCheckMode::Enforce)
}

/// Same as [`app`], with an explicit [`server_kit::origin::OriginCheckMode`].
pub fn app_with_origin_check(
    state: SharedState,
    mode: server_kit::origin::OriginCheckMode,
) -> Router {
    let api = Router::new()
        .route("/me", get(clips::me))
        .route("/users", get(clips::users))
        .route("/ws", get(ws::handler))
        .route("/test", post(clips::test))
        .route("/clips", get(clips::list).post(clips::create))
        .route("/clips/{id}", get(clips::get_one).delete(clips::delete))
        .route("/clips/{id}/data", get(clips::data))
        .route("/share-index", get(share_index::get))
        .route("/indexes", get(indexes::list))
        .route(
            "/indexes/{key}",
            get(indexes::get).put(indexes::put).delete(indexes::delete),
        )
        // Files and indexes have no size limit (the user's decision); they are streamed to disk
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::middleware,
        ));
    let reports = Router::new()
        .route("/reports", get(reports::list).post(reports::create))
        .route(
            "/reports/{id}",
            get(reports::get_one).delete(reports::delete),
        )
        .route("/reports/{id}/raw", get(reports::raw))
        .layer(DefaultBodyLimit::max(reports::MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::middleware,
        ));
    Router::new()
        .nest("/api", api.merge(reports))
        .layer(middleware::from_fn_with_state(
            server_kit::origin::AllowedOrigins::none().with_mode(mode),
            server_kit::origin::check,
        ))
        .with_state(state)
}

/// Opens the data directory and the DB, starts the cleanup, and builds the router.
pub async fn build(
    config: Config,
    identify: Option<Identify>,
) -> Result<(Router, Pinohub), BoxError> {
    for dir in [
        config.clips_dir(),
        config.reports_dir(),
        config.indexes_dir(),
    ] {
        std::fs::create_dir_all(&dir).map_err(|e| {
            format!(
                "cannot create the pinohub data directory ({}): {e}",
                dir.display()
            )
        })?;
    }
    indexes::remove_unfinished(&config.indexes_dir());
    let pool = db::connect(&config.db_path()).await?;
    let auth = server_kit::auth::Auth::new(config.dev, identify);
    let state: SharedState = Arc::new(AppState {
        config,
        pool,
        hub: Hub::default(),
        auth,
        up: UpHandlers::default(),
        reports_lock: Default::default(),
        report_uploads: Arc::new(tokio::sync::Semaphore::new(reports::MAX_UPLOADS)),
        indexes_lock: Default::default(),
        share_index: OnceLock::new(),
    });
    push::spawn_cleanup(state.clone());
    Ok((app(state.clone()), Pinohub(state)))
}
