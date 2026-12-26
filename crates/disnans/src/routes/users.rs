//! `/api/me`、`/api/me/prefs`、`/api/users`、`/api/avatars`。

use axum::Json;
use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use disnans_shared::{ServerEvent, UpdateMe, User};
use tokio::io::AsyncWriteExt;

use crate::avatars;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use crate::store::{prefs, users};
use server_kit::auth::CurrentUser;

/// 表示名の最大文字数。
const MAX_DISPLAY_NAME_CHARS: usize = 32;

/// 設定（`/api/me/prefs`）の JSON の最大バイト数。
pub(crate) const MAX_PREFS_BYTES: usize = 64 * 1024;

pub(crate) async fn me(CurrentUser(user): CurrentUser<User>) -> Json<User> {
    Json(user)
}

pub(crate) async fn update_me(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(req): Json<UpdateMe>,
) -> AppResult<Json<User>> {
    let name = req.display_name.trim();
    if name.is_empty() || name.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(AppError::bad_request_with(
            "invalid_display_name",
            format!("表示名は 1〜{MAX_DISPLAY_NAME_CHARS} 文字にしてください"),
        ));
    }

    let _guard = state.write_lock().await;
    let user = users::update_display_name(&state.pool, &user.id, name)
        .await?
        .ok_or_else(|| AppError::not_found("ユーザーが見つかりません"))?;
    state
        .hub
        .broadcast(&ServerEvent::UserUpdated { user: user.clone() });
    Ok(Json(user))
}

/// 自分の設定。まだ保存していなければ空のオブジェクト。
pub(crate) async fn get_prefs(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
) -> AppResult<Json<serde_json::Value>> {
    let saved = prefs::get(&state.pool, &user.id).await?;
    // 壊れたものが入っていても、空として扱う（次の保存で直る）
    let value = saved
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    Ok(Json(value))
}

/// 自分の設定をまるごと置き換え、自分のすべての接続（他のデバイス）に `prefs.updated` を送る。
pub(crate) async fn put_prefs(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(value): Json<serde_json::Value>,
) -> AppResult<Json<serde_json::Value>> {
    if !value.is_object() {
        return Err(AppError::bad_request_with(
            "invalid_prefs",
            "設定は JSON のオブジェクトにしてください",
        ));
    }
    let json = serde_json::to_string(&value).map_err(AppError::internal)?;
    if json.len() > MAX_PREFS_BYTES {
        return Err(AppError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "prefs_too_large",
            format!("設定は {} KB までです", MAX_PREFS_BYTES / 1024),
        ));
    }

    let _guard = state.write_lock().await;
    prefs::set(&state.pool, &user.id, &json).await?;
    state.hub.send_to_user(
        &user.id,
        &ServerEvent::PrefsUpdated {
            prefs: value.clone(),
        },
    );
    Ok(Json(value))
}

pub(crate) async fn list(State(state): State<SharedState>) -> AppResult<Json<Vec<User>>> {
    Ok(Json(users::list(&state.pool).await?))
}

/// アバターの設定（multipart、フィールド名 `file`）。一時ファイルに書いてから変換する。
pub(crate) async fn upload_avatar(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    mut multipart: Multipart,
) -> AppResult<Json<User>> {
    while let Some(mut field) = multipart.next_field().await.map_err(bad_multipart)? {
        if field.name() != Some("file") {
            continue;
        }
        let tmp = state
            .config
            .tmp_dir()
            .join(format!("avatar-{}", db::new_id()));
        let written = async {
            let mut out = tokio::fs::File::create(&tmp).await?;
            let mut size = 0;
            while let Some(chunk) = field.chunk().await.map_err(bad_multipart)? {
                size += chunk.len();
                if size > avatars::MAX_UPLOAD_BYTES {
                    return Err(avatars::too_large());
                }
                out.write_all(&chunk).await?;
            }
            out.flush().await?;
            AppResult::Ok(())
        }
        .await;
        if let Err(err) = written {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err);
        }
        return Ok(Json(avatars::set(&state, &user, tmp).await?));
    }
    Err(AppError::bad_request_with(
        "missing_file",
        "フィールド `file` がありません",
    ))
}

/// 自分で設定したアバターを消し、Tailscale のプロフィール画像に戻す。
pub(crate) async fn delete_avatar(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
) -> AppResult<Json<User>> {
    Ok(Json(avatars::clear(&state, &user).await?))
}

/// アバターの画像（WebP）。ID は設定し直すたびに変わるので、長くキャッシュしてよい。
pub(crate) async fn avatar(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<Response> {
    let not_found = || AppError::not_found("アバターが見つかりません");
    if !avatars::is_valid_file_id(&id) {
        return Err(not_found());
    }
    let data = match tokio::fs::read(avatars::avatar_path(&state.config, &id)).await {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(not_found()),
        Err(err) => return Err(err.into()),
    };
    let mut res = data.into_response();
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(res)
}

fn bad_multipart(err: axum::extract::multipart::MultipartError) -> AppError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return avatars::too_large();
    }
    tracing::warn!("could not read the upload: {err}");
    AppError::bad_request_with("invalid_upload", "アップロードを受信できませんでした")
}
