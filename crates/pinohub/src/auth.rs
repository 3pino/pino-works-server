//! Who sent a request: the host's [`Identify`](crate::Identify) (whois on the tailnet), or in dev
//! mode `X-Dev-User` / `?dev_user=` (server-kit's [`Auth`](server_kit::auth::Auth)). Every request
//! also records the user (the list of friends).

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use server_kit::auth;

use crate::db::now_ms;
use crate::error::AppResult;
use crate::{Profile, SharedState};

pub async fn middleware(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> AppResult<Response> {
    if auth::is_options(&req) {
        return Ok(next.run(req).await);
    }
    let profile = state.auth.profile(addr, &req).await?;
    remember(&state, &profile).await?;
    req.extensions_mut().insert(auth::CurrentUser(profile));
    Ok(next.run(req).await)
}

async fn remember(state: &SharedState, p: &Profile) -> Result<(), sqlx::Error> {
    let now = now_ms();
    sqlx::query(
        "INSERT INTO users (login_name, display_name, created_at, last_seen) VALUES (?, ?, ?, ?)
         ON CONFLICT(login_name) DO UPDATE SET display_name = excluded.display_name, last_seen = excluded.last_seen",
    )
    .bind(&p.login_name)
    .bind(&p.display_name)
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await?;
    Ok(())
}
