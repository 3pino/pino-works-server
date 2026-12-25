//! 認証。接続元の Tailscale のユーザーを、このサービスのユーザーに対応付ける。
//!
//! パスワードやトークンは使わない。誰からのリクエストかは server-kit の
//! [`Auth`](server_kit::auth::Auth) が決める（開発モードは `X-Dev-User`・`?dev_user=`、それ以外は
//! ホストの `Identify`: Tailscale Serve のヘッダーか whois）。
//!
//! OPTIONS も素通しにしない（offsave・pinohub と違う）。`/dav` は WebDAV の OPTIONS に、
//! 利用者として答えるため。`/api` の許可されたオリジンからの CORS のプリフライトは、
//! 外側の CORS の層が先に答える（許可外のオリジンはさらに外側の検査で 403 になる）。

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use disnans_shared::ServerEvent;
use server_kit::auth::CurrentUser;

use crate::diag::UserSlot;
use crate::error::AppResult;
use crate::state::SharedState;
use crate::store::users;

/// `/api` と `/dav` のすべてのリクエストでユーザーを特定し、`CurrentUser` をリクエストに入れるミドルウェア。
pub async fn middleware(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> AppResult<Response> {
    let profile = state.auth.profile(addr, &req).await?;

    let (user, changed) = users::get_or_create(
        &state.pool,
        &profile.login_name,
        &profile.display_name,
        profile.avatar_url.as_deref(),
    )
    .await?;
    if changed {
        tracing::info!(login_name = %user.login_name, "ユーザーを登録・更新しました");
        state
            .hub
            .broadcast(&ServerEvent::UserUpdated { user: user.clone() });
    }

    // 診断のログに使う（ログには login_name だけ出す。トークンやヘッダーは出さない）
    if let Some(slot) = req.extensions().get::<UserSlot>() {
        slot.set(&user.login_name);
    }
    req.extensions_mut().insert(CurrentUser(user));
    Ok(next.run(req).await)
}
