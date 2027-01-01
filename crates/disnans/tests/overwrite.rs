//! 上書き: 上書きされる側は、失敗しても残る。上書きした中身は、同じ URL で読み直せる。

mod common;

use common::TestServer;
use disnans_shared::{Attachment, ClientEvent};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::json;

const ALICE: &str = "alice@test";

fn request(server: &TestServer, method: &str, path: &str) -> RequestBuilder {
    server
        .http
        .request(
            Method::from_bytes(method.as_bytes()).unwrap(),
            server.url(path),
        )
        .header("X-Dev-User", ALICE)
}

async fn send(server: &TestServer, method: &str, path: &str) -> Response {
    request(server, method, path).send().await.unwrap()
}

async fn post_attachment(server: &TestServer, name: &str, data: &str) -> Attachment {
    let part = reqwest::multipart::Part::bytes(data.as_bytes().to_vec())
        .file_name(name.to_owned())
        .mime_str("text/plain")
        .unwrap();
    let res = request(server, "POST", "/api/files")
        .multipart(reqwest::multipart::Form::new().part("file", part))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let attachment: Attachment = res.json().await.unwrap();
    let mut ws = server.ws(ALICE).await;
    ws.post_with(ClientEvent::MessageSend {
        client_id: format!("c-{name}"),
        body: String::new(),
        attachment_ids: vec![attachment.id.clone()],
        reply_to: None,
        silent: false,
    })
    .await;
    attachment
}

async fn put(server: &TestServer, path: &str, data: &str) {
    let res = request(server, "PUT", path)
        .body(data.to_owned())
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "PUT {path}: {}", res.status());
}

async fn operate(server: &TestServer, op: &str, from: &str, to: &str) -> StatusCode {
    request(server, "POST", "/api/shared")
        .json(&json!({"op": op, "from": from, "to": to, "overwrite": true}))
        .send()
        .await
        .unwrap()
        .status()
}

/// WebDAV の MOVE・COPY（`Overwrite` を付けないので、上書きする）。
async fn dav(server: &TestServer, method: &str, from: &str, to: &str) -> StatusCode {
    request(server, method, from)
        .header("Destination", server.url(to))
        .send()
        .await
        .unwrap()
        .status()
}

async fn content(server: &TestServer, path: &str) -> (StatusCode, String) {
    let res = send(server, "GET", path).await;
    (res.status(), res.text().await.unwrap())
}

fn ok(data: &str) -> (StatusCode, String) {
    (StatusCode::OK, data.to_owned())
}

fn body_of(server: &TestServer, name: &str) -> std::path::PathBuf {
    server.state.config.attachments_dir().join(name)
}

async fn tag_of(server: &TestServer, path: &str) -> String {
    let res = send(server, "GET", path).await;
    assert_eq!(res.status(), 200, "{path}");
    let cache = res.headers()["cache-control"].to_str().unwrap();
    assert!(
        cache.contains("no-cache") && !cache.contains("immutable"),
        "{path}: {cache}"
    );
    res.headers()["etag"].to_str().unwrap().to_owned()
}

#[tokio::test]
async fn content_which_can_be_overwritten_is_checked_each_time() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "old").await;
    put(&server, "/api/shared/new.txt", "newer").await;
    put(&server, "/api/shared/s.txt", "first").await;
    let paths = [
        format!("/api/files/{}", a.id),
        "/api/shared/attachments/a.txt".to_owned(),
        "/api/shared/s.txt".to_owned(),
    ];

    let mut tags = Vec::new();
    for path in &paths {
        let tag = tag_of(&server, path).await;
        let res = request(&server, "GET", path)
            .header("If-None-Match", &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 304, "{path}");
        assert_eq!(res.headers()["etag"].to_str().unwrap(), tag);
        assert!(res.bytes().await.unwrap().is_empty());
        // A date cannot tell two versions of the same second apart
        let res = request(&server, "GET", path)
            .header("If-Modified-Since", "Tue, 01 Jan 2199 00:00:00 GMT")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        tags.push(tag);
    }

    let copied = operate(&server, "copy", "new.txt", "attachments/a.txt").await;
    assert_eq!(copied, 200);
    put(&server, "/api/shared/s.txt", "second").await;

    for (path, old) in paths.iter().zip(&tags) {
        let expected = if path.ends_with("s.txt") {
            "second"
        } else {
            "newer"
        };
        let res = request(&server, "GET", path)
            .header("If-None-Match", old)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_ne!(res.headers()["etag"].to_str().unwrap(), old);
        assert_eq!(res.text().await.unwrap(), expected);
        // A part of the old content must not be continued with the new one
        let res = request(&server, "GET", path)
            .header("Range", "bytes=1-")
            .header("If-Range", old)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(res.text().await.unwrap(), expected);
    }
}

