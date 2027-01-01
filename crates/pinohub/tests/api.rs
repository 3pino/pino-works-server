//! pinohub's part through HTTP and the WebSocket, in dev mode.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use pinohub_server::testing::DevServer;
use pinohub_server::versions;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const ALICE: &str = "alice@example";
const BOB: &str = "bob@example";
const PHONE: &str = "alice-phone-0123456789";
const LAPTOP: &str = "alice-laptop-0123456789";
const BOB_PHONE: &str = "bob-phone-0123456789ab";

async fn connect(s: &DevServer, user: &str, device: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(s.ws_url(user))
        .await
        .unwrap();
    let hello = json!({ "type": "hello", "device": device, "name": "test", "platform": "android" });
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    let ready = next(&mut ws).await;
    assert_eq!(ready["type"], "ready", "{ready}");
    assert_eq!(ready["login"], user);
    assert_eq!(ready["peer"], true, "the server tells it takes peer: {ready}");
    ws
}

async fn next(ws: &mut Ws) -> Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a message in time")
            .expect("open")
            .unwrap();
        if let Message::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

async fn nothing(ws: &mut Ws) {
    let got = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => return Some(t),
                Some(Ok(_)) => continue,
                _ => return None,
            }
        }
    })
    .await;
    assert!(
        got.is_err() || got.unwrap().is_none(),
        "no message expected"
    );
}

