//! Messages from an app on a device to its part of the server, through the device's pinohub
//! (`{"type":"up","app":"offsave","data":{...}}` on the WebSocket).
//!
//! An app of the server registers a handler for its name ([`crate::Pinohub::on_up`]). The handler
//! gets who sent it (the user and the pinohub device) and answers with messages for that device
//! only, which go back through the usual delivery (kept until acked, for the reply's `ttl`).
//! pinohub on the device does not keep what goes up: an `up` that finds no connection is lost,
//! and the app sends it again (offsave's heartbeat comes every minute anyway).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// The longest app name in an `up` (the names are short: `offsave`, `disnans`).
pub const MAX_APP_LEN: usize = 32;

/// What a device's pinohub passed up for an app.
#[derive(Debug, Clone)]
pub struct UpRequest {
    /// The user, as the server knows them (Tailscale's login name).
    pub login_name: String,
    /// The pinohub device that sent it (the replies go to this one only).
    pub device: String,
    pub data: serde_json::Value,
}

/// A message back to the device that sent the `up`, for the same app.
#[derive(Debug, Clone)]
pub struct UpReply {
    pub data: serde_json::Value,
    /// How long it waits for the device if the connection drops before it arrives.
    pub ttl: Duration,
}

pub type UpFuture = Pin<Box<dyn Future<Output = Vec<UpReply>> + Send>>;
pub type UpHandler = Arc<dyn Fn(UpRequest) -> UpFuture + Send + Sync>;

/// The apps' handlers, by app name.
#[derive(Default)]
pub struct UpHandlers(RwLock<HashMap<String, UpHandler>>);

impl UpHandlers {
    pub fn set(&self, app: &str, handler: UpHandler) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(app.to_owned(), handler);
    }

    pub fn get(&self, app: &str) -> Option<UpHandler> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(app)
            .cloned()
    }
}
