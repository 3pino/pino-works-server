//! REST と、デバイスの WebSocket の結合テスト（開発モードのサーバーを in-process で起動する）。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use offsave_core::intervals::Segment;
use offsave_core::protocol::{
    DeviceFlags, DeviceMsg, Event, EventKind, Friend, FriendState, KeyLabel, Policy, ServerMsg,
    UserStatus,
};
use offsave_server::db::now_ms;
use offsave_server::testing::DevServer;
use offsave_server::watchdog;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

struct Client<'a> {
    server: &'a DevServer,
    http: reqwest::Client,
    user: &'static str,
}

impl<'a> Client<'a> {
    fn new(server: &'a DevServer, user: &'static str) -> Self {
        Self {
            server,
            http: reqwest::Client::new(),
            user,
        }
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self
            .http
            .request(method, self.server.url(&format!("/api{path}")))
            .header("x-dev-user", self.user);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Method::GET, path, None).await
    }
    /// JSON でない応答（画像）: (状態, Content-Type, 本文)
    async fn get_raw(&self, path: &str) -> (u16, String, Vec<u8>) {
        let res = self
            .http
            .get(self.server.url(&format!("/api{path}")))
            .header("x-dev-user", self.user)
            .send()
            .await
            .unwrap();
        let code = res.status().as_u16();
        let ct = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
        (code, ct, res.bytes().await.unwrap().to_vec())
    }
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::POST, path, Some(body)).await
    }
    async fn put(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::PUT, path, Some(body)).await
    }
    async fn delete(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Method::DELETE, path, None).await
    }

    async fn id(&self) -> String {
        self.get("/me").await.1["user"]["id"].as_str().unwrap().to_owned()
    }

    async fn status(&self, user_id: &str) -> UserStatus {
        let (code, v) = self.get(&format!("/users/{user_id}/status")).await;
        assert_eq!(code, 200, "{v}");
        serde_json::from_value(v).unwrap()
    }

    /// デバイスを登録して WebSocket につなぐ。
    async fn device(&self, name: &str) -> Device {
        let (code, v) = self
            .post("/devices", json!({ "name": name, "platform": "android" }))
            .await;
        assert_eq!(code, 200, "{v}");
        let id = v["device"]["id"].as_str().unwrap().to_owned();
        let token = v["token"].as_str().unwrap().to_owned();
        let mut req = self.server.ws_url("/api/ws/device", self.user).into_client_request().unwrap();
        req.headers_mut().insert("x-device-token", token.parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        Device { id, token, ws }
    }
}

struct Device {
    id: String,
    #[allow(dead_code)]
    token: String,
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Device {
    async fn send(&mut self, msg: &DeviceMsg) {
        self.ws
            .send(Message::Text(serde_json::to_string(msg).unwrap().into()))
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> ServerMsg {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), self.ws.next())
                .await
                .expect("サーバーからの応答がありません")
                .unwrap()
                .unwrap();
            if let Message::Text(t) = m {
                return serde_json::from_str(&t).unwrap();
            }
        }
    }

    async fn heartbeat(&mut self, flags: DeviceFlags) -> Policy {
        self.send(&DeviceMsg::Heartbeat {
            flags,
            foreground: Some("android:com.example.game".into()),
            app_version: "0.1.0".into(),
            last_event_id: None,
        })
        .await;
        loop {
            if let ServerMsg::Policy(p) = self.recv().await {
                return p;
            }
        }
    }

    /// 方針の更新は非同期にも届くので、条件を満たす方針が来るまでハートビートを送る。
    async fn heartbeat_until(&mut self, flags: DeviceFlags, ok: impl Fn(&Policy) -> bool) -> Policy {
        for _ in 0..20 {
            let p = self.heartbeat(flags.clone()).await;
            if ok(&p) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("条件を満たす方針が来ません");
    }

    async fn next_event(&mut self) -> Event {
        loop {
            if let ServerMsg::Event { event } = self.recv().await {
                return event;
            }
        }
    }
}

fn protected() -> DeviceFlags {
    DeviceFlags {
        accessibility: true,
        device_admin: true,
        battery_unrestricted: true,
        paused: false,
    }
}

fn game_rule(seconds: u32) -> Value {
    json!({
        "name": "ゲーム",
        "targets": [{ "label": "ゲーム", "keys": ["android:com.example.game"] }],
        "limits": [{ "type": "daily_total", "seconds": seconds }],
    })
}

/// alice と bob を友達にする。
async fn make_friends(a: &Client<'_>, b: &Client<'_>) -> (String, String) {
    let (a_id, b_id) = (a.id().await, b.id().await);
    let (code, v) = a.post("/friends", json!({ "login_name": b.user })).await;
    assert_eq!(code, 200, "{v}");
    let (code, _) = b.post(&format!("/friends/{a_id}/accept"), json!({})).await;
    assert_eq!(code, 200);
    (a_id, b_id)
}

#[tokio::test]
async fn friend_request_and_accept() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, b_id) = (alice.id().await, bob.id().await);

    // 相手が先にアプリを開いていないと申請できない
    let (code, _) = alice.post("/friends", json!({ "login_name": "nobody@t" })).await;
    assert_eq!(code, 404);

    alice.post("/friends", json!({ "login_name": "bob@t" })).await;
    let friends: Vec<Friend> = serde_json::from_value(alice.get("/friends").await.1).unwrap();
    assert_eq!(friends[0].state, FriendState::PendingOut);
    let friends: Vec<Friend> = serde_json::from_value(bob.get("/friends").await.1).unwrap();
    assert_eq!(friends[0].state, FriendState::PendingIn);

    // 申請した本人は承認できない
    let (code, _) = alice.post(&format!("/friends/{b_id}/accept"), json!({})).await;
    assert_eq!(code, 404);
    let (code, _) = bob.post(&format!("/friends/{a_id}/accept"), json!({})).await;
    assert_eq!(code, 200);
    let friends: Vec<Friend> = serde_json::from_value(alice.get("/friends").await.1).unwrap();
    assert_eq!(friends[0].state, FriendState::Accepted);
}

