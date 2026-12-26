//! The errors of the API: `{ code, message }` with the codes of the protocol.

use std::io;

use axum::http::StatusCode;
use pinohub_sync_protocol::api::code;
use server_kit::error::AppError;

pub(crate) fn folder_not_found() -> AppError {
    AppError::new(
        StatusCode::NOT_FOUND,
        code::FOLDER_NOT_FOUND,
        "同期フォルダが登録されていません",
    )
}

pub(crate) fn folder_missing() -> AppError {
    AppError::new(
        StatusCode::CONFLICT,
        code::FOLDER_MISSING,
        "共有にフォルダが見つかりません",
    )
}

pub(crate) fn overlap() -> AppError {
    AppError::new(
        StatusCode::CONFLICT,
        code::FOLDER_OVERLAP,
        "同期フォルダどうしを入れ子にはできません",
    )
}

pub(crate) fn name_taken() -> AppError {
    AppError::new(
        StatusCode::CONFLICT,
        code::NAME_TAKEN,
        "大文字と小文字のみ違う名前があります",
    )
}

pub(crate) fn stale() -> AppError {
    AppError::new(StatusCode::CONFLICT, code::STALE, "内容が変わりました")
}

pub(crate) fn not_found() -> AppError {
    AppError::new(StatusCode::NOT_FOUND, code::NOT_FOUND, "見つかりません")
}

pub(crate) fn bad_request(message: impl Into<String>) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, code::BAD_REQUEST, message)
}

pub(crate) fn hash_mismatch() -> AppError {
    AppError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        code::HASH_MISMATCH,
        "受け取った内容が一致しません",
    )
}

pub(crate) fn storage_unavailable() -> AppError {
    AppError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        code::STORAGE_UNAVAILABLE,
        "共有の保存先に接続できません",
    )
}

pub(crate) fn insufficient_storage() -> AppError {
    AppError::new(
        StatusCode::INSUFFICIENT_STORAGE,
        code::INSUFFICIENT_STORAGE,
        "サーバーの空き容量が足りません",
    )
}

/// Inside the server only: what an operation which failed so is answered says why.
pub(crate) const PERMISSION: &str = "permission_denied";

/// A file operation which failed.
pub(crate) fn io(error: io::Error) -> AppError {
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => insufficient_storage(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            tracing::error!("sync: not permitted: {error}");
            AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                PERMISSION,
                "サーバーのファイルを書き換えられません",
            )
        }
        _ => AppError::internal(error),
    }
}
