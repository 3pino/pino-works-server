//! `/api/messages`（メッセージ履歴）。

use axum::Json;
use axum::extract::{Query, State};
use disnans_shared::{Message, User};
use serde::{Deserialize, Serialize};
use server_kit::auth::CurrentUser;

use crate::chat;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use crate::store::messages;

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;
/// 検索語の最大文字数。
const MAX_QUERY_CHARS: usize = 200;

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    /// このメッセージ ID より古いものを返す。
    before: Option<String>,
    limit: Option<u32>,
}

/// A message in the history.
#[derive(Serialize)]
pub(crate) struct Listed {
    #[serde(flatten)]
    message: Message,
    /// The `client_id` of the send that made this message, on the requester's own messages only: how a client
    /// learns that a send it has no answer for was posted. Not named `client_id`, which released apps read
    /// as "still being sent".
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_client_id: Option<String>,
}

pub(crate) async fn list(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Vec<Listed>>> {
    let before = q.before.filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let list = messages::page(&state.pool, before.as_deref(), limit).await?;
    let own: Vec<String> = list
        .iter()
        .filter(|m| m.author_id == user.id)
        .map(|m| m.id.clone())
        .collect();
    let mut sent = messages::client_ids_of(&state.pool, &user.id, &own).await?;
    Ok(Json(
        list.into_iter()
            .map(|message| Listed {
                sent_client_id: sent.remove(&message.id),
                message,
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
pub(crate) struct Cancel {
    client_id: String,
}

#[derive(Serialize)]
pub(crate) struct Cancelled {
    /// The send had already become a message that is still there
    posted: bool,
}

/// Takes back a send the client has no answer for. Unless it was posted already, it never will be.
pub(crate) async fn cancel(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(body): Json<Cancel>,
) -> AppResult<Json<Cancelled>> {
    if body.client_id.is_empty() {
        return Err(AppError::bad_request_with(
            "empty_client_id",
            "client_id が空です",
        ));
    }
    let posted = chat::cancel_send(&state, &user.id, &body.client_id).await?;
    Ok(Json(Cancelled { posted }))
}

#[derive(Deserialize)]
pub(crate) struct SearchQuery {
    /// 検索語。空白で区切ると、すべての語を含むものを探す。大文字・小文字は区別しない。
    q: Option<String>,
    /// このメッセージ ID より古いものを返す（続きを読むとき）。
    before: Option<String>,
    limit: Option<u32>,
}

/// 本文の全文検索。新しい順に返す。
pub(crate) async fn search(
    State(state): State<SharedState>,
    Query(q): Query<SearchQuery>,
) -> AppResult<Json<Vec<Message>>> {
    let query = q.q.unwrap_or_default();
    let query = query.trim();
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(AppError::bad_request_with(
            "query_too_long",
            format!("検索語は {MAX_QUERY_CHARS} 文字までです"),
        ));
    }
    let before = q.before.filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let list = messages::search(&state.pool, query, before.as_deref(), limit).await?;
    Ok(Json(list))
}