#[tokio::test]
async fn permissions_on_rules_and_status() {
    let s = DevServer::start().await;
    let (alice, bob, carol) = (
        Client::new(&s, "alice@t"),
        Client::new(&s, "bob@t"),
        Client::new(&s, "carol@t"),
    );
    let (a_id, _) = make_friends(&alice, &bob).await;
    carol.id().await;

    // 友達でなければ見られない・足せない
    assert_eq!(carol.get(&format!("/users/{a_id}/status")).await.0, 403);
    assert_eq!(carol.post(&format!("/users/{a_id}/rules"), game_rule(60)).await.0, 403);

    // 友達（bob）が alice のルールを決める
    let (code, rule) = bob.post(&format!("/users/{a_id}/rules"), game_rule(3600)).await;
    assert_eq!(code, 200, "{rule}");
    let rule_id = rule["id"].as_str().unwrap().to_owned();

    // 本人は、緩める変更・削除はできない（友達だけ）。厳しくする変更はできる
    assert_eq!(alice.put(&format!("/rules/{rule_id}"), game_rule(7200)).await.0, 403);
    assert_eq!(alice.delete(&format!("/rules/{rule_id}")).await.0, 403);
    let stricter = alice.put(&format!("/rules/{rule_id}"), game_rule(1800)).await;
    assert_eq!(stricter.0, 200, "{}", stricter.1);
    let mut renamed = game_rule(1800);
    renamed["name"] = json!("名前だけ変えた");
    renamed["targets"] = json!([{ "label": "ゲーム", "keys": ["android:com.example.game"] }, { "label": "もう一つ", "keys": ["android:com.other"] }]);
    assert_eq!(alice.put(&format!("/rules/{rule_id}"), renamed).await.0, 200);
    // 変更は友達に通知される
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::RuleChanged && e.message.contains("変更")));
    // 友達が元の強さに戻す
    assert_eq!(bob.put(&format!("/rules/{rule_id}"), game_rule(3600)).await.0, 200);
    assert_eq!(
        alice
            .post(&format!("/users/{a_id}/overrides"), json!({ "date": "2099-01-01" }))
            .await
            .0,
        403
    );

    // 本人でも、自分に新しいルールを足すのはよい（厳しくする方向）
    let mut own = game_rule(600);
    own["targets"] = json!([{ "label": "動画", "keys": ["android:com.example.video"] }]);
    assert_eq!(alice.post(&format!("/users/{a_id}/rules"), own).await.0, 200);
    // すでにルールにあるアプリを、もう 1 つのルールに入れることはできない
    assert_eq!(alice.post(&format!("/users/{a_id}/rules"), game_rule(600)).await.0, 400);

    // 不正なルールは弾く
    let (code, _) = bob
        .post(
            &format!("/users/{a_id}/rules"),
            json!({ "name": "x", "targets": [{"label":"a","keys":["bad key"]}], "limits": [{"type":"daily_total","seconds":1}] }),
        )
        .await;
    assert_eq!(code, 400);
    // 制限が 1 つもないルールも弾く
    let (code, _) = bob
        .post(
            &format!("/users/{a_id}/rules"),
            json!({ "name": "x", "targets": [{"label":"a","keys":["android:a"]}], "limits": [] }),
        )
        .await;
    assert_eq!(code, 400);

    // 友達は変更・削除でき、オーバーライドも作れる
    assert_eq!(bob.put(&format!("/rules/{rule_id}"), game_rule(7200)).await.0, 200);
    let (code, o) = bob
        .post(&format!("/users/{a_id}/overrides"), json!({ "date": "2099-01-01", "rule_id": rule_id }))
        .await;
    assert_eq!(code, 200, "{o}");
    assert_eq!(bob.post(&format!("/users/{a_id}/overrides"), json!({ "date": "2000-01-01" })).await.0, 400);

    let status = bob.status(&a_id).await;
    assert_eq!(status.rules.len(), 2);
    assert_eq!(status.overrides.len(), 1);
    assert_eq!(status.rules[0].author.login_name, "bob@t");

    assert_eq!(bob.delete(&format!("/rules/{rule_id}")).await.0, 200);
}

#[tokio::test]
async fn dissolving_friendship_removes_that_friends_rules() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, b_id) = make_friends(&alice, &bob).await;
    bob.post(&format!("/users/{a_id}/rules"), game_rule(60)).await;
    assert_eq!(alice.status(&a_id).await.rules.len(), 1);

    // 本人から一方的に解消できる
    assert_eq!(alice.delete(&format!("/friends/{b_id}")).await.0, 200);
    assert_eq!(alice.status(&a_id).await.rules.len(), 0);
    assert_eq!(bob.get(&format!("/users/{a_id}/status")).await.0, 403);
    // 解消のイベントは両方に残る
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::FriendRemoved));
}

#[tokio::test]
async fn heartbeat_returns_policy_and_usage_is_aggregated_across_devices() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    bob.post(&format!("/users/{a_id}/rules"), game_rule(120)).await;

    let mut phone = alice.device("phone").await;
    let mut tablet = alice.device("tablet").await;
    let policy = phone.heartbeat(protected()).await;
    assert_eq!(policy.rules.len(), 1);
    assert_eq!(policy.clock.utc_offset_min, 540);

    // 電話 60 秒、タブレット 60 秒（30 秒重なる）→ 合計 90 秒
    let now = now_ms();
    let seg = |start: i64, end: i64| offsave_core::intervals::Segment {
        key: "android:com.example.game".into(),
        start,
        end,
    };
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![seg(now - 90_000, now - 30_000)],
            labels: vec![
                KeyLabel { key: "android:com.example.game".into(), label: "ゲーム".into() },
                // 不正な識別子の名前は捨てられる
                KeyLabel { key: "bad key".into(), label: "x".into() },
            ],
        })
        .await;
    tablet.send(&DeviceMsg::Usage { segments: vec![seg(now - 60_000, now)], labels: vec![] }).await;
    // 不正な区間（未来・長すぎ）は捨てられる
    tablet
        .send(&DeviceMsg::Usage { segments: vec![seg(now + 3_600_000, now + 3_700_000)], labels: vec![] })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let status = bob.status(&a_id).await;
    assert_eq!(status.rules[0].used_seconds, 90);
    assert_eq!(status.usage_today[0].seconds, 90);
    assert_eq!(
        status.labels,
        vec![KeyLabel { key: "android:com.example.game".into(), label: "ゲーム".into() }]
    );
    assert_eq!(status.devices.len(), 2);
    assert_eq!(status.devices[0].state, "online");
    assert!(status.devices[0].flags.protected());

    // タブレットには、電話の分が「ほかのデバイス」として渡る
    let policy = tablet.heartbeat(protected()).await;
    let others: i64 = policy.others.iter().map(|s| s.end - s.start).sum();
    assert_eq!(others, 60_000);
}

#[tokio::test]
async fn unlock_notifies_friend_with_reason_and_updates_policy() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let mut alice_phone = alice.device("phone").await;
    let mut bob_phone = bob.device("phone").await;
    alice_phone.heartbeat(protected()).await;
    bob_phone.heartbeat(protected()).await;

    let now = now_ms();
    alice_phone
        .send(&DeviceMsg::Unlock {
            reason: "  明日の授業の資料を調べるため  ".into(),
            started_at: now,
            until: now + 15 * 60_000,
        })
        .await;
    // 友達の端末に、理由が本文のイベントが届く
    let event = loop {
        let e = bob_phone.next_event().await;
        if e.kind != EventKind::DeviceAdded {
            break e;
        }
    };
    assert_eq!(event.kind, EventKind::TempUnlock);
    assert_eq!(event.message, "明日の授業の資料を調べるため");
    assert_eq!(event.user.login_name, "alice@t");
    // 本人のデバイスにも新しい方針（解除の終わり）が届く
    loop {
        if let ServerMsg::Policy(p) = alice_phone.recv().await {
            assert_eq!(p.unlock_until, now + 15 * 60_000);
            break;
        }
    }
    assert_eq!(bob.status(&a_id).await.unlock_until, now + 15 * 60_000);

    // 長すぎる解除・理由なしは受け付けない
    alice_phone
        .send(&DeviceMsg::Unlock { reason: "x".into(), started_at: now, until: now + 3_600_000 })
        .await;
    assert!(matches!(alice_phone.recv().await, ServerMsg::Error { .. }));
    alice_phone
        .send(&DeviceMsg::Unlock { reason: "  ".into(), started_at: now, until: now + 60_000 })
        .await;
    assert!(matches!(alice_phone.recv().await, ServerMsg::Error { .. }));
}

