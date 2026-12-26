//! The REST error of every app: an HTTP status and `{ code, message }`.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

#[derive(Debug)]
pub struct AppError {
    pub status: StatusCode,
    /// A short code for programs (`not_found`, ...).
    pub code: &'static str,
    /// For people.
    pub message: String,
    /// Why the request was refused before it reached the app (`not_tailnet`, ...), so that a client can say who
    /// has to act. A fixed word: nothing about the user, the device or the server's state goes in it.
    pub reason: Option<&'static str>,
}

pub type AppResult<T> = Result<T, AppError>;

/// The body of an error (`{ code, message }`, and `reason` where there is one; disnans' `ApiError` has the
/// first two).
#[derive(Serialize)]
struct Body<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl AppError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            reason: None,
        }
    }

    pub fn with_reason(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }

    /// 400 with the code `bad_request`.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    /// 400 with a code of its own (`name_taken`, ...).
    pub fn bad_request_with(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    /// 内部エラー。詳細はログにだけ出し、クライアントには伝えない。
    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!("内部エラー: {err}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "サーバー内部でエラーが発生しました",
        )
    }
}

impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        Self::internal(err)
    }
}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::internal(err)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let body = Body {
            code: self.code,
            message: &self.message,
            reason: self.reason,
        };
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn the_body_is_code_and_message() {
        let res = AppError::bad_request_with("name_taken", "使われています").into_response();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "code": "name_taken", "message": "使われています" })
        );
    }

    #[tokio::test]
    async fn a_reason_is_added_beside_code_and_message() {
        let res = AppError::unauthorized("x")
            .with_reason("not_tailnet")
            .into_response();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "code": "unauthorized", "message": "x", "reason": "not_tailnet" })
        );
    }

    #[test]
    fn internal_errors_hide_the_details() {
        let e = AppError::internal("disk on fire");
        assert_eq!(e.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!e.message.contains("disk"));
    }
}