#[tokio::test]
async fn a_rename_which_fails_keeps_the_attachment_it_would_replace() {
    let server = TestServer::start().await;
    post_attachment(&server, "a.txt", "aaa").await;
    let b = post_attachment(&server, "b.txt", "bbb").await;
    // The rename stops after its first checks: the body no longer matches its record
    std::fs::write(body_of(&server, "a.txt"), "changed outside").unwrap();
    let b_url = format!("/api/files/{}", b.id);

    let moved = operate(&server, "move", "attachments/a.txt", "attachments/B.txt").await;
    assert!(!moved.is_success(), "{moved}");
    assert_eq!(content(&server, &b_url).await, ok("bbb"));

    let moved = dav(
        &server,
        "MOVE",
        "/dav/attachments/a.txt",
        "/dav/attachments/b.txt",
    )
    .await;
    assert!(!moved.is_success() || moved == 207, "{moved}");
    assert_eq!(content(&server, &b_url).await, ok("bbb"));
    assert_eq!(std::fs::read(body_of(&server, "b.txt")).unwrap(), b"bbb");
}

#[tokio::test]
async fn a_webdav_copy_which_fails_keeps_the_destination() {
    let server = TestServer::start().await;
    post_attachment(&server, "a.txt", "aaa").await;
    let b = post_attachment(&server, "b.txt", "bbb").await;
    std::fs::remove_file(body_of(&server, "a.txt")).unwrap();

    let copied = dav(
        &server,
        "COPY",
        "/dav/attachments/a.txt",
        "/dav/attachments/b.txt",
    )
    .await;
    assert!(!copied.is_success() || copied == 207, "{copied}");
    let b_url = format!("/api/files/{}", b.id);
    assert_eq!(content(&server, &b_url).await, ok("bbb"));
}

#[tokio::test]
async fn moves_which_cannot_happen_delete_nothing() {
    let cases = [
        // Between the attachments and the shared folder there is no move
        ("MOVE", "/dav/s.txt", "/dav/attachments/b.txt"),
        ("MOVE", "/dav/attachments/a.txt", "/dav/s.txt"),
        ("MOVE", "/dav/attachments/a.txt", "/dav/docs"),
        // The folders of the top cannot be replaced
        ("MOVE", "/dav/s.txt", "/dav/attachments"),
        ("COPY", "/dav/docs", "/dav/attachments/"),
        ("COPY", "/dav/s.txt", "/dav/"),
        // Replacing either of these would remove the source or a part of it first
        ("MOVE", "/dav/docs/in.txt", "/dav/docs"),
        ("MOVE", "/dav/docs", "/dav/docs/in.txt"),
    ];
    // Every case starts afresh, so that one failure shows all the others too
    let mut failures = Vec::new();
    for (method, from, to) in cases {
        let server = TestServer::start().await;
        post_attachment(&server, "a.txt", "aaa").await;
        post_attachment(&server, "b.txt", "bbb").await;
        put(&server, "/api/shared/s.txt", "shared").await;
        let made = send(&server, "MKCOL", "/dav/docs").await;
        assert!(made.status().is_success());
        put(&server, "/api/shared/docs/in.txt", "inside").await;

        let status = dav(&server, method, from, to).await;
        let mut lost = Vec::new();
        for (path, data) in [
            ("/dav/attachments/a.txt", "aaa"),
            ("/dav/attachments/b.txt", "bbb"),
            ("/dav/s.txt", "shared"),
            ("/dav/docs/in.txt", "inside"),
        ] {
            if content(&server, path).await != ok(data) {
                lost.push(path);
            }
        }
        if status != 403 || !lost.is_empty() {
            failures.push(format!("{method} {from} {to}: {status}, lost {lost:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn an_overwrite_over_webdav_puts_the_source_at_the_destination() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "aaa").await;
    let b = post_attachment(&server, "b.txt", "bbb").await;
    put(&server, "/api/shared/s.txt", "shared").await;
    put(&server, "/api/shared/t.txt", "to be replaced").await;
    let a_url = format!("/api/files/{}", a.id);

    let moved = dav(
        &server,
        "MOVE",
        "/dav/attachments/a.txt",
        "/dav/attachments/b.txt",
    )
    .await;
    assert_eq!(moved, 204);
    assert_eq!(content(&server, &a_url).await, ok("aaa"));
    assert_eq!(
        content(&server, "/dav/attachments/b.txt").await,
        ok("aaa")
    );
    assert!(!body_of(&server, "a.txt").exists());
    let gone = send(&server, "GET", &format!("/api/files/{}", b.id)).await;
    assert_eq!(gone.status(), 410);

    // A copy replaces the content of the attachment and keeps its ID
    let copied = dav(&server, "COPY", "/dav/s.txt", "/dav/attachments/b.txt").await;
    assert_eq!(copied, 204);
    assert_eq!(content(&server, &a_url).await, ok("shared"));

    let moved = dav(&server, "MOVE", "/dav/s.txt", "/dav/t.txt").await;
    assert_eq!(moved, 204);
    assert_eq!(content(&server, "/dav/t.txt").await, ok("shared"));
}