#[tokio::test]
async fn rule_keeps_several_limits_with_weekdays() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;

    // 合計 1 時間、6:00–7:00 は禁止、平日は 15:00–23:00 も禁止
    let limits = json!([
        { "type": "daily_total", "seconds": 3600 },
        { "type": "window", "days": 127, "start_min": 360, "end_min": 420 },
        { "type": "window", "days": 31, "start_min": 900, "end_min": 1380 },
    ]);
    let (code, body) = bob
        .post(
            &format!("/users/{a_id}/rules"),
            json!({ "name": "ゲーム", "targets": [{"label":"a","keys":["android:a"]}], "limits": limits }),
        )
        .await;
    assert_eq!(code, 200);
    // days を省略した合計は「毎日」になる
    assert_eq!(body["limits"][0], json!({ "type": "daily_total", "days": 127, "seconds": 3600 }));

    let status: UserStatus = serde_json::from_value(alice.get(&format!("/users/{a_id}/status")).await.1).unwrap();
    assert_eq!(status.rules[0].rule.limits.len(), 3);

    // 曜日が空の制限は弾く
    let (code, _) = bob
        .post(
            &format!("/users/{a_id}/rules"),
            json!({ "name": "x", "targets": [{"label":"b","keys":["android:b"]}], "limits": [{"type":"window","days":0,"start_min":0,"end_min":60}] }),
        )
        .await;
    assert_eq!(code, 400);
}

#[tokio::test]
async fn resent_unlock_is_notified_only_once() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    // 届いたか分からないため、デバイスは同じ解除を再送する
    let now = now_ms();
    let unlock = DeviceMsg::Unlock {
        reason: "調べ物".into(),
        started_at: now,
        until: now + 15 * 60_000,
    };
    phone.send(&unlock).await;
    phone.send(&unlock).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert_eq!(events.iter().filter(|e| e.kind == EventKind::TempUnlock).count(), 1);
}

#[tokio::test]
async fn a_renamed_device_has_the_new_name_in_the_list_and_the_records() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (alice_id, _) = make_friends(&alice, &bob).await;
    let phone = alice.device("phone").await;
    let path = format!("/devices/{}/name", phone.id);

    // only the owner
    let (code, v) = bob.put(&path, json!({ "name": "pixel" })).await;
    assert_eq!(code, 404, "{v}");
    let (code, v) = alice.put(&path, json!({ "name": "  " })).await;
    assert_eq!(code, 400, "{v}");
    let (code, v) = alice.put(&path, json!({ "name": "pixel" })).await;
    assert_eq!(code, 200, "{v}");

    assert_eq!(bob.status(&alice_id).await.devices[0].name, "pixel");
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    let added = events
        .iter()
        .find(|e| e.kind == EventKind::DeviceAdded)
        .unwrap();
    assert_eq!(added.device_name.as_deref(), Some("pixel"));
    assert_eq!(added.message, "デバイス「pixel」（android）が追加されました");
}

#[tokio::test]
async fn client_reports_unsupported_browser_and_clock_skew() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;
    phone
        .send(&DeviceMsg::Report {
            kind: EventKind::UnsupportedBrowser,
            message: "対応していないブラウザ「X」".into(),
        })
        .await;
    phone
        .send(&DeviceMsg::Report { kind: EventKind::ClockSkew, message: "時計が 10 分ずれています".into() })
        .await;
    // デバイスから送れない種類（友達になりすました通知）は拒否する
    phone
        .send(&DeviceMsg::Report { kind: EventKind::DeviceOnline, message: "x".into() })
        .await;
    assert!(matches!(phone.recv().await, ServerMsg::Event { .. } | ServerMsg::Error { .. }));
    tokio::time::sleep(Duration::from_millis(300)).await;

    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::UnsupportedBrowser));
    assert!(events.iter().any(|e| e.kind == EventKind::ClockSkew));
    assert!(!events.iter().any(|e| e.kind == EventKind::DeviceOnline && e.message == "x"));
}

#[tokio::test]
async fn silent_device_is_reported_then_recovers() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    // 3 分以内なら何も起きない
    watchdog::tick(&s.state, now_ms() + 100_000).await.unwrap();
    // 4 分途絶えたら「疑い」になり、友達にイベントが行く
    watchdog::tick(&s.state, now_ms() + 240_000).await.unwrap();
    // 二重には通知しない
    watchdog::tick(&s.state, now_ms() + 300_000).await.unwrap();
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert_eq!(events.iter().filter(|e| e.kind == EventKind::DeviceOffline).count(), 1);

    // 戻ったら「再接続」が通知される
    phone.heartbeat(protected()).await;
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::DeviceOnline));
}

/// 新しいアプリが足す項目（`off_at`・`uptime_ms`）を付けたハートビート。起動した直後のもの。
async fn heartbeat_after_boot(phone: &mut Device, off_at: i64) {
    let mut msg = serde_json::to_value(DeviceMsg::Heartbeat {
        flags: protected(),
        foreground: None,
        app_version: "0.1.0".into(),
        last_event_id: None,
    })
    .unwrap();
    msg["off_at"] = json!(off_at);
    msg["uptime_ms"] = json!(0);
    phone.ws.send(Message::Text(msg.to_string().into())).await.unwrap();
    while !matches!(phone.recv().await, ServerMsg::Policy(_)) {}
}

/// alice についての、接続の状態のイベント（新しい順）。
async fn connection_events(viewer: &Client<'_>) -> Vec<(EventKind, String)> {
    let events: Vec<Event> = serde_json::from_value(viewer.get("/events").await.1).unwrap();
    events
        .into_iter()
        .filter(|e| matches!(e.kind, EventKind::DeviceOffline | EventKind::DeviceOnline))
        .map(|e| (e.kind, e.message))
        .collect()
}

#[tokio::test]
async fn power_off_is_shown_without_a_notification() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    let off_at = now_ms();
    let bye = json!({ "type": "bye", "reason": "shutdown" });
    phone.ws.send(Message::Text(bye.to_string().into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    watchdog::tick(&s.state, now_ms() + 1_000_000).await.unwrap();
    assert_eq!(bob.status(&a_id).await.devices[0].state, "off");
    assert!(connection_events(&bob).await.is_empty());

    // 起動して戻っても、知らせない
    heartbeat_after_boot(&mut phone, off_at).await;
    assert_eq!(bob.status(&a_id).await.devices[0].state, "online");
    assert!(connection_events(&bob).await.is_empty());
}

#[tokio::test]
async fn a_power_off_learned_later_replaces_the_no_contact_record() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    // 圏外で切ったので `bye` は届かず、「連絡なし」になる
    let off_at = now_ms();
    watchdog::tick(&s.state, now_ms() + 240_000).await.unwrap();
    assert_eq!(connection_events(&bob).await[0].0, EventKind::DeviceOffline);
    tokio::time::sleep(Duration::from_millis(20)).await;

    heartbeat_after_boot(&mut phone, off_at).await;
    let events = connection_events(&bob).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, EventKind::DeviceOnline);
    assert!(events[0].1.contains("電源オフでした"), "{events:?}");
}

