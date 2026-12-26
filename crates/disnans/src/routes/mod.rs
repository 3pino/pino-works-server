//! HTTP のルーティング。

mod devices;
mod files;
mod health;
mod messages;
mod notify;
mod plugins;
mod reads;
mod sessions;
mod shared;
mod shared_trash;
mod users;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{Method, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use server_kit::origin::{self, AllowedOrigins, OriginCheckMode};
use tower_http::cors::{AllowHeaders, AllowOrigin, Any, CorsLayer};

/// Disnans' Vite dev server origin (`disnans/app/src-tauri/tauri.conf.json`).
const DEV_ORIGIN: &str = "http://localhost:5173";

use crate::error::AppError;
use crate::state::SharedState;
use crate::{auth, ws};

async fn guard_rehearsal(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    if state.config.shared_read_only()
        && (!matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
            || req.headers().contains_key(header::UPGRADE))
    {
        return Err(crate::shared_storage::read_only());
    }
    Ok(next.run(req).await)
}

async fn require_share(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    crate::shared_storage::require_ready(&state.config).await?;
    Ok(next.run(req).await)
}

pub fn router(state: SharedState) -> Router {
    router_with_origin_check(state, OriginCheckMode::Enforce)
}

/// Same as [`router`], with an explicit [`OriginCheckMode`] (`log` also mirrors CORS origins).
pub fn router_with_origin_check(state: SharedState, mode: OriginCheckMode) -> Router {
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
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers(Any);
    let shared_routes = Router::new()
        .route("/shared", get(shared::list_root).post(shared::ops))
        .route(
            "/shared/{*path}",
            get(shared::get)
                .put(shared::put)
                .delete(shared::delete)
                .layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/shared-trash",
            get(shared_trash::list).post(shared_trash::ops),
        )
        .route("/shared-trash/{id}", delete(shared_trash::purge))
        .route("/shared-size", get(shared::size_root))
        .route("/shared-size/{*path}", get(shared::size))
        .route_layer(from_fn_with_state(state.clone(), require_share));
    let api = Router::new()
        .route("/me", get(users::me).patch(users::update_me))
        // 上限は画像の大きさに、multipart の見出しの分を足したもの
        .route(
            "/me/avatar",
            put(users::upload_avatar)
                .delete(users::delete_avatar)
                .layer(DefaultBodyLimit::max(
                    crate::avatars::MAX_UPLOAD_BYTES + 64 * 1024,
                )),
        )
        // 上限は設定の大きさに、少し余裕を足したもの（大きすぎるものは prefs_too_large で断る）
        .route(
            "/me/prefs",
            get(users::get_prefs)
                .put(users::put_prefs)
                .layer(DefaultBodyLimit::max(users::MAX_PREFS_BYTES * 2)),
        )
        // デバイスごとの設定（上限は設定の大きさに、少し余裕を足したもの）
        .route("/me/devices", get(devices::list))
        .route(
            "/me/devices/{device_id}",
            put(devices::put).delete(devices::delete),
        )
        .route(
            "/me/devices/{device_id}/prefs",
            get(devices::get_prefs)
                .put(devices::put_prefs)
                .layer(DefaultBodyLimit::max(users::MAX_PREFS_BYTES * 2)),
        )
        .route("/me/read", get(reads::list).put(reads::mark))
        .route("/users", get(users::list))
        .route("/avatars/{id}", get(users::avatar))
        .route("/messages", get(messages::list))
        .route("/messages/search", get(messages::search))
        .route("/messages/cancel", post(messages::cancel))
        // ファイルサイズの上限はなし（ストリーミングでディスクに書く）
        .route(
            "/files",
            post(files::upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/files/{id}", get(files::get).delete(files::discard))
        .route("/files/{id}/thumb", get(files::thumb))
        .merge(shared_routes)
        .route("/notify/sample", post(notify::sample))
        // 上限はプラグインの合計サイズに、multipart の見出しの分を足したもの
        .route(
            "/plugins",
            get(plugins::list)
                .post(plugins::upload)
                .layer(DefaultBodyLimit::max(
                    disnans_shared::limits::MAX_PLUGIN_PACKAGE_BYTES + 64 * 1024,
                )),
        )
        .route("/plugins/{id}", delete(plugins::remove))
        .route("/plugins/{id}/files/{name}", get(plugins::file))
        .route("/plugins/{id}/notify", post(plugins::notify))
        .route("/plugins/{id}/messages", post(plugins::post_message))
        .route("/sessions", post(sessions::create))
        .route("/sessions/{id}", get(sessions::get).put(sessions::update))
        .route("/ws", get(ws::handler))
        .fallback(|| async { AppError::not_found("API が見つかりません") })
        .layer(from_fn_with_state(state.clone(), auth::middleware))
        .layer(from_fn_with_state(state.clone(), guard_rehearsal))
        // Allow only the app's Tauri WebView origins (and the Vite dev server in dev mode).
        // Because authentication relies on the Tailscale peer (or Tailscale Serve headers from
        // loopback), a web page opened in a Tailscale user's browser would otherwise be
        // authenticated too.
        // Do not apply this to /dav (the CORS layer intercepts OPTIONS and prevents WebDAV from
        // returning DAV: and Allow headers).
        .layer(cors);

    // 診断用。認証の外に置く（障害時に、認証より前でサーバーが生きているかを見るため）
    let health = Router::new().route("/api/health", get(health::get));

    Router::new()
        .nest("/api", api)
        .merge(health)
        .merge(crate::webdav::router(state.clone()))
        // Reject disallowed Origin headers (simple POST, WebSocket, /dav) and unexpected Host
        // headers (DNS rebinding) before CORS, auth, body reading, or WebSocket upgrades.
        .layer(from_fn_with_state(origins, origin::check))
        // 5xx・遅延・途中切断だけを記録する（クエリ文字列は出さない。全リクエストのアクセス記録はしない）
        .layer(from_fn(crate::diag::observe))
        .with_state(state)
}
