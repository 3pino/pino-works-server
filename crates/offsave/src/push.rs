//! pinohub の push 送信インターフェース。友達へのイベントを、ユーザーのデバイスの pinohub に渡す（Google の FCM の代わり）。
//!
//! 今は 2 つの経路に同時に送る。
//!
//! - デバイスの WebSocket（`/api/ws/device`）に `ServerMsg::Event` を流す（これまでの経路。移行の間は残す）
//! - pinohub の push（[`PushSink`]）。pinohub が offsave のアプリに渡す
//!
//! アプリは、イベントの `id` から通知の ID を作るので、両方に届いても通知は 1 つにまとまる。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use offsave_core::protocol::Event;
use serde_json::{Value, json};

pub type PushFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// pinohub の push 送信トレイト（ホストが pinohub の `Pinohub::send` につなぐ）。
/// ログイン名のユーザーのすべてのデバイスに、`data` を `ttl` の間だけ保持して送る。
pub trait PushSink: Send + Sync {
    fn send(&self, login_name: String, data: Value, ttl: Duration) -> PushFuture;
    /// そのユーザーの 1 台（pinohub のデバイスの ID）にだけ送る（方針はデバイスごとなので）。
    fn send_to_device(
        &self,
        login_name: String,
        device: String,
        data: Value,
        ttl: Duration,
    ) -> PushFuture;
}

/// イベントを push で保持する時間（3pino Works の決まり: offsave の知らせは 1 日）。
pub const EVENT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// イベントを push に載せる形。`event` は WebSocket の `ServerMsg::Event` と同じ。
pub fn push_event(event: &Event) -> Value {
    json!({ "type": "event", "event": event })
}