#[tokio::test]
async fn usage_during_a_claimed_power_off_is_reported() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    let hour_ago = now_ms() - 3_600_000;
    sqlx::query("UPDATE devices SET last_seen = ? WHERE id = ?")
        .bind(hour_ago)
        .bind(&phone.id)
        .execute(&s.state.pool)
        .await
        .unwrap();
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![Segment {
                key: "android:com.example.game".into(),
                start: hour_ago + 600_000,
                end: hour_ago + 1_200_000,
            }],
            labels: vec![],
        })
        .await;
    heartbeat_after_boot(&mut phone, hour_ago).await;
    let events = connection_events(&bob).await;
    assert!(events.iter().any(|(_, m)| m.contains("使用の記録があります")), "{events:?}");
}

#[tokio::test]
async fn protection_loss_and_clean_shutdown() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut bob_phone = bob.device("phone").await;
    bob_phone.heartbeat(protected()).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    // Accessibility が外れたら、友達の端末にイベントが届く
    phone
        .heartbeat(DeviceFlags { accessibility: false, ..protected() })
        .await;
    let e = loop {
        let e = bob_phone.next_event().await;
        if e.kind != EventKind::DeviceAdded {
            break e;
        }
    };
    assert_eq!(e.kind, EventKind::ProtectionDisabled);
    assert!(e.message.contains("Accessibility"));

    // 正常終了ならウォッチドッグは通知しない
    phone.send(&DeviceMsg::Bye).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    watchdog::tick(&s.state, now_ms() + 1_000_000).await.unwrap();
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    // bob 自身の端末は途絶えた扱いになるので、alice についてのものだけを見る
    assert!(!events.iter().any(|e| e.kind == EventKind::DeviceOffline && e.user.login_name == "alice@t"));
}

#[tokio::test]
async fn anyone_changes_the_shared_apps_that_pause_protection_and_pausing_is_not_a_loss() {
    let s = DevServer::start().await;
    let (alice, bob, carol) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"), Client::new(&s, "carol@t"));
    let (a_id, b_id) = make_friends(&alice, &bob).await;
    let c_id = carol.id().await;
    let mut bob_phone = bob.device("phone").await;
    bob_phone.heartbeat(protected()).await;
    let mut phone = alice.device("phone").await;
    assert!(phone.heartbeat(protected()).await.pause_apps.is_empty());

    let pay = json!({ "add": ["android:jp.ne.paypay.android.app"] });
    // サイトや不正な識別子は不可
    assert_eq!(carol.post("/pause-apps", json!({ "add": ["domain:example.com"] })).await.0, 400);
    // 友達でない人も、本人も足せる。一覧は全員で 1 つ
    assert_eq!(carol.post("/pause-apps", pay).await.0, 200);
    phone.heartbeat_until(protected(), |p| p.pause_apps == ["android:jp.ne.paypay.android.app"]).await;
    assert_eq!(alice.status(&a_id).await.pause_apps.len(), 1);
    assert_eq!(bob.status(&b_id).await.pause_apps.len(), 1);
    // 友達でなくても、全員に通知される
    for c in [&alice, &bob, &carol] {
        let events: Vec<Event> = serde_json::from_value(c.get("/events").await.1).unwrap();
        assert!(events.iter().any(|e| e.kind == EventKind::RuleChanged
            && e.user.id == c_id
            && e.message.contains("監視を一時停止するアプリ")
            && e.message.contains("jp.ne.paypay.android.app")));
    }
    // 同じものを足し直しても、通知は増えない
    let count = |v: Value| -> usize {
        serde_json::from_value::<Vec<Event>>(v).unwrap().iter().filter(|e| e.message.contains("一時停止するアプリ")).count()
    };
    assert_eq!(alice.post("/pause-apps", json!({ "add": ["android:jp.ne.paypay.android.app"] })).await.0, 200);
    assert_eq!(count(bob.get("/events").await.1), 1);
    // ほかのアプリ向けの読み口
    let (code, shared) = carol.get("/shared-settings").await;
    assert_eq!(code, 200);
    assert_eq!(shared["pause_apps"], json!(["android:jp.ne.paypay.android.app"]));
    assert_eq!(shared["hidden"], json!([]));
    assert_eq!(bob.get("/pause-apps").await.1, json!(["android:jp.ne.paypay.android.app"]));

    // 一時停止中（Accessibility を自分で外した）は、監視が外れたとは見なさない
    phone.heartbeat(DeviceFlags { accessibility: false, paused: true, ..protected() }).await;
    phone.heartbeat(protected()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(!events.iter().any(|e| e.kind == EventKind::ProtectionDisabled));
    // でも、一時停止のふりをしない Accessibility の欠落は通知される
    phone.heartbeat(DeviceFlags { accessibility: false, ..protected() }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::ProtectionDisabled));

    // デバイスが一時停止と再開を友達に報告できる
    phone
        .send(&DeviceMsg::Report { kind: EventKind::ProtectionPaused, message: "PayPayのため、監視を一時停止しました".into() })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::ProtectionPaused));

    // 外すと、ポリシーからも消える（誰が外してもよい）
    assert_eq!(alice.post("/pause-apps", json!({ "remove": ["android:jp.ne.paypay.android.app"] })).await.0, 200);
    phone.heartbeat_until(protected(), |p| p.pause_apps.is_empty()).await;
    assert_eq!(count(carol.get("/events").await.1), 2);
}