async fn ack(ws: &mut Ws, seq: i64) {
    ws.send(Message::Text(
        json!({ "type": "ack", "seq": seq }).to_string().into(),
    ))
    .await
    .unwrap();
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

#[tokio::test]
async fn messages_reach_every_device_and_wait_for_the_absent_ones() {
    let s = DevServer::start().await;
    // No device yet: nothing is kept
    let none = s
        .pinohub
        .send(
            ALICE,
            "disnans",
            &json!({ "n": 0 }),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(none, None);

    let mut phone = connect(&s, ALICE, PHONE).await;
    let mut laptop = connect(&s, ALICE, LAPTOP).await;
    let seq = s
        .pinohub
        .send(
            ALICE,
            "disnans",
            &json!({ "n": 1 }),
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .unwrap();
    for ws in [&mut phone, &mut laptop] {
        let m = next(ws).await;
        assert_eq!(m["type"], "msg");
        assert_eq!(m["seq"], seq);
        assert_eq!(m["app"], "disnans");
        assert_eq!(m["data"]["n"], 1);
    }
    ack(&mut phone, seq).await;

    // The laptop goes away without an ack; two more come meanwhile
    laptop.close(None).await.unwrap();
    drop(laptop);
    let a = s
        .pinohub
        .send(
            ALICE,
            "disnans",
            &json!({ "n": 2 }),
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .unwrap();
    let b = s
        .pinohub
        .send(
            ALICE,
            "offsave",
            &json!({ "n": 3 }),
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next(&mut phone).await["seq"], a);
    assert_eq!(next(&mut phone).await["seq"], b);
    ack(&mut phone, b).await;

    // Back: everything after its last ack, in order
    let mut laptop = connect(&s, ALICE, LAPTOP).await;
    let got: Vec<i64> = [
        next(&mut laptop).await,
        next(&mut laptop).await,
        next(&mut laptop).await,
    ]
    .iter()
    .map(|m| m["seq"].as_i64().unwrap())
    .collect();
    assert_eq!(got, vec![seq, a, b]);
    ack(&mut laptop, b).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(laptop);

    // The phone acked everything: nothing again
    drop(phone);
    let mut phone = connect(&s, ALICE, PHONE).await;
    nothing(&mut phone).await;
}

#[tokio::test]
async fn a_new_device_does_not_get_older_messages_and_ids_stay_with_their_user() {
    let s = DevServer::start().await;
    let mut phone = connect(&s, ALICE, PHONE).await;
    s.pinohub
        .send(ALICE, "disnans", &json!({}), Duration::from_secs(60))
        .await
        .unwrap();
    next(&mut phone).await;
    let mut laptop = connect(&s, ALICE, LAPTOP).await;
    nothing(&mut laptop).await;

    // Bob cannot take over Alice's device id
    let (mut ws, _) = tokio_tungstenite::connect_async(s.ws_url(BOB))
        .await
        .unwrap();
    let hello = json!({ "type": "hello", "device": PHONE });
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await["type"], "error");

    // A bad id is refused
    let (mut ws, _) = tokio_tungstenite::connect_async(s.ws_url(BOB))
        .await
        .unwrap();
    let hello = json!({ "type": "hello", "device": "short" });
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await["type"], "error");
}

#[tokio::test]
async fn expired_messages_are_not_sent() {
    let s = DevServer::start().await;
    drop(connect(&s, ALICE, PHONE).await);
    s.pinohub
        .send(ALICE, "disnans", &json!({}), Duration::from_millis(1))
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut phone = connect(&s, ALICE, PHONE).await;
    nothing(&mut phone).await;
    pinohub_server::push::cleanup(s.pinohub.state(), pinohub_server::db::now_ms())
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&s.pinohub.state().pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn clips_go_to_the_sender_and_the_friends_they_choose() {
    let s = DevServer::start().await;
    let mut phone = connect(&s, ALICE, PHONE).await;
    let mut bob = connect(&s, BOB, BOB_PHONE).await;

    // Friends: the others who reached pinohub
    let users: Value = client()
        .get(s.url("/api/users"))
        .header("x-dev-user", ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(users, json!([{ "login": BOB, "name": "bob" }]));

    // To herself only
    let clip: Value = client()
        .post(s.url(&format!("/api/clips?kind=text&device={PHONE}")))
        .header("x-dev-user", ALICE)
        .body("こんにちは")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clip["text"], "こんにちは");
    assert_eq!(clip["to"], json!([ALICE]));
    assert_eq!(clip["fromDevice"], PHONE);
    // The device's name, from its hello
    assert_eq!(clip["fromDeviceName"], "test");
    let m = next(&mut phone).await;
    assert_eq!(m["app"], "pinohub");
    assert_eq!(m["data"]["type"], "clip");
    assert_eq!(m["data"]["clip"]["id"], clip["id"]);
    nothing(&mut bob).await;

    // A file to Bob
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let file: Value = client()
        .post(s.url(&format!(
            "/api/clips?kind=file&to={BOB}&name=%E5%86%99%E7%9C%9F.bin&mime=application/x-test"
        )))
        .header("x-dev-user", ALICE)
        .body(bytes.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(file["size"], 200_000);
    assert_eq!(file["name"], "写真.bin");
    assert!(file.get("text").is_none());
    assert_eq!(next(&mut bob).await["data"]["clip"]["id"], file["id"]);
    assert_eq!(next(&mut phone).await["data"]["clip"]["id"], file["id"]);

    let res = client()
        .get(s.url(&format!("/api/clips/{}/data", file["id"].as_str().unwrap())))
        .header("x-dev-user", BOB)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/x-test");
    assert!(res.headers()["content-disposition"]
        .to_str()
        .unwrap()
        .contains("%E5%86%99%E7%9C%9F"));
    // Always a download, and the type is not guessed again (an SVG or an HTML can carry a script)
    assert!(res.headers()["content-disposition"]
        .to_str()
        .unwrap()
        .starts_with("attachment"));
    assert_eq!(res.headers()["x-content-type-options"], "nosniff");
    assert_eq!(res.headers()["accept-ranges"], "bytes");
    assert_eq!(res.headers()["content-length"], "200000");
    assert_eq!(res.bytes().await.unwrap().to_vec(), bytes);

    // A part of it, with the same headers
    let data = s.url(&format!("/api/clips/{}/data", file["id"].as_str().unwrap()));
    let part = client()
        .get(&data)
        .header("x-dev-user", BOB)
        .header("range", "bytes=100-199")
        .send()
        .await
        .unwrap();
    assert_eq!(part.status(), 206);
    assert_eq!(part.headers()["content-range"], "bytes 100-199/200000");
    assert_eq!(part.headers()["content-type"], "application/x-test");
    assert_eq!(part.headers()["x-content-type-options"], "nosniff");
    assert!(part.headers()["content-disposition"]
        .to_str()
        .unwrap()
        .starts_with("attachment"));
    assert_eq!(part.bytes().await.unwrap().to_vec(), bytes[100..200].to_vec());
    // Past the end: nothing to read
    let past = client()
        .get(&data)
        .header("x-dev-user", BOB)
        .header("range", "bytes=200000-")
        .send()
        .await
        .unwrap();
    assert_eq!(past.status(), 416);

    // History: Alice sees both (newest first), Bob only the file
    let list = |user: &'static str| {
        let url = s.url("/api/clips");
        async move {
            client()
                .get(url)
                .header("x-dev-user", user)
                .send()
                .await
                .unwrap()
                .json::<Vec<Value>>()
                .await
                .unwrap()
        }
    };
    let mine = list(ALICE).await;
    assert_eq!(mine.len(), 2);
    assert_eq!(mine[0]["id"], file["id"]);
    let bobs = list(BOB).await;
    assert_eq!(bobs.len(), 1);

    // Bob cannot read Alice's own clip (not a part of it either), nor delete hers
    let other = client()
        .get(s.url(&format!("/api/clips/{}/data", clip["id"].as_str().unwrap())))
        .header("x-dev-user", BOB)
        .header("range", "bytes=0-0")
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), 404);
    let del = client()
        .delete(s.url(&format!("/api/clips/{}", file["id"].as_str().unwrap())))
        .header("x-dev-user", BOB)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 403);

    // Alice deletes it: gone for both, and both are told
    let del = client()
        .delete(s.url(&format!("/api/clips/{}", file["id"].as_str().unwrap())))
        .header("x-dev-user", ALICE)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);
    assert_eq!(next(&mut bob).await["data"]["type"], "clip_deleted");
    assert!(list(BOB).await.is_empty());

    // Unknown friends and kinds are refused
    let bad = client()
        .post(s.url("/api/clips?kind=text&to=nobody@example"))
        .header("x-dev-user", ALICE)
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
    let bad = client()
        .post(s.url("/api/clips?kind=music"))
        .header("x-dev-user", ALICE)
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
}

