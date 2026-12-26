//! A `message.send` that arrives again (same author, same `client_id`) is answered with the message it
//! became: no message is posted twice, and none is lost when the answer does not reach the client.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::{TestServer, WsClient};
use disnans_server::testing::DevServer;
use disnans_shared::{ClientEvent, Message, ServerEvent};
use futures_util::StreamExt;
use serde_json::Value;

const ALICE: &str = "alice@test";
const BOB: &str = "bob@test";

fn send(client_id: &str, body: &str) -> ClientEvent {
    reply(client_id, body, None)
}

fn reply(client_id: &str, body: &str, reply_to: Option<&str>) -> ClientEvent {
    ClientEvent::MessageSend {
        client_id: client_id.into(),
        body: body.into(),
        attachment_ids: vec![],
        reply_to: reply_to.map(str::to_owned),
        silent: false,
    }
}

/// The bodies in the history, oldest first.
async fn bodies(server: &TestServer) -> Vec<String> {
    server
        .messages("?limit=200")
        .await
        .into_iter()
        .map(|m| m.body)
        .collect()
}

/// The next `message.created` for `client_id` on this connection.
async fn answer(ws: &mut WsClient, client_id: &str) -> Message {
    let event = ws
        .recv_until(|e| {
            matches!(e, ServerEvent::MessageCreated { client_id: Some(id), .. } if id == client_id)
                || matches!(e, ServerEvent::Error { .. })
        })
        .await;
    match event {
        ServerEvent::MessageCreated { message, .. } => message,
        other => panic!("the send was refused: {other:?}"),
    }
}

/// Every `notify` that arrives within `wait`.
async fn notifications(ws: &mut WsClient, wait: Duration) -> usize {
    let mut count = 0;
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(event) = tokio::time::timeout_at(deadline, ws.recv_any()).await {
        if matches!(event, ServerEvent::Notify { .. }) {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn hello_says_that_resends_are_recognized() {
    let server = TestServer::start().await;
    let url = format!("ws://{}/api/ws?dev_user={ALICE}", server.addr);
    let (mut stream, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let text = stream.next().await.unwrap().unwrap().into_text().unwrap();
    let hello: Value = serde_json::from_str(text.as_str()).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["dedupes_client_id"], true);
    assert_eq!(hello["me"]["login_name"], ALICE);
    assert!(hello["users"].is_array());
}

#[tokio::test]
async fn a_resend_is_answered_to_the_sender_only_and_posts_nothing() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    let mut bob = server.ws(BOB).await;
    alice.recv().await; // user.updated for bob

    alice.send(send("c1", "once")).await;
    let first = answer(&mut alice, "c1").await;
    assert_eq!(notifications(&mut bob, Duration::from_millis(500)).await, 1);

    alice.send(send("c1", "once")).await;
    let again = answer(&mut alice, "c1").await;
    assert_eq!(again.id, first.id);
    assert_eq!(again.body, "once");
    // Nothing for anyone else: no message.created, no second notification
    bob.assert_silent(Duration::from_millis(300)).await;
    assert_eq!(notifications(&mut bob, Duration::from_millis(300)).await, 0);
    assert_eq!(bodies(&server).await, ["once"]);
}

#[tokio::test]
async fn a_send_whose_answer_was_lost_is_not_posted_twice() {
    let server = TestServer::start().await;
    // The connection goes away without reading the answer, sometimes before the server has read the send
    for round in 0..20 {
        let client_id = format!("c{round}");
        let body = format!("m{round}");
        let mut first = server.ws(ALICE).await;
        first.send(send(&client_id, &body)).await;
        if round % 2 == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(first);

        let mut second = server.ws(ALICE).await;
        second.send(send(&client_id, &body)).await;
        assert_eq!(answer(&mut second, &client_id).await.body, body);
    }
    let expected: Vec<String> = (0..20).map(|i| format!("m{i}")).collect();
    let mut got = bodies(&server).await;
    // A first send that the server reads late is posted after the resend of a later round
    got.sort_by_key(|b| b[1..].parse::<u32>().unwrap());
    assert_eq!(got, expected);
}

#[tokio::test]
async fn concurrent_resends_post_one_message() {
    let server = TestServer::start().await;
    let mut connections = Vec::new();
    for _ in 0..4 {
        connections.push(server.ws(ALICE).await);
    }
    for round in 0..10 {
        let client_id = format!("c{round}");
        let body = format!("m{round}");
        for ws in &mut connections {
            ws.send(send(&client_id, &body)).await;
            ws.send(send(&client_id, &body)).await;
        }
        let mut ids = HashSet::new();
        for ws in &mut connections {
            ids.insert(answer(ws, &client_id).await.id);
            ids.insert(answer(ws, &client_id).await.id);
        }
        assert_eq!(ids.len(), 1, "round {round}");
    }
    assert_eq!(bodies(&server).await.len(), 10);
}

#[tokio::test]
async fn a_resend_after_a_restart_is_recognized() {
    let data = tempfile::tempdir().unwrap();
    let start = || async {
        TestServer {
            dev: DevServer::start_on(data.path().to_owned(), tempfile::tempdir().unwrap()).await,
            http: reqwest::Client::new(),
        }
    };

    let server = start().await;
    let mut alice = server.ws(ALICE).await;
    alice.send(send("c1", "before the restart")).await;
    let first = answer(&mut alice, "c1").await;
    drop(alice);
    server.dev.stop().await;

    let server = start().await;
    let mut alice = server.ws(ALICE).await;
    alice.send(send("c1", "before the restart")).await;
    assert_eq!(answer(&mut alice, "c1").await.id, first.id);
    assert_eq!(bodies(&server).await, ["before the restart"]);
    server.dev.stop().await;
}

#[tokio::test]
async fn a_deleted_message_does_not_come_back() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    alice.send(send("c1", "gone")).await;
    let message = answer(&mut alice, "c1").await;
    alice
        .send(ClientEvent::MessageDelete {
            message_id: message.id,
        })
        .await;
    alice
        .recv_until(|e| matches!(e, ServerEvent::MessageDeleted { .. }))
        .await;

    alice.send(send("c1", "gone")).await;
    assert_eq!(
        alice.expect_error().await,
        (Some("c1".into()), "message_deleted".into())
    );
    assert!(bodies(&server).await.is_empty());
}

#[tokio::test]
async fn a_resend_is_not_refused_because_the_reply_target_is_gone() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    alice.send(send("t", "target")).await;
    let target = answer(&mut alice, "t").await;
    alice.send(reply("r", "answer", Some(&target.id))).await;
    let posted = answer(&mut alice, "r").await;
    alice
        .send(ClientEvent::MessageDelete {
            message_id: target.id.clone(),
        })
        .await;
    alice
        .recv_until(|e| matches!(e, ServerEvent::MessageDeleted { .. }))
        .await;

    alice.send(reply("r", "answer", Some(&target.id))).await;
    assert_eq!(answer(&mut alice, "r").await.id, posted.id);
    assert_eq!(bodies(&server).await, ["answer"]);
}

