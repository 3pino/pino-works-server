//! The REST error type: `{ code, message }` with an HTTP status (server-kit's, shared with the other apps).

pub use server_kit::error::{AppError, AppResult};
