//! `/api/me/read`（既読の位置と未読数）。

use axum::Json;
use axum::extract::State;
use disnans_shared::{MarkRead, ReadMarker, ServerEvent};
use ulid::Ulid;

use crate::db;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use crate::store::reads;
use disnans_shared::User;
use server_kit::auth::CurrentUser;

/// メインチャットの既読の位置と未読数（配列で返す）。
pub(crate) async fn list(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
) -> AppResult<Json<Vec<ReadMarker>>> {
    // 配列の形は残す（古いクライアントが読む形）
    Ok(Json(vec![reads::get(&state.pool, &user).await?]))
}

/// 既読の位置を進める（戻さない）。進んだら、自分のすべての接続に `read.updated` を送る。
pub(crate) async fn mark(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(req): Json<MarkRead>,
) -> AppResult<Json<ReadMarker>> {
    // ULID の形でなければ受け付けない（大小の比較が崩れるため）
    let message_id = Ulid::from_string(&req.message_id)
        .map_err(|_| AppError::bad_request_with("invalid_message_id", "メッセージ ID が不正です"))?
        .to_string();
    // 古いクライアントが thread_id を送っても、メインチャットの既読として扱う

    // 未読数をメッセージの配信と同じ順番で数えるため、書き込みのロックを持ったまま数えて配信する
    let _guard = state.write_lock().await;
    let changed = reads::advance(&state.pool, &user, &message_id, db::now_ms()).await?;
    let marker = reads::get(&state.pool, &user).await?;
    if changed {
        state.hub.send_to_user(
            &user.id,
            &ServerEvent::ReadUpdated {
                marker: marker.clone(),
            },
        );
        state.notifier.read(&user.id, &marker.last_read_id);
    }
    Ok(Json(marker))
}