#[tokio::test]
async fn the_client_id_is_per_author_and_an_empty_one_is_not_remembered() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    let mut bob = server.ws(BOB).await;
    alice.send(send("same", "from alice")).await;
    answer(&mut alice, "same").await;
    bob.send(send("same", "from bob")).await;
    answer(&mut bob, "same").await;
    alice.send(send("", "no id")).await;
    answer(&mut alice, "").await;
    alice.send(send("", "no id")).await;
    answer(&mut alice, "").await;
    assert_eq!(
        bodies(&server).await,
        ["from alice", "from bob", "no id", "no id"]
    );
}

#[tokio::test]
async fn a_refused_send_can_be_sent_again() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    alice
        .send(reply("c1", "answer", Some("no-such-message")))
        .await;
    assert_eq!(
        alice.expect_error().await,
        (Some("c1".into()), "reply_not_found".into())
    );
    alice.send(send("c1", "answer")).await;
    answer(&mut alice, "c1").await;
    assert_eq!(bodies(&server).await, ["answer"]);
}

/// `POST /api/messages/cancel`: whether the send had been posted.
async fn cancel(server: &TestServer, user: &str, client_id: &str) -> bool {
    let res = server
        .post_json(
            user,
            "/api/messages/cancel",
            &serde_json::json!({ "client_id": client_id }),
        )
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "cancel: {}", res.status());
    res.json::<Value>().await.unwrap()["posted"]
        .as_bool()
        .unwrap()
}

#[tokio::test]
async fn a_cancelled_send_is_never_posted() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    let mut bob = server.ws(BOB).await;

    assert!(!cancel(&server, ALICE, "c1").await);
    assert!(!cancel(&server, ALICE, "c1").await);
    // The copy that was still on the way arrives now
    alice.send(send("c1", "taken back")).await;
    assert_eq!(
        alice.expect_error().await,
        (Some("c1".into()), "message_deleted".into())
    );
    assert!(bodies(&server).await.is_empty());

    // Only for its author
    bob.send(send("c1", "from bob")).await;
    answer(&mut bob, "c1").await;
    assert_eq!(bodies(&server).await, ["from bob"]);
}

#[tokio::test]
async fn cancelling_a_posted_send_says_so_and_keeps_it() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    alice.send(send("c1", "arrived")).await;
    let message = answer(&mut alice, "c1").await;

    assert!(cancel(&server, ALICE, "c1").await);
    assert_eq!(bodies(&server).await, ["arrived"]);

    alice
        .send(ClientEvent::MessageDelete {
            message_id: message.id,
        })
        .await;
    alice
        .recv_until(|e| matches!(e, ServerEvent::MessageDeleted { .. }))
        .await;
    assert!(!cancel(&server, ALICE, "c1").await);
}

