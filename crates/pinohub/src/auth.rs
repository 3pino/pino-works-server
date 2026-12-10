//! Who sent a request: the host's [`Identify`](crate::Identify) (whois on the tailnet), or in dev
//! mode `X-Dev-User` / `?dev_user=`. Every request also records the user (the list of friends).

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::Response;

use crate::db::now_ms;
use crate::error::{AppError, AppResult};
use crate::{Profile, SharedState};

pub const DEV_USER_HEADER: &str = "x-dev-user";
pub const DEV_DEFAULT_USER: &str = "dev@local";

/// The signed-in user, for the handlers.
#[derive(Debug, Clone)]
pub struct CurrentUser(pub Profile);

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<CurrentUser>()
            .cloned()
            .ok_or_else(|| AppError::unauthorized("認証されていません"))
    }
}

pub async fn middleware(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> AppResult<Response> {
    if req.method() == axum::http::Method::OPTIONS {
        return Ok(next.run(req).await);
    }
    let profile = if state.config.dev {
        dev_profile(&req)
    } else {
        // No way to tell users apart: refuse rather than let everyone be the same user
        let Some(identify) = &state.identify else {
            return Err(AppError::unauthorized("利用者を確認できません"));
        };
        identify(addr, req.headers())
            .await
            .map_err(AppError::internal)?
            .ok_or_else(|| AppError::unauthorized("Tailscale のユーザーを特定できません"))?
    };
    remember(&state, &profile).await?;
    req.extensions_mut().insert(CurrentUser(profile));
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

/// Dev mode: the `X-Dev-User` header, then `?dev_user=`.
fn dev_profile(req: &Request) -> Profile {
    let from_header = req
        .headers()
        .get(DEV_USER_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let from_query = || {
        req.uri().query().and_then(|q| {
            q.split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| *k == "dev_user")
                .map(|(_, v)| {
                    percent_encoding::percent_decode_str(v)
                        .decode_utf8_lossy()
                        .into_owned()
                })
        })
    };
    let login_name = from_header
        .or_else(from_query)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEV_DEFAULT_USER.to_owned());
    Profile {
        display_name: default_display_name(&login_name),
        login_name,
    }
}

/// `alice@github` -> `alice`.
pub fn default_display_name(login_name: &str) -> String {
    login_name
        .split('@')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(login_name)
        .to_owned()
}
