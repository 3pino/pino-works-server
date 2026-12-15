//! `/api/notify/sample`。

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;

use crate::notify::Notification;
use crate::state::SharedState;
use disnans_shared::User;
use server_kit::auth::CurrentUser;

/// 自分にサンプルの通知を送る（通知が届くかの確認用）。
///
/// 送るのは、ボタンを押したデバイス（リクエストと同じ IP アドレスからの接続）だけ。
/// Android では WebView と通知用の常駐サービスの両方が、同じデバイスからつないでいる。
pub(crate) async fn sample(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> StatusCode {
    state
        .notifier
        .notify_device(&user.id, addr.ip(), &Notification::sample());
    StatusCode::NO_CONTENT
}
