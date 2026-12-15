//! REST と WebSocket で共通のエラー型（server-kit のもの。他のアプリと同じ `{ code, message }`。
//! 形は disnans-shared の `ApiError` と同じ）。

pub use server_kit::error::{AppError, AppResult};
