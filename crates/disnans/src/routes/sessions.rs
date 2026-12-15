//! `/api/sessions`（プラグインのセッション）。

use axum::Json;
use axum::extract::{Path, State};
use disnans_shared::{CreateSession, Session, UpdateSession};

use crate::chat::Actor;
use crate::error::AppResult;
use crate::sessions;
use crate::state::SharedState;
use disnans_shared::User;
use server_kit::auth::CurrentUser;

pub(crate) async fn create(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(req): Json<CreateSession>,
) -> AppResult<Json<Session>> {
    let actor = Actor {
        user: &user,
        conn: None,
    };
    Ok(Json(sessions::create(&state, &actor, req).await?))
}

pub(crate) async fn get(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<Json<Session>> {
    Ok(Json(sessions::get(&state, &id).await?))
}

pub(crate) async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateSession>,
) -> AppResult<Json<Session>> {
    Ok(Json(sessions::update(&state, &id, req).await?))
}