#[tokio::test]
async fn a_cancel_and_the_send_racing_never_leave_a_message_the_client_was_told_is_not_there() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    for i in 0..30 {
        let id = format!("race-{i}");
        let (posted, ()) = tokio::join!(cancel(&server, ALICE, &id), alice.send(send(&id, &id)));
        // The send is answered either way, so its outcome is known before looking
        alice
            .recv_until(|e| {
                matches!(e, ServerEvent::MessageCreated { client_id: Some(c), .. } if c == &id)
                    || matches!(e, ServerEvent::Error { client_id: Some(c), .. } if c == &id)
            })
            .await;
        let there = bodies(&server).await.contains(&id);
        assert!(posted || !there, "{id}: told not posted, and it is there");
    }
}

/// `POST /api/files` as `user`, with the client's ID for the upload. Returns the attachment's ID and name.
async fn upload(server: &TestServer, user: &str, client_id: &str) -> (String, String) {
    let part = reqwest::multipart::Part::bytes(b"same bytes".to_vec()).file_name("note.txt");
    let res = server
        .http
        .post(server.url(&format!("/api/files?client_id={client_id}")))
        .header("X-Dev-User", user)
        .multipart(reqwest::multipart::Form::new().part("file", part))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "upload: {}", res.status());
    let value: Value = res.json().await.unwrap();
    let text = |key: &str| value[key].as_str().unwrap().to_owned();
    (text("id"), text("file_name"))
}

fn stored_files(server: &TestServer) -> usize {
    std::fs::read_dir(server.state.config.files_dir())
        .unwrap()
        .count()
}

#[tokio::test]
async fn an_upload_that_arrives_again_is_the_same_file() {
    let server = TestServer::start().await;
    let first = upload(&server, ALICE, "u1").await;
    assert_eq!(first.1, "note.txt");
    assert_eq!(upload(&server, ALICE, "u1").await, first);
    assert_eq!(stored_files(&server), 1);

    // Another upload, or another user's, is its own file
    assert_ne!(upload(&server, ALICE, "u2").await.0, first.0);
    assert_ne!(upload(&server, BOB, "u1").await.0, first.0);
    assert_eq!(stored_files(&server), 3);

    // Once it is discarded, the same ID stores it again
    let res = server
        .delete(ALICE, &format!("/api/files/{}", first.0))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "discard: {}", res.status());
    let again = upload(&server, ALICE, "u1").await;
    assert_ne!(again.0, first.0);
    assert_eq!(upload(&server, ALICE, "u1").await, again);
}

#[tokio::test]
async fn uploads_of_one_file_at_once_store_it_once() {
    let server = TestServer::start().await;
    let (a, b, c) = tokio::join!(
        upload(&server, ALICE, "u1"),
        upload(&server, ALICE, "u1"),
        upload(&server, ALICE, "u1"),
    );
    assert_eq!(a, b);
    assert_eq!(a, c);
    assert_eq!(stored_files(&server), 1);
}

#[tokio::test]
async fn an_upload_is_recognized_after_a_restart() {
    let data = tempfile::tempdir().unwrap();
    let start = || async {
        TestServer {
            dev: DevServer::start_on(data.path().to_owned(), tempfile::tempdir().unwrap()).await,
            http: reqwest::Client::new(),
        }
    };
    let server = start().await;
    let first = upload(&server, ALICE, "u1").await;
    server.dev.stop().await;

    let server = start().await;
    assert_eq!(upload(&server, ALICE, "u1").await, first);
    assert_eq!(stored_files(&server), 1);
}

#[tokio::test]
async fn the_history_names_the_client_id_on_the_requesters_own_messages() {
    let server = TestServer::start().await;
    let mut alice = server.ws(ALICE).await;
    let mut bob = server.ws(BOB).await;
    alice.send(send("a1", "from alice")).await;
    answer(&mut alice, "a1").await;
    bob.send(send("b1", "from bob")).await;
    answer(&mut bob, "b1").await;

    for (user, own, other) in [
        (ALICE, ("from alice", "a1"), "from bob"),
        (BOB, ("from bob", "b1"), "from alice"),
    ] {
        let list: Vec<Value> = server.get_json(user, "/api/messages").await;
        let of = |body: &str| list.iter().find(|m| m["body"] == body).unwrap().clone();
        assert_eq!(of(own.0)["sent_client_id"], own.1);
        assert!(of(other).get("sent_client_id").is_none());
        // Released apps read a `client_id` on a message as "still being sent"
        assert!(list.iter().all(|m| m.get("client_id").is_none()));
    }
}
