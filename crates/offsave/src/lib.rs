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
mod power;
pub mod push;
pub mod routes;
pub mod service;
pub mod state;
pub mod store;
pub mod timeutil;
pub mod up;
pub mod watchdog;
pub mod ws;

#[cfg(feature = "test-support")]
pub mod testing;

use std::sync::Arc;

use axum::Router;
use axum::http::Method;
use axum::middleware;
use server_kit::auth::Identify;
use server_kit::origin::{self, AllowedOrigins, OriginCheckMode};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::config::Config;
use crate::state::{AppState, SharedState};

/// Offsave's Vite dev server origin (`offsave/app/src-tauri/tauri.conf.json`).
const DEV_ORIGIN: &str = "http://localhost:5183";

/// `/api` を持つルーター。`into_make_service_with_connect_info::<SocketAddr>()` で動かす。
pub fn app(state: SharedState) -> Router {
    app_with_origin_check(state, OriginCheckMode::Enforce)
}

/// Same as [`app`], with an explicit [`OriginCheckMode`] (`log` also mirrors CORS origins).
pub fn app_with_origin_check(state: SharedState, mode: OriginCheckMode) -> Router {
    let origins = AllowedOrigins::app(state.config.dev, DEV_ORIGIN).with_mode(mode);
    let allow_origin = match mode {
        OriginCheckMode::Enforce => AllowOrigin::list(origins.header_values()),
        OriginCheckMode::Log => AllowOrigin::mirror_request(),
    };
    let cors = CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(AllowHeaders::mirror_request());
    let api = routes::router()
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::middleware,
        ))
        .layer(cors);
    Router::new()
        .nest("/api", api)
        .layer(middleware::from_fn_with_state(origins, origin::check))
        .with_state(state)
}

/// Opens the data directory and the DB, starts the watchdog, and builds the router.
/// `identify`: who sent a request (the host's whois); not used in dev mode.
pub async fn build(
    config: Config,
    identify: Option<Identify>,
) -> Result<(Router, SharedState), Box<dyn std::error::Error + Send + Sync>> {
    build_with_push(config, identify, None).await
}

/// [`build`] と同じ。`push` があれば、友達へのイベントを pinohub の push にも送る。
pub async fn build_with_push(
    config: Config,
    identify: Option<Identify>,
    push: Option<Arc<dyn push::PushSink>>,
) -> Result<(Router, SharedState), Box<dyn std::error::Error + Send + Sync>> {
    std::fs::create_dir_all(&config.data_dir).map_err(|e| {
        format!(
            "cannot create the offsave data directory ({}): {e}",
            config.data_dir.display()
        )
    })?;
    let pool = db::connect(&config.db_path()).await?;
    let state: SharedState = Arc::new(AppState::new(config, pool, identify).with_push(push));
    watchdog::spawn(state.clone());
    up::spawn(state.clone());
    Ok((app(state.clone()), state))
}