#[tokio::test]
async fn a_blip_in_protection_is_not_reported_but_a_lasting_loss_is() {
    let s = DevServer::start_with(|c| c.protection_grace_ms = 700).await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;

    // アプリの更新などで一瞬外れてすぐ戻る。どちらも知らせない
    phone.heartbeat(DeviceFlags { accessibility: false, ..protected() }).await;
    phone.heartbeat(protected()).await;
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let kinds = |v: Value| -> Vec<EventKind> {
        serde_json::from_value::<Vec<Event>>(v).unwrap().into_iter().map(|e| e.kind).collect()
    };
    let seen = kinds(bob.get("/events").await.1);
    assert!(!seen.contains(&EventKind::ProtectionDisabled), "{seen:?}");
    assert!(!seen.contains(&EventKind::ProtectionRestored), "{seen:?}");

    // 猶予を超えて外れたままなら、知らせる。戻ったときも知らせる
    phone.heartbeat(DeviceFlags { accessibility: false, ..protected() }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!kinds(bob.get("/events").await.1).contains(&EventKind::ProtectionDisabled));
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(kinds(bob.get("/events").await.1).contains(&EventKind::ProtectionDisabled));
    phone.heartbeat(protected()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(kinds(bob.get("/events").await.1).contains(&EventKind::ProtectionRestored));
}

#[tokio::test]
async fn device_removal_is_reported_and_keeps_usage() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    bob.post(&format!("/users/{a_id}/rules"), game_rule(3600)).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;
    let now = now_ms();
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![offsave_core::intervals::Segment {
                key: "android:com.example.game".into(),
                start: now - 60_000,
                end: now,
            }],
            labels: vec![],
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(alice.delete(&format!("/devices/{}", phone.id)).await.0, 200);
    let status = bob.status(&a_id).await;
    assert!(status.devices.is_empty());
    // デバイスを消しても、その日の利用時間は減らない
    assert_eq!(status.rules[0].used_seconds, 60);
    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    assert!(events.iter().any(|e| e.kind == EventKind::DeviceRemoved));

    // 削除したデバイスのトークンでは、もう接続できない
    let mut req = s.ws_url("/api/ws/device", "alice@t").into_client_request().unwrap();
    req.headers_mut().insert("x-device-token", phone.token.parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
}

#[tokio::test]
async fn people_lists_users_who_are_not_yet_friends() {
    let s = DevServer::start().await;
    let (alice, bob, carol) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"), Client::new(&s, "carol@t"));
    let _ = carol.id().await;
    make_friends(&alice, &bob).await;

    let logins = |v: Value| -> Vec<String> {
        v.as_array().unwrap().iter().map(|u| u["login_name"].as_str().unwrap().to_owned()).collect()
    };
    // alice: bob はもう友達なので出ない。自分も出ない
    assert_eq!(logins(alice.get("/people").await.1), vec!["carol@t"]);
    // carol からは、alice と bob が見える
    assert_eq!(logins(carol.get("/people").await.1), vec!["alice@t", "bob@t"]);
    // 申請中の人も出ない
    assert_eq!(carol.post("/friends", json!({ "login_name": "alice@t" })).await.0, 200);
    assert_eq!(logins(carol.get("/people").await.1), vec!["bob@t"]);
}

#[tokio::test]
async fn a_friend_can_remove_a_device_but_a_stranger_cannot() {
    let s = DevServer::start().await;
    let (alice, bob, carol) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"), Client::new(&s, "carol@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let phone = alice.device("phone").await;

    assert_eq!(carol.delete(&format!("/devices/{}", phone.id)).await.0, 403);
    assert_eq!(bob.delete(&format!("/devices/{}", phone.id)).await.0, 200);
    assert!(bob.status(&a_id).await.devices.is_empty());
    // 本人にも、だれが消したかが届く
    let events: Vec<Event> = serde_json::from_value(alice.get("/events").await.1).unwrap();
    let removed = events.iter().find(|e| e.kind == EventKind::DeviceRemoved).unwrap();
    assert!(removed.message.contains("bob"), "{}", removed.message);
    // すでに消えたデバイスは、もう消せない
    assert_eq!(bob.delete(&format!("/devices/{}", phone.id)).await.0, 404);
}

#[tokio::test]
async fn app_icons_are_shared_and_sites_never_reach_private_hosts() {
    use base64::Engine as _;
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let mut phone = alice.device("phone").await;
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend_from_slice(&[1, 2, 3, 4]);
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    use offsave_core::protocol::KeyIcon;
    phone
        .send(&DeviceMsg::Icons {
            icons: vec![
                KeyIcon { key: "android:com.example.game".into(), png: b64(&png) },
                // PNG でない・サイトのキー・大きすぎるものは受け取らない
                KeyIcon { key: "android:com.example.bad".into(), png: b64(b"<svg/>") },
                KeyIcon { key: "domain:example.com".into(), png: b64(&png) },
                KeyIcon { key: "android:com.example.big".into(), png: b64(&[png.clone(), vec![0; 20_000]].concat()) },
            ],
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 友達でなくても、ログインしていれば取れる（アイコンは公開情報）
    let (code, ct, body) = bob.get_raw("/icons?key=android:com.example.game").await;
    assert_eq!((code, ct.as_str(), body), (200, "image/png", png));
    assert_eq!(bob.get_raw("/icons?key=android:com.example.bad").await.0, 404);
    assert_eq!(bob.get_raw("/icons?key=android:com.example.big").await.0, 404);
    // 内部向けの名前・ IP アドレスは、取りに行かずに 404
    for host in ["localhost", "127.0.0.1", "100.83.29.24", "printer.local"] {
        assert_eq!(bob.get_raw(&format!("/icons?key=domain:{host}")).await.0, 404, "{host}");
    }
    assert_eq!(bob.get_raw("/icons?key=nonsense").await.0, 400);
}

#[tokio::test]
async fn a_target_belongs_to_only_one_rule_and_the_name_is_optional() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let limit = json!([{ "type": "daily_total", "seconds": 3600 }]);
    let rule = |name: &str, label: &str, key: &str| {
        json!({ "name": name, "targets": [{ "label": label, "keys": [key] }], "limits": limit })
    };

    // 名前は空でよい（保存は空のまま）
    let (code, first) = bob.post(&format!("/users/{a_id}/rules"), rule("", "YouTube", "domain:youtube.com")).await;
    assert_eq!(code, 200, "{first}");
    assert_eq!(first["name"], "");

    // 同じサイトや、そのサブドメインを別のルールに入れることはできない
    for key in ["domain:youtube.com", "domain:m.youtube.com"] {
        let (code, v) = bob.post(&format!("/users/{a_id}/rules"), rule("別", "別", key)).await;
        assert_eq!(code, 400, "{key}: {v}");
        assert!(v["message"].as_str().unwrap().contains("YouTube"), "{v}");
    }
    let (code, second) = bob.post(&format!("/users/{a_id}/rules"), rule("", "Twitch", "android:tv.twitch")).await;
    assert_eq!(code, 200);
    // 変更でも同じ（自分自身の対象は、そのままでよい）
    let second_id = second["id"].as_str().unwrap();
    let (code, _) = bob.put(&format!("/rules/{second_id}"), rule("", "Twitch", "android:tv.twitch")).await;
    assert_eq!(code, 200);
    let (code, _) = bob.put(&format!("/rules/{second_id}"), rule("", "YouTube", "domain:youtube.com")).await;
    assert_eq!(code, 400);

    // デバイスへは、空の名前を対象から作った名前にして渡す
    let mut phone = alice.device("phone").await;
    let policy = phone.heartbeat(protected()).await;
    let names: Vec<_> = policy.rules.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["YouTube", "Twitch"]);
}

#[tokio::test]
async fn usage_history_by_day_and_by_hour_and_the_week_start_setting() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let stranger = Client::new(&s, "mallory@t");
    let (a_id, _) = make_friends(&alice, &bob).await;

    let status = alice.status(&a_id).await;
    assert_eq!(status.settings.week_start, 0);
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;
    // 今日の始まり（論理日）から 2 時間目に 10 分、昨日に 5 分
    let today = offsave_core::time::logical_day(now_ms(), &offsave_core::time::Clock::default());
    let seg = |start: i64, len: i64| offsave_core::intervals::Segment {
        key: "android:com.example.game".into(),
        start,
        end: start + len,
    };
    let two_hours = today.start + 2 * 3_600_000;
    // 今日の始まりから 2 時間目は未来になりうるので、明日にはならないように現在より前にする
    let at = two_hours.min(now_ms() - 11 * 60_000);
    let (today_start, yesterday_start) = (today.start, today.start - 86_400_000);
    let in_today = at >= today_start;
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![seg(at, 600_000), seg(yesterday_start + 3_600_000, 300_000)],
            labels: vec![],
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let from = offsave_core::time::format_date(offsave_core::time::parse_date(&today.date).unwrap() - 1);
    let (code, v) = bob.get(&format!("/users/{a_id}/usage?from={from}&days=2")).await;
    assert_eq!(code, 200, "{v}");
    let h: offsave_core::protocol::UsageHistory = serde_json::from_value(v).unwrap();
    assert!(!h.hourly);
    assert_eq!(h.buckets.len(), 2);
    assert_eq!(h.buckets[0].date, from);
    assert_eq!(h.buckets[0].items[0].seconds, 300);
    if in_today {
        assert_eq!(h.buckets[1].items[0].seconds, 600);
    }

    // 時間ごと: 24 個、昨日の 2 時間目に 5 分
    let (code, v) = bob.get(&format!("/users/{a_id}/usage?from={from}&hourly=true")).await;
    assert_eq!(code, 200, "{v}");
    let h: offsave_core::protocol::UsageHistory = serde_json::from_value(v).unwrap();
    assert!(h.hourly);
    assert_eq!(h.buckets.len(), 24);
    assert_eq!(h.buckets[1].items[0].seconds, 300);
    assert!(h.buckets[0].items.is_empty());

    // 見られるのは本人と友達だけ。日付や日数が変なときは弾く
    assert_eq!(stranger.get(&format!("/users/{a_id}/usage?from={from}")).await.0, 403);
    assert_eq!(bob.get(&format!("/users/{a_id}/usage?from=nope")).await.0, 400);
    assert_eq!(bob.get(&format!("/users/{a_id}/usage?from={from}&days=99")).await.0, 400);

    // 週の始まりは本人が変えられ、友達には通知されない（表示だけの設定）
    let events_before = bob.get("/events?limit=50").await.1.as_array().unwrap().len();
    let (code, v) = alice
        .put("/me/settings", json!({ "timezone": "Asia/Tokyo", "day_boundary_min": 240, "week_start": 6 }))
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(alice.status(&a_id).await.settings.week_start, 6);
    assert_eq!(bob.get("/events?limit=50").await.1.as_array().unwrap().len(), events_before);
    let (code, _) = alice
        .put("/me/settings", json!({ "timezone": "Asia/Tokyo", "day_boundary_min": 240, "week_start": 7 }))
        .await;
    assert_eq!(code, 400);
}

