//! 3Pino Works Server: hosts the servers of the 3pino apps in one process.
//!
//! Each app keeps its own routes, DB and data directory and is mounted under its name
//! (`/disnans/...`, `/offsave/...`). The host owns the listeners, the automatic update,
//! and the server-wide `/api/health`.
//!
//! Run the routers with `into_make_service_with_connect_info::<SocketAddr>()`
//! (authentication looks at the peer address).

pub mod config;
pub mod update;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::json;

use crate::config::Config;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The version of this server (`--version`, `/api/health`, the automatic update).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The apps hosted by this server.
#[derive(Clone)]
pub struct Apps {
    pub disnans: disnans_server::state::SharedState,
    pub offsave: offsave_server::state::SharedState,
    /// disnans' own router (`/api/...`, `/dav/...`), as the old disnans-server served it.
    pub disnans_router: Router,
    /// offsave's own router (`/api/...`), as the old offsave-server served it.
    pub offsave_router: Router,
}

/// Opens every app's data and starts their background tasks.
pub async fn build(config: &Config) -> Result<Apps, BoxError> {
    let disnans_config = disnans_server::config::Config::from_env(
        config.disnans_dir(),
        config.dev,
        config.tailscale_socket.clone(),
    )?;
    let (disnans_router, disnans) = disnans_server::build(disnans_config).await?;

    let offsave_config = offsave_server::config::Config::from_env(
        config.offsave_dir(),
        config.dev,
        config.tailscale_socket.clone(),
    )?;
    let (offsave_router, offsave) = offsave_server::build(offsave_config).await?;

    Ok(Apps {
        disnans,
        offsave,
        disnans_router,
        offsave_router,
    })
}

impl Apps {
    /// The unified router: every app under its name, plus `/api/health`.
    pub fn router(&self) -> Router {
        let health = Router::new()
            .route("/api/health", get(health))
            .with_state(self.clone());
        Router::new()
            .nest("/disnans", self.disnans_router.clone())
            .nest("/offsave", self.offsave_router.clone())
            .merge(health)
    }

    /// Closes the apps' WebSocket connections (before a restart or a shutdown).
    pub fn close_connections(&self) {
        self.disnans.hub.close_all();
    }
}

/// Liveness of the whole server: the version and whether each app's DB answers. No auth.
async fn health(State(apps): State<Apps>) -> (StatusCode, Json<serde_json::Value>) {
    let disnans = db_ok(&apps.disnans.pool).await;
    let offsave = db_ok(&apps.offsave.pool).await;
    let ok = disnans && offsave;
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "ok": ok,
            "version": VERSION,
            "apps": { "disnans": disnans, "offsave": offsave },
        })),
    )
}

async fn db_ok(pool: &sqlx::SqlitePool) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(pool)
        .await
        .is_ok()
}
