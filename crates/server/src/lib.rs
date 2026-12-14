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

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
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
    /// pinohub's part: the devices' connections (push) and the shared clips.
    pub pinohub: pinohub_server::Pinohub,
    pub pinohub_router: Router,
}

/// Opens every app's data and starts their background tasks.
pub async fn build(config: &Config) -> Result<Apps, BoxError> {
    // pinohub first: the other apps hand their notifications to it
    let pinohub_config = pinohub_server::Config {
        data_dir: config.pinohub_dir(),
        dev: config.dev,
    };
    let identify = (!config.dev).then(|| identify(config));
    let (pinohub_router, pinohub) = pinohub_server::build(pinohub_config, identify).await?;

    let disnans_config = disnans_server::config::Config::from_env(
        config.disnans_dir(),
        config.dev,
        config.tailscale_socket.clone(),
    )?;
    let push: Arc<dyn disnans_server::notify::PushSink> = Arc::new(AppPush::new(&pinohub, "disnans"));
    let (disnans_router, disnans) =
        disnans_server::build_with_push(disnans_config, Some(push)).await?;

    let offsave_config = offsave_server::config::Config::from_env(
        config.offsave_dir(),
        config.dev,
        config.tailscale_socket.clone(),
    )?;
    let push: Arc<dyn offsave_server::push::PushSink> = Arc::new(AppPush::new(&pinohub, "offsave"));
    let (offsave_router, offsave) =
        offsave_server::build_with_push(offsave_config, Some(push)).await?;
    // offsave's app sends its device messages through pinohub when it can (`up`)
    let offsave_up = offsave.clone();
    pinohub.on_up(
        "offsave",
        Arc::new(move |req: pinohub_server::up::UpRequest| {
            let state = offsave_up.clone();
            Box::pin(async move {
                offsave_server::up::handle(&state, &req.login_name, &req.device, req.data)
                    .await
                    .into_iter()
                    .map(|data| pinohub_server::up::UpReply {
                        data,
                        ttl: offsave_server::up::REPLY_TTL,
                    })
                    .collect()
            })
        }),
    );

    Ok(Apps {
        disnans,
        offsave,
        disnans_router,
        offsave_router,
        pinohub,
        pinohub_router,
    })
}

/// An app's notifications -> pinohub's push (to every device of the user, for the app `app`).
struct AppPush {
    pinohub: pinohub_server::Pinohub,
    app: &'static str,
}

impl AppPush {
    fn new(pinohub: &pinohub_server::Pinohub, app: &'static str) -> Self {
        Self {
            pinohub: pinohub.clone(),
            app,
        }
    }

    fn send(
        &self,
        login_name: String,
        data: serde_json::Value,
        ttl: std::time::Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let pinohub = self.pinohub.clone();
        let app = self.app;
        Box::pin(async move {
            if let Err(err) = pinohub.send(&login_name, app, &data, ttl).await {
                tracing::warn!("push of a {app} message failed: {err}");
            }
        })
    }

    fn send_to_device(
        &self,
        login_name: String,
        device: String,
        data: serde_json::Value,
        ttl: std::time::Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let pinohub = self.pinohub.clone();
        let app = self.app;
        Box::pin(async move {
            if let Err(err) = pinohub
                .send_to_device(&login_name, &device, app, &data, ttl)
                .await
            {
                tracing::warn!("push of a {app} message to one device failed: {err}");
            }
        })
    }
}

impl disnans_server::notify::PushSink for AppPush {
    fn send(
        &self,
        login_name: String,
        data: serde_json::Value,
        ttl: std::time::Duration,
    ) -> disnans_server::notify::PushFuture {
        AppPush::send(self, login_name, data, ttl)
    }
}

impl offsave_server::push::PushSink for AppPush {
    fn send(
        &self,
        login_name: String,
        data: serde_json::Value,
        ttl: std::time::Duration,
    ) -> offsave_server::push::PushFuture {
        AppPush::send(self, login_name, data, ttl)
    }

    fn send_to_device(
        &self,
        login_name: String,
        device: String,
        data: serde_json::Value,
        ttl: std::time::Duration,
    ) -> offsave_server::push::PushFuture {
        AppPush::send_to_device(self, login_name, device, data, ttl)
    }
}

/// Who sent a request to pinohub: the headers of Tailscale Serve (from the loopback listener),
/// else whois, as disnans does.
fn identify(config: &Config) -> pinohub_server::Identify {
    let tailscale = Arc::new(server_kit::tailscale::Tailscale::new(
        config.tailscale_socket.clone(),
    ));
    Arc::new(move |addr: SocketAddr, headers: &HeaderMap| {
        let served = server_kit::serve::serve_profile(addr.ip(), headers);
        let tailscale = tailscale.clone();
        Box::pin(async move {
            let p = match served {
                Some(p) => Some(p),
                None => tailscale.whois(addr).await?,
            };
            Ok(p.map(|p| pinohub_server::Profile {
                login_name: p.login_name,
                display_name: p.display_name,
            }))
        })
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
            .nest("/pinohub", self.pinohub_router.clone())
            .merge(health)
    }

    /// Closes the apps' WebSocket connections (before a restart or a shutdown).
    pub fn close_connections(&self) {
        self.disnans.hub.close_all();
        self.offsave.hub.close_all();
        self.pinohub.close_connections();
    }
}

/// Liveness of the whole server: the version and whether each app's DB answers. No auth.
async fn health(State(apps): State<Apps>) -> (StatusCode, Json<serde_json::Value>) {
    let disnans = db_ok(&apps.disnans.pool).await;
    let offsave = db_ok(&apps.offsave.pool).await;
    let pinohub = db_ok(&apps.pinohub.state().pool).await;
    let ok = disnans && offsave && pinohub;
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
            "apps": { "disnans": disnans, "offsave": offsave, "pinohub": pinohub },
        })),
    )
}

async fn db_ok(pool: &sqlx::SqlitePool) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(pool)
        .await
        .is_ok()
}