#[tokio::test]
async fn rule_usage_in_the_history_counts_overlapping_time_once() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let (code, rule) = bob
        .post(
            &format!("/users/{a_id}/rules"),
            json!({
                "name": "動画",
                "targets": [
                    { "label": "Firefox", "keys": ["android:org.mozilla.firefox"] },
                    { "label": "youtube.com", "keys": ["domain:youtube.com"] },
                ],
                "limits": [{ "type": "daily_total", "seconds": 3600 }],
            }),
        )
        .await;
    assert_eq!(code, 200, "{rule}");
    let rule_id = rule["id"].as_str().unwrap().to_owned();

    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;
    // 昨日の 1 時間目に、Firefox で YouTube を 10 分（アプリとサイトの区間が重なる）。さらに、同じ時間の続きで Firefox だけ 5 分
    let today = offsave_core::time::logical_day(now_ms(), &offsave_core::time::Clock::default());
    let start = today.start - 86_400_000 + 3_600_000;
    let seg = |key: &str, start: i64, len: i64| offsave_core::intervals::Segment {
        key: key.into(),
        start,
        end: start + len,
    };
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![
                seg("android:org.mozilla.firefox", start, 900_000),
                seg("domain:youtube.com", start, 600_000),
            ],
            labels: vec![],
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let from = offsave_core::time::format_date(offsave_core::time::parse_date(&today.date).unwrap() - 1);
    let (code, v) = bob.get(&format!("/users/{a_id}/usage?from={from}&days=1")).await;
    assert_eq!(code, 200, "{v}");
    let h: offsave_core::protocol::UsageHistory = serde_json::from_value(v).unwrap();
    // 識別子ごとはそれぞれ、15 分と 10 分。ルールは和集合なので 15 分（25 分ではない）
    let secs = |k: &str| h.buckets[0].items.iter().find(|i| i.key == k).unwrap().seconds;
    assert_eq!((secs("android:org.mozilla.firefox"), secs("domain:youtube.com")), (900, 600));
    assert_eq!(h.buckets[0].rules.len(), 1);
    assert_eq!((h.buckets[0].rules[0].rule_id.as_str(), h.buckets[0].rules[0].seconds), (rule_id.as_str(), 900));

    // 1 時間ごとも同じ
    let (_, v) = bob.get(&format!("/users/{a_id}/usage?from={from}&hourly=true")).await;
    let h: offsave_core::protocol::UsageHistory = serde_json::from_value(v).unwrap();
    assert_eq!(h.buckets[1].rules[0].seconds, 900);
    assert!(h.buckets[0].rules.is_empty());
}

#[tokio::test]
async fn pages_are_listed_by_title_for_friends_only() {
    use offsave_core::protocol::{PageSegment, PageUsage};
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let stranger = Client::new(&s, "mallory@t");
    let (a_id, _) = make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    phone.heartbeat(protected()).await;
    let today = offsave_core::time::logical_day(now_ms(), &offsave_core::time::Clock::default());
    let start = today.start - 86_400_000 + 3_600_000; // 昨日の 1 時間目
    let page = |key: &str, title: &str, start: i64, len: i64| PageSegment {
        key: key.into(),
        title: title.into(),
        start,
        end: start + len,
    };
    phone
        .send(&DeviceMsg::Pages {
            pages: vec![
                page("domain:youtube.com", "猫の動画 - YouTube", start, 600_000),
                // 同じ題名の重なりは 1 回だけ数える
                page("domain:youtube.com", "猫の動画 - YouTube", start + 300_000, 600_000),
                page("domain:youtube.com", "犬の動画 - YouTube", start + 900_000, 120_000),
                page("domain:example.com", "別のサイト", start, 60_000),
                // 不正なもの（題名が空・サイトでない・未来）は捨てられる
                page("domain:youtube.com", "  ", start, 60_000),
                page("android:com.example", "x", start, 60_000),
                page("domain:youtube.com", "未来", now_ms() + 3_600_000, 60_000),
            ],
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let from = offsave_core::time::format_date(offsave_core::time::parse_date(&today.date).unwrap() - 1);
    let path = format!("/users/{a_id}/pages?key=domain:youtube.com&date={from}");
    let (code, v) = bob.get(&path).await;
    assert_eq!(code, 200, "{v}");
    let pages: Vec<PageUsage> = serde_json::from_value(v).unwrap();
    assert_eq!(
        pages.iter().map(|p| (p.title.as_str(), p.seconds)).collect::<Vec<_>>(),
        vec![("猫の動画 - YouTube", 900), ("犬の動画 - YouTube", 120)]
    );
    // 1 時間に絞る（昨日の 1 時間目 = hour=1）。絞り込みの外は出ない
    let (_, v) = bob.get(&format!("{path}&hour=1")).await;
    assert_eq!(serde_json::from_value::<Vec<PageUsage>>(v).unwrap().len(), 2);
    let (_, v) = bob.get(&format!("{path}&hour=5")).await;
    assert!(v.as_array().unwrap().is_empty());
    // 友達でない人は見られない。サイト以外の識別子も弾く
    assert_eq!(stranger.get(&path).await.0, 403);
    assert_eq!(alice.get(&format!("/users/{a_id}/pages?key=android:x&date={from}")).await.0, 400);
}

#[tokio::test]
async fn hidden_list_is_one_for_everyone_and_adds_are_a_union() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, b_id) = make_friends(&alice, &bob).await;
    let path = "/hidden";

    assert!(alice.status(&a_id).await.hidden.is_empty());
    // 足す。同じものをもう一度足しても、重複しない（デバイスごとの古い一覧を和集合で引き取る）
    assert_eq!(alice.post(path, json!({ "add": ["android:a", "android:b"] })).await.0, 200);
    let (code, v) = alice.post(path, json!({ "add": ["android:b", "domain:c.com"] })).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v, json!(["android:a", "android:b", "domain:c.com"]));
    // 誰の状態を見ても、同じ一覧。友達も変えられる
    assert_eq!(bob.status(&a_id).await.hidden.len(), 3);
    assert_eq!(bob.status(&b_id).await.hidden.len(), 3);
    let (code, v) = bob.post(path, json!({ "remove": ["android:a"] })).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(alice.status(&a_id).await.hidden, vec!["android:b", "domain:c.com"]);
    // 変な識別子は弾く
    assert_eq!(alice.post(path, json!({ "add": [""] })).await.0, 400);
    // 友達には通知しない（表示だけの設定）
    assert!(bob.get("/events?limit=50").await.1.as_array().unwrap().iter().all(|e| e["kind"] != "rule_changed"));
}

