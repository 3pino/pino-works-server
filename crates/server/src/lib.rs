//! 3pino Works Server: hosts the servers of the 3pino apps in one process.
//!
//! Each app keeps its own routes, DB and data directory and is mounted under its name
//! (`/disnans/...`, `/offsave/...`). The host owns the listeners, the automatic update,
//! and the server-wide `/api/health`.
//!
//! Run the routers with `into_make_service_with_connect_info::<SocketAddr>()`
//! (authentication looks at the peer address).

pub mod config;
pub mod legacy;
pub mod update;

use std::sync::Arc;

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
    /// pinohub's part: the devices' connections (push) and the shared clips.
    pub pinohub: pinohub_server::Pinohub,
    pub pinohub_router: Router,
    /// Pinohub Sync (`PINOHUB_SYNC=1`), and its router (`/api/sync` of pinohub).
    pub sync: Option<(sync_server::SyncServer, Router)>,
    /// Pinohub Sync is asked for and did not start.
    pub sync_failed: bool,
    /// Origin/Host check mode (`PINO_ORIGIN_CHECK`).
    pub origin_check: server_kit::origin::OriginCheckMode,
}

/// Opens every app's data and starts their background tasks.
pub async fn build(config: &Config) -> Result<Apps, BoxError> {
    let disnans_config =
        disnans_server::config::Config::from_env(config.disnans_dir(), config.dev)?;
    if disnans_config.rehearsal()
        && (config.auto_update
            || !config.bind.ip().is_loopback()
            || config
                .local_bind
                .is_some_and(|addr| !addr.ip().is_loopback())
            || config
                .legacy_disnans
                .iter()
                .chain(&config.legacy_offsave)
                .any(|addr| !addr.ip().is_loopback()))
    {
        return Err("The Disnans rehearsal requires loopback listeners and no auto-update".into());
    }
    // pinohub first: the other apps hand their notifications to it
    let pinohub_config = pinohub_server::Config {
        data_dir: config.pinohub_dir(),
        dev: config.dev,
    };
    // One identify for every app (one whois cache); none in dev mode
    let identify = (!config.dev).then(|| {
        server_kit::auth::tailscale_identify(Arc::new(server_kit::tailscale::Tailscale::new(
            config.tailscale_socket.clone(),
        )))
    });
    let (_, pinohub) = pinohub_server::build(pinohub_config, identify.clone()).await?;
    let pinohub_router =
        pinohub_server::app_with_origin_check(pinohub.state().clone(), config.origin_check);

    let push: Arc<dyn disnans_server::notify::PushSink> =
        Arc::new(AppPush::new(&pinohub, "disnans"));
    let (_, disnans) =
        disnans_server::build_with_push(disnans_config, identify.clone(), Some(push)).await?;
    let disnans_router =
        disnans_server::routes::router_with_origin_check(disnans.clone(), config.origin_check);

    let offsave_config =
        offsave_server::config::Config::from_env(config.offsave_dir(), config.dev)?;
    let push: Arc<dyn offsave_server::push::PushSink> = Arc::new(AppPush::new(&pinohub, "offsave"));
    let (_, offsave) =
        offsave_server::build_with_push(offsave_config, identify, Some(push)).await?;
    let offsave_router =
        offsave_server::app_with_origin_check(offsave.clone(), config.origin_check);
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

    // The names on the share, for the apps' Jump search (`/pinohub/api/share-index`)
    if let Some(storage) = disnans.config.writable_share() {
        let storage = storage.clone();
        pinohub.serve_share_index(
            storage.dir().to_owned(),
            Arc::new(move |dir| storage.check_marker(dir)),
        );
    }

    let mut sync = None;
    let mut sync_failed = false;
    if config.sync {
        let mut sync_config = sync_server::Config::new(config.pinohub_dir(), sync_share(&disnans)?);
        sync_config.origin_check = config.origin_check;
        // a developer's machine and a test's sandbox have less room than the server keeps free
        if config.dev {
            sync_config.min_free_bytes = 0;
        }
        // The other apps do not depend on it: one which cannot open its DB does not stop them.
        match sync_server::build(sync_config, pinohub.clone()).await {
            Ok((router, server)) => sync = Some((server, router)),
            Err(e) => {
                tracing::error!("Pinohub Sync did not start: {e}");
                sync_failed = true;
            }
        }
    }

    Ok(Apps {
        disnans,
        offsave,
        disnans_router,
        offsave_router,
        pinohub,
        pinohub_router,
        sync,
        sync_failed,
        origin_check: config.origin_check,
    })
}

/// Answers for Pinohub Sync when it did not start.
fn sync_unavailable() -> Router {
    let answer = || async {
        server_kit::error::AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "同期のサーバーを起動できませんでした",
        )
    };
    Router::new()
        .route("/", axum::routing::any(answer))
        .route("/{*path}", axum::routing::any(answer))
}

/// The share as Pinohub Sync uses it: Disnans' share, changed under Disnans' write lock.
fn sync_share(
    disnans: &disnans_server::state::SharedState,
) -> Result<sync_server::Share, BoxError> {
    let storage = disnans
        .config
        .writable_share()
        .ok_or("PINOHUB_SYNC=1 needs DISNANS_SHARED_MODE=external")?
        .clone();
    Ok(sync_server::Share {
        root: storage.dir().to_owned(),
        check: Arc::new(move |dir| storage.check_marker(dir)),
        lock: disnans.write_lock_handle(),
        // names which Disnans shows at the top of its files itself
        reserved: disnans_server::webdav::names::RESERVED_ROOT
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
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

impl Apps {
    /// The unified router: every app under its name, plus `/api/health`.
    pub fn router(&self) -> Router {
        let health = Router::new()
            .route("/api/health", get(health))
            .layer(axum::middleware::from_fn_with_state(
                server_kit::origin::AllowedOrigins::none().with_mode(self.origin_check),
                server_kit::origin::check,
            ))
            .with_state(self.clone());
        let router = Router::new()
            .nest(
                "/disnans",
                legacy::note_dav_use(self.disnans_router.clone()),
            )
            .nest("/offsave", self.offsave_router.clone())
            .nest("/pinohub", self.pinohub_router.clone())
            .merge(health);
        match &self.sync {
            Some((_, sync)) => router.nest("/pinohub/api/sync", sync.clone()),
            None if self.sync_failed => router.nest("/pinohub/api/sync", sync_unavailable()),
            None => router,
        }
    }

    /// Closes the apps' WebSocket connections (before a restart or a shutdown).
    pub fn close_connections(&self) {
        self.disnans.hub.close_all();
        self.offsave.hub.close_all();
        self.pinohub.close_connections();
    }
}

/// Server version, app database liveness and storage diagnostics. No auth.
async fn health(State(apps): State<Apps>) -> (StatusCode, Json<serde_json::Value>) {
    let disnans = db_ok(&apps.disnans.pool).await;
    let offsave = db_ok(&apps.offsave.pool).await;
    let pinohub = db_ok(&apps.pinohub.state().pool).await;
    let shared_storage = apps.disnans.config.shared_storage_status().await;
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
            "storage": { "disnans_shared": shared_storage },
        })),
    )
}

async fn db_ok(pool: &sqlx::SqlitePool) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(pool)
        .await
        .is_ok()
}
