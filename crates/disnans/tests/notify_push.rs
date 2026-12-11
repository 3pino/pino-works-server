//! 通知と既読の位置が、WebSocket と同時に pinohub の push にも渡ることの結合テスト。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TestServer;
use disnans_server::notify::{PushFuture, PushSink};
use disnans_shared::{ServerEvent, User};
use serde_json::{Value, json};

const ALICE: &str = "alice@test";
const BOB: &str = "bob@test";

fn is_notify(e: &ServerEvent) -> bool {
    matches!(e, ServerEvent::Notify { .. })
}

/// 渡されたものを覚えておく push の口（ログイン名・中身・保持する時間）。
#[derive(Default)]
struct Recorder(Mutex<Vec<(String, Value, Duration)>>);

impl PushSink for Recorder {
    fn send(&self, login_name: String, data: Value, ttl: Duration) -> PushFuture {
        self.0.lock().unwrap().push((login_name, data, ttl));
        Box::pin(async {})
    }
}

impl Recorder {
    /// `count` 件になるまで待って、取り出す。
    async fn take(&self, count: usize) -> Vec<(String, Value, Duration)> {
        for _ in 0..100 {
            if self.0.lock().unwrap().len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[tokio::test]
async fn a_mention_goes_to_the_websocket_and_to_push() {
    let rec = Arc::new(Recorder::default());
    let server = TestServer::start_with_push(rec.clone()).await;
    let mut alice = server.ws(ALICE).await;
    let bob_user: User = server.get_json(BOB, "/api/me").await;
    let mut bob = server.ws(BOB).await;

    alice.post(&format!("<@{}> 見て", bob_user.id)).await;

    // 古い経路（WebSocket）
    let message_id = match bob.recv_until(is_notify).await {
        ServerEvent::Notify { message_id, .. } => message_id.expect("message_id"),
        other => panic!("通知が来るはずでした: {other:?}"),
    };
    // push: ログイン名の宛先に、同じ message_id の通知（メンションは1時間保持）
    let sent = rec.take(1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (login, data, ttl) = &sent[0];
    assert_eq!(login, BOB);
    assert_eq!(
        *data,
        json!({
            "type": "notify",
            "user_id": bob_user.id,
            "title": "alice mentioned you",
            "body": "@bob 見て",
            "message_id": message_id,
            "sample": false,
        })
    );
    assert_eq!(*ttl, Duration::from_secs(60 * 60));
}

#[tokio::test]
async fn a_general_post_is_kept_shorter() {
    let rec = Arc::new(Recorder::default());
    let server = TestServer::start_with_push(rec.clone()).await;
    let mut alice = server.ws(ALICE).await;
    let _bob: User = server.get_json(BOB, "/api/me").await;

    alice.post("みなさん").await;

    let sent = rec.take(1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, BOB);
    assert_eq!(sent[0].1["title"], "alice");
    assert_eq!(sent[0].2, Duration::from_secs(10 * 60));
}

#[tokio::test]
async fn reading_goes_to_push_once_per_advance() {
    let rec = Arc::new(Recorder::default());
    let server = TestServer::start_with_push(rec.clone()).await;
    let mut alice = server.ws(ALICE).await;
    let bob_user: User = server.get_json(BOB, "/api/me").await;
    alice.post("one").await;
    let _ = rec.take(1).await; // 通知の分

    let messages = server.messages("").await;
    let id = messages.last().expect("message").id.clone();
    for _ in 0..2 {
        let res = server
            .put_json(BOB, "/api/me/read", &json!({ "message_id": id }))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success());
    }

    let sent = rec.take(1).await;
    // 2回目は位置が進まないので、送らない
    tokio::time::sleep(Duration::from_millis(200)).await;
    let more = rec.take(0).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(more.is_empty(), "{more:?}");
    assert_eq!(sent[0].0, BOB);
    assert_eq!(
        sent[0].1,
        json!({ "type": "read", "user_id": bob_user.id, "last_read_id": id })
    );
    assert_eq!(sent[0].2, Duration::from_secs(24 * 60 * 60));
}

#[tokio::test]
async fn the_sample_goes_to_push_too() {
    let rec = Arc::new(Recorder::default());
    let server = TestServer::start_with_push(rec.clone()).await;
    let _alice = server.ws(ALICE).await;

    let res = server
        .http
        .post(server.url("/api/notify/sample"))
        .header("X-Dev-User", ALICE)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);

    let sent = rec.take(1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, ALICE);
    assert_eq!(sent[0].1["sample"], true);
    assert_eq!(sent[0].2, Duration::from_secs(60));
}

#[tokio::test]
async fn without_push_nothing_changes() {
    // 口が無いサーバー（これまでどおり）。通知は WebSocket にだけ流れる
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    let bob_user: User = server.get_json(BOB, "/api/me").await;
    let mut bob = server.ws(BOB).await;
    alice.post(&format!("<@{}> 見て", bob_user.id)).await;
    assert!(matches!(
        bob.recv_until(is_notify).await,
        ServerEvent::Notify { .. }
    ));
}
