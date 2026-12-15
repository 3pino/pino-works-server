//! 認証。接続元の Tailscale のユーザーを、このサービスのユーザーに対応付ける（disnans と同じ仕組み）。
//!
//! パスワードやトークンは使わない。誰からのリクエストかは server-kit の
//! [`Auth`](server_kit::auth::Auth) が決める（開発モードは `X-Dev-User`・`?dev_user=`、それ以外は
//! ホストの `Identify`: Tailscale Serve のヘッダーか whois）。
//! デバイスの WebSocket だけは、さらにデバイスのトークンを要求する（`ws.rs`）。

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use server_kit::auth::{self, CurrentUser};

use crate::error::AppResult;
use crate::state::SharedState;
use crate::store::users;

pub async fn middleware(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> AppResult<Response> {
    // CORS のプリフライトは認証しない
    if auth::is_options(&req) {
        return Ok(next.run(req).await);
    }
    let profile = state.auth.profile(addr, &req).await?;
    let user = users::get_or_create(
        &state.pool,
        &profile.login_name,
        &profile.display_name,
        &state.config.default_timezone,
    )
    .await?;
    req.extensions_mut().insert(CurrentUser(user));
    Ok(next.run(req).await)
}