#[tokio::test]
async fn old_clips_are_removed_after_30_days() {
    let s = DevServer::start().await;
    let clip: Value = client()
        .post(s.url("/api/clips?kind=text"))
        .header("x-dev-user", ALICE)
        .body("old")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = clip["id"].as_str().unwrap();
    let later = pinohub_server::db::now_ms() + 31 * 24 * 60 * 60 * 1000;
    pinohub_server::push::cleanup(s.pinohub.state(), later)
        .await
        .unwrap();
    assert!(!s.dir.path().join("clips").join(id).exists());
    let res = client()
        .get(s.url(&format!("/api/clips/{id}")))
        .header("x-dev-user", ALICE)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
}

#[tokio::test]
async fn a_peer_message_reaches_only_a_connected_device_of_the_same_user() {
    let s = DevServer::start().await;
    let mut phone = connect(&s, ALICE, PHONE).await;
    let mut laptop = connect(&s, ALICE, LAPTOP).await;
    let mut bob = connect(&s, BOB, BOB_PHONE).await;
    let peer = |to: &str, data: Value| {
        Message::Text(
            json!({ "type": "peer", "to": to, "data": data })
                .to_string()
                .into(),
        )
    };

    laptop
        .send(peer(PHONE, json!({ "hello": 1 })))
        .await
        .unwrap();
    assert_eq!(
        next(&mut phone).await,
        json!({ "type": "peer", "from": LAPTOP, "name": "test", "data": { "hello": 1 } })
    );

    // Another user's device, an unknown one and the sender itself are all just gone
    for to in [BOB_PHONE, "nobody-0123456789abcdef", LAPTOP] {
        laptop.send(peer(to, json!({}))).await.unwrap();
        assert_eq!(
            next(&mut laptop).await,
            json!({ "type": "peer_gone", "to": to })
        );
    }
    nothing(&mut bob).await;

    laptop
        .send(peer(PHONE, json!("x".repeat(20_000))))
        .await
        .unwrap();
    let error = next(&mut laptop).await;
    assert_eq!((&error["type"], &error["to"]), (&json!("error"), &json!(PHONE)));
    nothing(&mut phone).await;

    // A device which does not read takes only so much: the rest goes back
    let large = json!("x".repeat(16_000));
    for _ in 0..2_000 {
        laptop.send(peer(PHONE, large.clone())).await.unwrap();
    }
    let gone = json!({ "type": "peer_gone", "to": PHONE });
    assert_eq!(next(&mut laptop).await, gone);

    // Nothing is kept for a device that is away
    drop(phone);
    let mut phone = connect(&s, ALICE, PHONE).await;
    nothing(&mut phone).await;
}

#[tokio::test]
async fn a_message_over_the_limit_ends_the_connection() {
    let s = DevServer::start().await;
    let mut laptop = connect(&s, ALICE, LAPTOP).await;
    let large = json!({ "type": "up", "app": "offsave", "data": "x".repeat(2 << 20) });
    // The server may close before all of it is sent
    let _ = laptop.send(Message::Text(large.to_string().into())).await;
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(m)) = laptop.next().await {
            if matches!(m, Message::Close(_)) {
                break;
            }
        }
    });
    end.await.expect("the connection ends");
}

#[tokio::test]
async fn tagged_devices_are_not_one_users() {
    let s = DevServer::start().await;
    let _phone = connect(&s, "tagged-devices", PHONE).await;
    let mut laptop = connect(&s, "tagged-devices", LAPTOP).await;
    let hello = json!({ "type": "peer", "to": PHONE, "data": {} });
    laptop
        .send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    assert_eq!(
        next(&mut laptop).await,
        json!({ "type": "peer_gone", "to": PHONE })
    );
}

