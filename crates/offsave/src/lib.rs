//! offsave のサーバー（axum + SQLite）。Tailscale の中だけで動かす。
//!
//! pino-works-server が `/offsave` の下に載せる（ライブラリだけ。起動・自動更新はホストが持つ）。

pub mod auth;
pub mod backup;
pub mod config;
pub mod db;
pub mod error;
pub mod favicon;
pub mod hub;
pub mod push;
pub mod routes;
pub mod service;
pub mod state;
pub mod store;
/// The whois of tailscaled (shared with the other apps: server-kit)
pub use server_kit::tailscale;
pub mod timeutil;
pub mod up;
pub mod watchdog;
pub mod ws;

#[cfg(feature = "test-support")]
pub mod testing;

use std::sync::Arc;

use axum::Router;
use axum::middleware;
use tower_http::cors::CorsLayer;

use crate::config::Config;
use crate::state::{AppState, SharedState};

/// `/api` を持つルーター。`into_make_service_with_connect_info::<SocketAddr>()` で動かす。
pub fn app(state: SharedState) -> Router {
    let api = routes::router()
        .layer(middleware::from_fn_with_state(state.clone(), auth::middleware))
        .layer(CorsLayer::very_permissive());
    Router::new().nest("/api", api).with_state(state)
}

/// Opens the data directory and the DB, starts the watchdog, and builds the router.
pub async fn build(
    config: Config,
) -> Result<(Router, SharedState), Box<dyn std::error::Error + Send + Sync>> {
    build_with_push(config, None).await
}

/// [`build`] と同じ。`push` があれば、友達へのイベントを pinohub の push にも送る。
pub async fn build_with_push(
    config: Config,
    push: Option<Arc<dyn push::PushSink>>,
) -> Result<(Router, SharedState), Box<dyn std::error::Error + Send + Sync>> {
    std::fs::create_dir_all(&config.data_dir).map_err(|e| {
        format!(
            "cannot create the offsave data directory ({}): {e}",
            config.data_dir.display()
        )
    })?;
    let pool = db::connect(&config.db_path()).await?;
    let state: SharedState = Arc::new(AppState::new(config, pool).with_push(push));
    watchdog::spawn(state.clone());
    up::spawn(state.clone());
    Ok((app(state.clone()), state))
}
