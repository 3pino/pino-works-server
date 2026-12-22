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
use tower_http::cors::CorsLayer;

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
        // どのオリジンからのリクエストも許可する。開発中のフロントエンドや Tauri の WebView は
        // サーバーと別のオリジンになるため。認証はネットワーク（Tailscale）の層で行っており、
        // Cookie なども使わないので、オリジンを制限しても守れるものはない。
        // /dav には付けない（CORS の層は OPTIONS に自分で答えてしまい、WebDAV の DAV: や Allow を返せなくなる）。
        .layer(CorsLayer::permissive());

    // 診断用。認証の外に置く（障害時に、認証より前でサーバーが生きているかを見るため）
    let health = Router::new().route("/api/health", get(health::get));

    Router::new()
        .nest("/api", api)
        .merge(health)
        .merge(crate::webdav::router(state.clone()))
        // 5xx・遅延・途中切断だけを記録する（クエリ文字列は出さない。全リクエストのアクセス記録はしない）
        .layer(from_fn(crate::diag::observe))
        .with_state(state)
}