#[tokio::test]
async fn test_message_and_me() {
    let s = DevServer::start().await;
    let mut phone = connect(&s, ALICE, PHONE).await;
    let r: Value = client()
        .post(s.url("/api/test"))
        .header("x-dev-user", ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r["seq"].is_i64());
    assert_eq!(next(&mut phone).await["data"]["type"], "test");
    let me: Value = client()
        .get(s.url("/api/me"))
        .header("x-dev-user", ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["devices"][0]["id"], PHONE);
    assert_eq!(me["devices"][0]["connected"], true);
}

#[tokio::test]
async fn up_goes_to_the_apps_handler_and_the_reply_to_that_device_only() {
    use pinohub_server::up::{UpReply, UpRequest};
    use std::sync::{Arc, Mutex};

    let s = DevServer::start().await;
    let seen: Arc<Mutex<Vec<UpRequest>>> = Arc::default();
    let seen2 = seen.clone();
    s.pinohub.on_up(
        "offsave",
        Arc::new(move |req: UpRequest| {
            seen2.lock().unwrap().push(req.clone());
            Box::pin(async move {
                vec![UpReply {
                    data: json!({ "type": "policy", "echo": req.data["n"] }),
                    ttl: Duration::from_secs(60),
                }]
            })
        }),
    );

    let (mut phone, _) = tokio_tungstenite::connect_async(s.ws_url(ALICE))
        .await
        .unwrap();
    let hello = json!({ "type": "hello", "device": PHONE, "name": "test", "platform": "android" });
    phone
        .send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    let ready = next(&mut phone).await;
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["up"], true, "the server tells it takes up: {ready}");
    let mut laptop = connect(&s, ALICE, LAPTOP).await;

    let up = json!({ "type": "up", "app": "offsave", "data": { "n": 7 } });
    phone
        .send(Message::Text(up.to_string().into()))
        .await
        .unwrap();
    let m = next(&mut phone).await;
    assert_eq!(m["type"], "msg");
    assert_eq!(m["app"], "offsave");
    assert_eq!(m["data"], json!({ "type": "policy", "echo": 7 }));
    // The other device of the same user does not get the reply
    nothing(&mut laptop).await;

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].login_name, ALICE);
        assert_eq!(seen[0].device, PHONE);
    }

    // An app without a handler, and pinohub itself: dropped, the connection stays
    for app in ["disnans", "pinohub", ""] {
        let up = json!({ "type": "up", "app": app, "data": {} });
        phone
            .send(Message::Text(up.to_string().into()))
            .await
            .unwrap();
    }
    nothing(&mut phone).await;
    let up = json!({ "type": "up", "app": "offsave", "data": { "n": 8 } });
    phone
        .send(Message::Text(up.to_string().into()))
        .await
        .unwrap();
    assert_eq!(next(&mut phone).await["data"]["echo"], 8);
}

#[tokio::test]
async fn a_hello_records_what_the_device_has_installed() {
    let s = DevServer::start().await;
    let db = s.dir.path().join("pinohub.db");
    let (mut phone, _) = tokio_tungstenite::connect_async(s.ws_url(ALICE))
        .await
        .unwrap();
    let hello = json!({
        "type": "hello", "device": PHONE, "name": "Pixel 9a", "platform": "android",
        "os": "Android 16", "apps": { "disnans": "0.2.107", "pinohub": "0.3.24" },
    });
    phone
        .send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    assert_eq!(next(&mut phone).await["type"], "ready");
    // An older pinohub says neither
    let _laptop = connect(&s, ALICE, LAPTOP).await;

    let devices = versions::list(&db).await.unwrap();
    let of = |devices: &[versions::Device], name: &str| {
        devices.iter().position(|d| d.device == name).unwrap()
    };
    let new = &devices[of(&devices, "Pixel 9a")];
    assert_eq!((new.user.as_str(), new.os.as_str()), (ALICE, "Android 16"));
    assert_eq!(new.apps.as_ref().unwrap()["disnans"], "0.2.107");
    assert_eq!(new.last_seen.len(), "2026-01-01 00:00".len());
    let old = &devices[of(&devices, "test")];
    assert_eq!(old.os, "android");
    assert!(old.apps.is_none());

    let table = versions::table(&devices);
    let header: Vec<&str> = table.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(
        header,
        ["USER", "DEVICE", "OS", "PINOHUB", "DISNANS", "LAST", "SEEN"]
    );
    assert!(table.contains("0.2.107") && table.contains("?: not reported"));

    // Put back to an older pinohub: what the newer one said no longer holds
    drop(phone);
    let _phone = connect(&s, ALICE, PHONE).await;
    let devices = versions::list(&db).await.unwrap();
    assert!(devices.iter().all(|d| d.apps.is_none()));
}
