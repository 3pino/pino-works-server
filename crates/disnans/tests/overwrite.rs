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

/// What the listing of `dir` says about the file of this name.
async fn listed(server: &TestServer, dir: &str, name: &str) -> serde_json::Value {
    let path = match dir {
        "" => "/api/shared".to_owned(),
        dir => format!("/api/shared/{dir}"),
    };
    let listing: serde_json::Value = send(server, "GET", &path).await.json().await.unwrap();
    let entries = listing["entries"].as_array().unwrap();
    entries.iter().find(|e| e["name"] == name).unwrap().clone()
}

async fn version(server: &TestServer, dir: &str, name: &str) -> String {
    let entry = listed(server, dir, name).await;
    entry["version"].as_str().unwrap().to_owned()
}

/// What a client puts into the URL of a file when the listing says no version.
async fn by_time_and_size(server: &TestServer, dir: &str, name: &str) -> String {
    let entry = listed(server, dir, name).await;
    format!("{}-{}", entry["modified"], entry["size"])
}

/// Whether the receiver may use what it got from this URL without asking again, and what it got.
async fn fetched(server: &TestServer, path: &str) -> (bool, Vec<u8>) {
    let res = send(server, "GET", path).await;
    assert_eq!(res.status(), 200, "{path}");
    let cache = res.headers()["cache-control"].to_str().unwrap().to_owned();
    let kept = cache == "private, max-age=31536000, immutable";
    assert!(kept || cache == "private, no-cache", "{path}: {cache}");
    (kept, res.bytes().await.unwrap().to_vec())
}

fn kept(data: &str) -> (bool, Vec<u8>) {
    (true, data.into())
}

fn checked(data: &str) -> (bool, Vec<u8>) {
    (false, data.into())
}

#[tokio::test]
async fn a_url_which_names_the_content_is_kept() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "old").await;
    put(&server, "/api/shared/new.txt", "newer").await;
    put(&server, "/api/shared/s.txt", "first").await;
    let by_id = format!("/api/files/{}", a.id);
    let by_name = "/api/shared/attachments/a.txt";
    let file = "/api/shared/s.txt";
    let old = version(&server, "attachments", "a.txt").await;
    let first = version(&server, "", "s.txt").await;
    let first_time = by_time_and_size(&server, "", "s.txt").await;
    let posted = by_time_and_size(&server, "attachments", "a.txt").await;

    for path in [&by_id, by_name] {
        let url = format!("{path}?v={old}");
        assert_eq!(fetched(&server, &url).await, kept("old"));
        // Without a version, or with only the size, the URL stays the same through an overwrite
        assert_eq!(fetched(&server, path).await, checked("old"));
        let sized = format!("{path}?v=3");
        assert_eq!(fetched(&server, &sized).await, checked("old"));
    }
    // An overwrite keeps the time an attachment was posted, so the time names no content of it
    let timed = format!("{by_name}?v={posted}");
    assert_eq!(fetched(&server, &timed).await, checked("old"));
    let url = format!("{file}?x=1&v={first}");
    assert_eq!(fetched(&server, &url).await, kept("first"));
    // The time and size are no version: an overwrite in place can keep both
    let timed = format!("{file}?v={first_time}");
    assert_eq!(fetched(&server, &timed).await, checked("first"));

    // The answer that it did not change says the same, and a failure is not kept
    let url = format!("{by_id}?v={old}");
    let tag = send(&server, "GET", &url).await.headers()["etag"].clone();
    let res = request(&server, "GET", &url)
        .header("If-None-Match", tag)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 304);
    let cache = res.headers()["cache-control"].to_str().unwrap();
    assert!(cache.contains("immutable"), "{cache}");
    let res = request(&server, "GET", &url)
        .header("Range", "bytes=100-")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 416);
    assert_eq!(res.headers()["cache-control"], "private, no-cache");

    let copied = operate(&server, "copy", "new.txt", "attachments/a.txt").await;
    assert_eq!(copied, 200);
    put(&server, file, "second").await;
    let new = version(&server, "attachments", "a.txt").await;
    let second = version(&server, "", "s.txt").await;
    assert_ne!(new, old);
    assert_ne!(second, first);

    for path in [&by_id, by_name] {
        let stale = format!("{path}?v={old}");
        assert_eq!(fetched(&server, &stale).await, checked("newer"));
        let url = format!("{path}?v={new}");
        assert_eq!(fetched(&server, &url).await, kept("newer"));
    }
    let stale = format!("{file}?v={first}");
    assert_eq!(fetched(&server, &stale).await, checked("second"));
    let url = format!("{file}?v={second}");
    assert_eq!(fetched(&server, &url).await, kept("second"));
}

fn png(red: u8) -> Vec<u8> {
    let pixels = image::RgbImage::from_pixel(64, 64, image::Rgb([red, 0, 0]));
    let mut out = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[tokio::test]
async fn a_thumbnail_is_kept_under_the_version_of_its_attachment() {
    let server = TestServer::start().await;
    let part = reqwest::multipart::Part::bytes(png(10))
        .file_name("pic.png")
        .mime_str("image/png")
        .unwrap();
    let res = request(&server, "POST", "/api/files")
        .multipart(reqwest::multipart::Form::new().part("file", part))
        .send()
        .await
        .unwrap();
    let att: Attachment = res.json().await.unwrap();
    assert!(att.has_thumb);
    let mut ws = server.ws(ALICE).await;
    ws.post_with(ClientEvent::MessageSend {
        client_id: "c-pic".into(),
        body: String::new(),
        attachment_ids: vec![att.id.clone()],
        reply_to: None,
        silent: false,
    })
    .await;
    let thumb = format!("/api/files/{}/thumb", att.id);
    let old = version(&server, "attachments", &att.file_name).await;
    let before = fetched(&server, &format!("{thumb}?v={old}")).await;
    assert!(before.0);

    let res = request(&server, "PUT", "/api/shared/other.png")
        .body(png(250))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    let to = format!("attachments/{}", att.file_name);
    assert_eq!(operate(&server, "copy", "other.png", &to).await, 200);
    let new = version(&server, "attachments", &att.file_name).await;
    assert_ne!(new, old);

    let stale = fetched(&server, &format!("{thumb}?v={old}")).await;
    assert!(!stale.0);
    assert_ne!(stale.1, before.1);
    let after = fetched(&server, &format!("{thumb}?v={new}")).await;
    assert_eq!(after, (true, stale.1));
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
        // The destination holds the source, or is inside it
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
        if !status.is_client_error() || !lost.is_empty() {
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
    assert_eq!(content(&server, "/dav/attachments/b.txt").await, ok("aaa"));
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