#[tokio::test]
async fn device_token_must_match_user() {
    let s = DevServer::start().await;
    let alice = Client::new(&s, "alice@t");
    let phone = alice.device("phone").await;
    let mut req = s.ws_url("/api/ws/device", "mallory@t").into_client_request().unwrap();
    req.headers_mut().insert("x-device-token", phone.token.parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
    // トークンなしも拒否
    let req = s.ws_url("/api/ws/device", "alice@t").into_client_request().unwrap();
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
}

/// 渡されたものを覚えておく push の口（ログイン名・中身・保持する時間）。
#[derive(Default)]
struct Recorder(
    std::sync::Mutex<Vec<(String, Value, Duration)>>,
    std::sync::Mutex<Vec<(String, String, Value, Duration)>>,
);

impl offsave_server::push::PushSink for Recorder {
    fn send(&self, login_name: String, data: Value, ttl: Duration) -> offsave_server::push::PushFuture {
        self.0.lock().unwrap().push((login_name, data, ttl));
        Box::pin(async {})
    }

    fn send_to_device(&self, login_name: String, device: String, data: Value, ttl: Duration) -> offsave_server::push::PushFuture {
        self.1.lock().unwrap().push((login_name, device, data, ttl));
        Box::pin(async {})
    }
}

#[tokio::test]
async fn events_go_to_the_friends_pinohub_too() {
    let rec = std::sync::Arc::new(Recorder::default());
    let s = DevServer::start_with_push(rec.clone()).await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut alice_phone = alice.device("phone").await;
    alice_phone.heartbeat(protected()).await;
    rec.0.lock().unwrap().clear();

    let now = now_ms();
    alice_phone
        .send(&DeviceMsg::Unlock { reason: "調べもの".into(), started_at: now, until: now + 60_000 })
        .await;
    alice_phone.heartbeat(protected()).await;

    let sent = std::mem::take(&mut *rec.0.lock().unwrap());
    // 友達（bob）にだけ、1 日保持で。本人（alice）には送らない
    let unlock: Vec<_> = sent
        .iter()
        .filter(|(_, d, _)| d["event"]["kind"] == json!(EventKind::TempUnlock))
        .collect();
    assert_eq!(unlock.len(), 1, "{sent:?}");
    let (login, data, ttl) = unlock[0];
    assert_eq!(login, "bob@t");
    assert_eq!(data["type"], "event");
    assert_eq!(data["event"]["message"], "調べもの");
    assert_eq!(data["event"]["user"]["login_name"], "alice@t");
    let _: Event = serde_json::from_value(data["event"].clone()).expect("WebSocket と同じ Event の形");
    assert_eq!(*ttl, Duration::from_secs(24 * 60 * 60));
    assert!(sent.iter().all(|(login, _, _)| login != "alice@t"), "{sent:?}");
}

#[tokio::test]
async fn a_device_talks_through_pinohub_and_gets_policy_changes_there() {
    use offsave_server::up;

    let rec = std::sync::Arc::new(Recorder::default());
    let s = DevServer::start_with_push(rec.clone()).await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    // A device registered over HTTP that never opens its own WebSocket
    let (code, v) = alice
        .post(
            "/devices",
            json!({ "name": "phone", "platform": "android" }),
        )
        .await;
    assert_eq!(code, 200, "{v}");
    let token = v["token"].as_str().unwrap().to_owned();
    let heartbeat = |token: &str| {
        json!({
            "token": token,
            "msg": DeviceMsg::Heartbeat {
                flags: protected(),
                foreground: None,
                app_version: "0.1.0".into(),
                last_event_id: None,
            },
        })
    };

    // The reply is the same ServerMsg as on the WebSocket, with the request's ref
    let mut first = heartbeat(&token);
    first["ref"] = json!(7);
    let replies = up::handle(&s.state, "alice@t", "pinohub-phone-0123456789", first).await;
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["ref"], 7);
    let ServerMsg::Policy(p) = serde_json::from_value(replies[0].clone()).unwrap() else {
        panic!("a policy: {replies:?}");
    };
    assert!(p.rules.is_empty());
    let status = bob.status(&a_id).await;
    assert_eq!(status.devices[0].state, "online");

    // A friend's change reaches that device through pinohub, that device only
    rec.1.lock().unwrap().clear();
    bob.post(&format!("/users/{a_id}/rules"), game_rule(120))
        .await;
    let mut sent = Vec::new();
    for _ in 0..50 {
        sent = rec.1.lock().unwrap().clone();
        if !sent.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (login, device, data, ttl) = &sent[0];
    assert_eq!(login, "alice@t");
    assert_eq!(device, "pinohub-phone-0123456789");
    assert_eq!(*ttl, up::REPLY_TTL);
    let ServerMsg::Policy(p) = serde_json::from_value(data.clone()).unwrap() else {
        panic!("a policy: {data}");
    };
    assert_eq!(p.rules.len(), 1);
    assert!(data.get("ref").is_none(), "{data}");

    // Someone else's token, a wrong token and an unreadable message get an error, nothing more
    for (login, data) in [
        ("bob@t", heartbeat(&token)),
        ("alice@t", heartbeat("not-a-token")),
        (
            "alice@t",
            json!({ "token": token, "msg": { "type": "nonsense" } }),
        ),
    ] {
        let replies = up::handle(&s.state, login, "pinohub-phone-0123456789", data).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["type"], "error", "{replies:?}");
    }

    // bye: the device is offline and gets no more policy changes
    let bye = json!({ "token": token, "msg": DeviceMsg::Bye });
    assert!(
        up::handle(&s.state, "alice@t", "pinohub-phone-0123456789", bye)
            .await
            .is_empty()
    );
    assert_eq!(bob.status(&a_id).await.devices[0].state, "offline");
    rec.1.lock().unwrap().clear();
    bob.post(
        &format!("/users/{a_id}/rules"),
        json!({
            "name": "動画",
            "targets": [{ "label": "動画", "keys": ["android:com.example.video"] }],
            "limits": [{ "type": "daily_total", "seconds": 60 }],
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rec.1.lock().unwrap().is_empty());
}

/// 昨日の論理日の 1 時間目の始まりと、その日付。日や時間の境界をまたがないで数えられる。
fn yesterday() -> (i64, String) {
    let today = offsave_core::time::logical_day(now_ms(), &offsave_core::time::Clock::default());
    let day = offsave_core::time::parse_date(&today.date).unwrap() - 1;
    (today.start - 86_400_000 + 3_600_000, offsave_core::time::format_date(day))
}

fn segment(key: &str, start: i64, len: i64) -> Segment {
    Segment { key: key.into(), start, end: start + len }
}

/// `合計, 非表示を除いた合計`
fn totals(v: &Value) -> (u64, u64) {
    (v["total_seconds"].as_u64().unwrap(), v["visible_total_seconds"].as_u64().unwrap())
}

#[tokio::test]
async fn totals_count_time_used_on_two_devices_at_once_only_once() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    let mut tablet = alice.device("tablet").await;

    let (past, date) = yesterday();
    let now = now_ms();
    // 電話: ゲーム 60 秒と、その間のサイト。タブレット: 動画 60 秒（30 秒重なる）。昨日と今日に同じもの
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![
                segment("android:com.example.game", past, 60_000),
                segment("domain:example.com", past, 60_000),
                segment("android:com.example.game", now - 90_000, 60_000),
            ],
            labels: vec![],
        })
        .await;
    tablet
        .send(&DeviceMsg::Usage {
            segments: vec![
                segment("android:com.example.video", past + 30_000, 60_000),
                segment("android:com.example.video", now - 60_000, 60_000),
            ],
            labels: vec![],
        })
        .await;
    // 送った順に処理されるので、方針が返れば、区間は保存されている
    phone.heartbeat(protected()).await;
    tablet.heartbeat(protected()).await;

    let status = format!("/users/{a_id}/status");
    let by_day = format!("/users/{a_id}/usage?from={date}&days=1");
    let by_hour = format!("/users/{a_id}/usage?from={date}&hourly=true");
    // 60 + 60 - 重なり 30。サイトは数えない
    assert_eq!(totals(&bob.get(&status).await.1), (90, 90));
    assert_eq!(totals(&bob.get(&by_day).await.1["buckets"][0]), (90, 90));

    let (code, _) = bob.post("/hidden", json!({ "add": ["android:com.example.video"] })).await;
    assert_eq!(code, 200);
    assert_eq!(totals(&bob.get(&status).await.1), (90, 60));
    assert_eq!(totals(&bob.get(&by_day).await.1["buckets"][0]), (90, 60));
    let hours = bob.get(&by_hour).await.1;
    assert_eq!(totals(&hours["buckets"][1]), (90, 60));
    assert_eq!(totals(&hours["buckets"][0]), (0, 0));
}

