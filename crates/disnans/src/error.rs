//! REST と WebSocket で共通のエラー型（server-kit のもの。形は disnans-shared の `ApiError` と同じ `{ code, message }`）。

pub use server_kit::error::{AppError, AppResult};
