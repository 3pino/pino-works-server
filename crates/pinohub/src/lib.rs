//! pinohub's part of 3pino Works Server (`/pinohub/...`).
//!
//! - **push**: each device's pinohub keeps one WebSocket here (`/api/ws`). The other apps of the
//!   server hand their messages to [`Pinohub::send`]; pinohub on the device passes them on to the
//!   app (in place of Google's FCM). Messages wait in SQLite until the device confirms them.
//! - **clips**: the shared clipboard and files of the server's users (`/api/clips`), kept 30 days.
//!
//! Users are known by their Tailscale login name, like in the other apps. The host decides who
//! sent a request ([`Identify`]); in dev mode `X-Dev-User` / `?dev_user=` does.

pub mod auth;
pub mod clips;
pub mod db;
pub mod error;
pub mod hub;
pub mod push;
pub mod up;
pub mod ws;

#[cfg(feature = "test-support")]
pub mod testing;

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::HeaderMap;
use axum::middleware;
use axum::routing::{get, post};
use sqlx::SqlitePool;
use tower_http::cors::CorsLayer;

use crate::hub::Hub;
use crate::up::{UpHandler, UpHandlers};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Config {
    /// `<PINO_DATA_DIR>/pinohub`: `pinohub.db` and `clips/`.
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
}

/// A user of the server, as the host identified them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub login_name: String,
    pub display_name: String,
}

pub type IdentifyFuture = Pin<Box<dyn Future<Output = Result<Option<Profile>, String>> + Send>>;

/// Who sent a request (the peer address and the headers): the host's whois, or the headers of
/// Tailscale Serve. `Ok(None)`: not a user of the tailnet. Not used in dev mode.
pub type Identify = Arc<dyn Fn(SocketAddr, &HeaderMap) -> IdentifyFuture + Send + Sync>;

pub struct AppState {
    pub config: Config,
    pub pool: SqlitePool,
    pub hub: Hub,
    pub identify: Option<Identify>,
    /// The apps' handlers of what their devices send up ([`Pinohub::on_up`]).
    pub up: UpHandlers,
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

    pub fn state(&self) -> &SharedState {
        &self.0
    }

    /// Closes the WebSocket connections (before a restart or a shutdown).
    pub fn close_connections(&self) {
        self.0.hub.close_all();
    }
}

/// The router with `/api`. Run it with `into_make_service_with_connect_info::<SocketAddr>()`.
pub fn app(state: SharedState) -> Router {
    let api = Router::new()
        .route("/me", get(clips::me))
        .route("/users", get(clips::users))
        .route("/ws", get(ws::handler))
        .route("/test", post(clips::test))
        .route("/clips", get(clips::list).post(clips::create))
        .route("/clips/{id}", get(clips::get_one).delete(clips::delete))
        .route("/clips/{id}/data", get(clips::data))
        // Files have no size limit (the user's decision); they are streamed to disk
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::middleware,
        ))
        .layer(CorsLayer::very_permissive());
    Router::new().nest("/api", api).with_state(state)
}

/// Opens the data directory and the DB, starts the cleanup, and builds the router.
pub async fn build(
    config: Config,
    identify: Option<Identify>,
) -> Result<(Router, Pinohub), BoxError> {
    std::fs::create_dir_all(config.clips_dir()).map_err(|e| {
        format!(
            "cannot create the pinohub data directory ({}): {e}",
            config.clips_dir().display()
        )
    })?;
    let pool = db::connect(&config.db_path()).await?;
    let state: SharedState = Arc::new(AppState {
        config,
        pool,
        hub: Hub::default(),
        identify,
        up: UpHandlers::default(),
    });
    push::spawn_cleanup(state.clone());
    Ok((app(state.clone()), Pinohub(state)))
}