#[tokio::test]
async fn one_device_gets_the_same_totals_and_no_segments_of_others() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    bob.post(&format!("/users/{a_id}/rules"), game_rule(120)).await;
    let mut phone = alice.device("phone").await;

    let (past, date) = yesterday();
    // 続けて使った 1.5 秒と 2.5 秒。アプリごとには 1 秒と 2 秒と出るので、合計も 3 秒（通して数えた 4 秒ではない）
    phone
        .send(&DeviceMsg::Usage {
            segments: vec![
                segment("android:com.example.game", past, 1_500),
                segment("android:com.example.video", past + 1_500, 2_500),
            ],
            labels: vec![],
        })
        .await;
    assert!(phone.heartbeat(protected()).await.others.is_empty());

    let v = bob.get(&format!("/users/{a_id}/usage?from={date}&days=1")).await.1;
    assert_eq!(totals(&v["buckets"][0]), (3, 3));
}

#[tokio::test]
async fn a_reached_limit_is_reported_once_for_all_devices() {
    async fn reached(device: &mut Device, message: &str, key: Option<&str>) {
        let mut msg = json!({ "type": "report", "kind": "limit_reached", "message": message });
        if let Some(key) = key {
            msg["key"] = json!(key);
        }
        device.ws.send(Message::Text(msg.to_string().into())).await.unwrap();
        // 送った順に処理されるので、方針が返れば、報告は済んでいる
        device.heartbeat(protected()).await;
    }

    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    make_friends(&alice, &bob).await;
    let mut phone = alice.device("phone").await;
    let mut tablet = alice.device("tablet").await;

    reached(&mut phone, "a", Some("r|0@2026-11-25|0")).await;
    reached(&mut tablet, "b", Some("r|0@2026-11-25|0")).await;
    // 一時解除のあとは、別のキーになる
    reached(&mut tablet, "c", Some("r|0@2026-11-25|1795575600000")).await;
    reached(&mut phone, "d", Some("r|0@2026-11-25|1795575600000")).await;
    // 前の版のアプリはキーを送らないので、毎回通知する
    reached(&mut phone, "e", None).await;
    reached(&mut tablet, "f", None).await;
    // Android のアプリは pinohub 経由（`up`）で送る
    for (pinohub, token) in [("pinohub-phone-0123456789", &phone.token), ("pinohub-tablet-0123456789", &tablet.token)] {
        let msg = json!({ "type": "report", "kind": "limit_reached", "message": "g", "key": "r|1@2026-11-25|0" });
        offsave_server::up::handle(&s.state, "alice@t", pinohub, json!({ "token": token, "msg": msg })).await;
    }

    let events: Vec<Event> = serde_json::from_value(bob.get("/events").await.1).unwrap();
    let mut got: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::LimitReached)
        .map(|e| (e.message.as_str(), e.device_name.as_deref().unwrap()))
        .collect();
    got.sort();
    assert_eq!(got, vec![("a", "phone"), ("c", "tablet"), ("e", "phone"), ("f", "tablet"), ("g", "phone")]);
}

#[tokio::test]
async fn other_devices_segments_are_sent_only_for_targets_of_enabled_rules() {
    let s = DevServer::start().await;
    let (alice, bob) = (Client::new(&s, "alice@t"), Client::new(&s, "bob@t"));
    let (a_id, _) = make_friends(&alice, &bob).await;
    let rules = format!("/users/{a_id}/rules");
    bob.post(&rules, game_rule(120)).await;
    for (key, enabled) in [("domain:youtube.com", true), ("android:com.example.video", false)] {
        let (code, v) = bob
            .post(
                &rules,
                json!({
                    "name": key,
                    "targets": [{ "label": key, "keys": [key] }],
                    "limits": [{ "type": "daily_total", "seconds": 60 }],
                    "enabled": enabled,
                }),
            )
            .await;
        assert_eq!(code, 200, "{v}");
    }

    let mut phone = alice.device("phone").await;
    let mut tablet = alice.device("tablet").await;
    let now = now_ms();
    phone
        .send(&DeviceMsg::Usage {
            segments: [
                "android:com.example.game",
                "android:com.example.video",
                "android:com.example.other",
                "domain:m.youtube.com",
                "domain:example.com",
            ]
            .map(|key| segment(key, now - 60_000, 60_000))
            .to_vec(),
            labels: vec![],
        })
        .await;
    phone.heartbeat(protected()).await;

    let policy = tablet.heartbeat(protected()).await;
    let keys: Vec<_> = policy.others.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, vec!["android:com.example.game", "domain:m.youtube.com"]);
}
