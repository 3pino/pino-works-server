//! 上書き: 添付の中身は、どの経路でも置き換わらない。共有フォルダのファイルは上書きでき、同じ URL で読み直せる。

mod common;

use common::TestServer;
use disnans_shared::{Attachment, ClientEvent, SharedEntry, SharedTrashEntry};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};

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

async fn put_status(server: &TestServer, path: &str, data: &str) -> StatusCode {
    request(server, "PUT", path)
        .body(data.to_owned())
        .send()
        .await
        .unwrap()
        .status()
}

async fn put(server: &TestServer, path: &str, data: &str) {
    let status = put_status(server, path, data).await;
    assert!(status.is_success(), "PUT {path}: {status}");
}

/// `POST /api/shared` with `overwrite`.
async fn operate(server: &TestServer, op: &str, from: &str, to: &str) -> Response {
    request(server, "POST", "/api/shared")
        .json(&json!({"op": op, "from": from, "to": to, "overwrite": true}))
        .send()
        .await
        .unwrap()
}

/// WebDAV の MOVE・COPY（`Overwrite` を付けないので、上書きを求める）。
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

/// The status of a REST answer with its `code`.
async fn answer(res: Response) -> (u16, String) {
    let status = res.status().as_u16();
    let body: Value = res.json().await.unwrap_or_default();
    (status, body["code"].as_str().unwrap_or_default().to_owned())
}

#[tokio::test]
async fn no_request_changes_the_content_of_an_attachment() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "aaa").await;
    let b = post_attachment(&server, "b.txt", "bbb").await;
    put(&server, "/api/shared/s.txt", "shared").await;
    let trashed: SharedTrashEntry = {
        put(&server, "/api/shared/t.txt", "from the trash").await;
        request(&server, "POST", "/api/shared-trash")
            .json(&json!({"op": "trash", "path": "t.txt"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    };
    let trashed = trashed.trash_path.unwrap();
    let mut got = Vec::new();

    for (path, body) in [
        ("/api/shared/attachments/a.txt", "new"),
        ("/api/shared/attachments/A.TXT", "new"),
        ("/api/shared/attachments/a.txt", ""),
    ] {
        let res = request(&server, "PUT", path)
            .body(body)
            .send()
            .await
            .unwrap();
        got.push((format!("PUT {path} {body:?}"), answer(res).await, 409));
    }
    for (op, from, to) in [
        ("copy", "s.txt", "attachments/a.txt"),
        ("copy", "s.txt", "attachments/A.TXT"),
        ("copy", "attachments/b.txt", "attachments/a.txt"),
        ("copy", trashed.as_str(), "attachments/a.txt"),
        ("move", "attachments/b.txt", "attachments/a.txt"),
        ("move", "attachments/b.txt", "attachments/A.TXT"),
    ] {
        let res = operate(&server, op, from, to).await;
        got.push((format!("{op} {from} {to}"), answer(res).await, 409));
    }
    let failures: Vec<_> = got
        .iter()
        .filter(|(_, got, status)| *got != (*status, "exists".to_owned()))
        .collect();
    assert!(failures.is_empty(), "{failures:?}");

    let mut got = Vec::new();
    for (path, header, expected) in [
        ("/dav/attachments/a.txt", None, 409),
        ("/dav/attachments/A.TXT", None, 409),
        // A write of a part
        (
            "/dav/attachments/a.txt",
            Some(("Content-Range", "bytes 0-2/3")),
            409,
        ),
        ("/dav/attachments/a.txt", Some(("If-Match", "*")), 412),
        ("/dav/attachments/a.txt", Some(("If-None-Match", "*")), 412),
    ] {
        let mut req = request(&server, "PUT", path).body("new");
        if let Some((name, value)) = header {
            req = req.header(name, value);
        }
        let status = req.send().await.unwrap().status().as_u16();
        got.push((format!("PUT {path} {header:?}"), status, expected));
    }
    let from_trash = format!("/dav/{trashed}");
    for (method, from, to, expected) in [
        ("COPY", "/dav/s.txt", "/dav/attachments/a.txt", 409),
        ("COPY", "/dav/s.txt", "/dav/attachments/A.TXT", 409),
        ("COPY", "/dav/attachments/b.txt", "/dav/attachments/a.txt", 409),
        ("MOVE", "/dav/attachments/b.txt", "/dav/attachments/a.txt", 409),
        ("MOVE", "/dav/attachments/b.txt", "/dav/attachments/A.TXT", 409),
        // From the trash, WebDAV never overwrites
        ("COPY", from_trash.as_str(), "/dav/attachments/a.txt", 412),
    ] {
        let status = dav(&server, method, from, to).await.as_u16();
        got.push((format!("{method} {from} {to}"), status, expected));
    }
    let failures: Vec<_> = got
        .iter()
        .filter(|(_, got, expected)| got != expected)
        .collect();
    assert!(failures.is_empty(), "{failures:?}");

    for (id, name, data) in [(&a.id, "a.txt", "aaa"), (&b.id, "b.txt", "bbb")] {
        assert_eq!(content(&server, &format!("/api/files/{id}")).await, ok(data));
        let by_name = format!("/dav/attachments/{name}");
        assert_eq!(content(&server, &by_name).await, ok(data));
    }
}

/// The reason reaches a sender which is still sending the body.
#[tokio::test]
async fn a_large_put_over_an_attachment_is_answered_with_the_reason() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "aaa").await;
    let res = request(&server, "PUT", "/api/shared/attachments/a.txt")
        .body(vec![b'x'; 8 * 1024 * 1024])
        .send()
        .await
        .unwrap();
    assert_eq!(answer(res).await, (409, "exists".to_owned()));
    assert_eq!(
        content(&server, &format!("/api/files/{}", a.id)).await,
        ok("aaa")
    );
}

#[tokio::test]
async fn a_save_through_a_temporary_name_keeps_the_attachment() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "aaa").await;
    put(&server, "/dav/attachments/a.tmp", "new").await;

    for (to, overwrite, expected) in [
        ("/dav/attachments/a.txt", "T", 409),
        ("/dav/attachments/A.TXT", "T", 409),
        ("/dav/attachments/a.txt", "F", 412),
    ] {
        let status = request(&server, "MOVE", "/dav/attachments/a.tmp")
            .header("Destination", server.url(to))
            .header("Overwrite", overwrite)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "{to} Overwrite: {overwrite}");
    }
    assert_eq!(
        content(&server, &format!("/api/files/{}", a.id)).await,
        ok("aaa")
    );
    assert_eq!(content(&server, "/dav/attachments/a.txt").await, ok("aaa"));
    assert_eq!(content(&server, "/dav/attachments/a.tmp").await, ok("new"));
}

/// Windows and macOS send a new file empty, and then its content.
#[tokio::test]
async fn a_new_attachment_takes_its_content_once() {
    let server = TestServer::start().await;
    for path in ["/dav/attachments/dav.txt", "/api/shared/attachments/rest.txt"] {
        put(&server, path, "").await;
        put(&server, path, "first").await;
        assert_eq!(put_status(&server, path, "second").await, 409, "{path}");
        assert_eq!(put_status(&server, path, "").await, 409, "{path}");
        assert_eq!(content(&server, path).await, ok("first"));
    }

    // One of two which come together
    let path = "/api/shared/attachments/both.txt";
    put(&server, path, "").await;
    let (one, two) = tokio::join!(
        put_status(&server, path, "one"),
        put_status(&server, path, "two")
    );
    let won = if one.is_success() { "one" } else { "two" };
    let lost = if one.is_success() { two } else { one };
    assert_eq!(lost, 409, "{one} {two}");
    assert_eq!(content(&server, path).await, ok(won));

    // An empty attachment of a message stays as it was posted, uploaded or made here
    let uploaded = post_attachment(&server, "uploaded.txt", "").await;
    let made: SharedEntry = request(&server, "PUT", "/api/shared/attachments/made.txt")
        .body("")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let made = made.file_id.unwrap();
    let mut ws = server.ws(ALICE).await;
    ws.post_with(ClientEvent::MessageSend {
        client_id: "c-made".into(),
        body: String::new(),
        attachment_ids: vec![made.clone()],
        reply_to: None,
        silent: false,
    })
    .await;
    for (id, name) in [(&uploaded.id, "uploaded.txt"), (&made, "made.txt")] {
        let path = format!("/dav/attachments/{name}");
        assert_eq!(put_status(&server, &path, "later").await, 409, "{name}");
        assert_eq!(content(&server, &format!("/api/files/{id}")).await, ok(""));
    }
}

#[tokio::test]
async fn a_restore_does_not_replace_the_attachment_of_the_same_name() {
    let server = TestServer::start().await;
    post_attachment(&server, "a.txt", "old").await;
    let entry: SharedTrashEntry = request(&server, "POST", "/api/shared-trash")
        .json(&json!({"op": "trash", "path": "attachments/a.txt"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    put(&server, "/api/shared/attachments/a.txt", "new").await;

    let res = request(&server, "POST", "/api/shared-trash")
        .json(&json!({"op": "restore", "id": entry.id}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer(res).await, (409, "exists".to_owned()));
    let from = format!("/dav/{}", entry.trash_path.unwrap());
    let moved = dav(&server, "MOVE", &from, "/dav/attachments/a.txt").await;
    assert_eq!(moved, 412);
    assert_eq!(content(&server, "/dav/attachments/a.txt").await, ok("new"));
    assert_eq!(content(&server, &from).await, ok("old"));
}

#[tokio::test]
async fn files_of_the_shared_folder_are_still_overwritten() {
    let server = TestServer::start().await;
    put(&server, "/api/shared/s.txt", "first").await;
    put(&server, "/api/shared/s.txt", "second").await;
    put(&server, "/dav/s.txt", "third").await;
    put(&server, "/api/shared/t.txt", "to be replaced").await;
    assert_eq!(operate(&server, "copy", "s.txt", "t.txt").await.status(), 200);
    assert_eq!(content(&server, "/dav/t.txt").await, ok("third"));
    put(&server, "/api/shared/s.txt", "fourth").await;
    assert_eq!(dav(&server, "COPY", "/dav/s.txt", "/dav/t.txt").await, 204);
    assert_eq!(content(&server, "/dav/t.txt").await, ok("fourth"));
    put(&server, "/api/shared/s.txt", "fifth").await;
    assert_eq!(dav(&server, "MOVE", "/dav/s.txt", "/dav/t.txt").await, 204);
    assert_eq!(content(&server, "/dav/t.txt").await, ok("fifth"));
    put(&server, "/api/shared/s.txt", "sixth").await;
    assert_eq!(operate(&server, "move", "s.txt", "t.txt").await.status(), 200);
    assert_eq!(content(&server, "/dav/t.txt").await, ok("sixth"));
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
async fn a_url_without_a_version_is_checked_each_time() {
    let server = TestServer::start().await;
    let a = post_attachment(&server, "a.txt", "old").await;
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

    put(&server, "/api/shared/s.txt", "second").await;

    let path = &paths[2];
    let old = &tags[2];
    let res = request(&server, "GET", path)
        .header("If-None-Match", old)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_ne!(res.headers()["etag"].to_str().unwrap(), old);
    assert_eq!(res.text().await.unwrap(), "second");
    // A part of the old content must not be continued with the new one
    let res = request(&server, "GET", path)
        .header("Range", "bytes=1-")
        .header("If-Range", old)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "second");
}

/// What the listing of `dir` says about the file of this name.
async fn listed(server: &TestServer, dir: &str, name: &str) -> Value {
    let path = match dir {
        "" => "/api/shared".to_owned(),
        dir => format!("/api/shared/{dir}"),
    };
    let listing: Value = send(server, "GET", &path).await.json().await.unwrap();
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
        // Without a version, with only the size, or with one which is not of this content
        assert_eq!(fetched(&server, path).await, checked("old"));
        let sized = format!("{path}?v=3");
        assert_eq!(fetched(&server, &sized).await, checked("old"));
        let other = format!("{path}?v={first}");
        assert_eq!(fetched(&server, &other).await, checked("old"));
    }
    // The time an attachment was posted names no content of it: some were overwritten by earlier versions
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

    put(&server, file, "second").await;
    let second = version(&server, "", "s.txt").await;
    assert_ne!(second, first);
    let stale = format!("{file}?v={first}");
    assert_eq!(fetched(&server, &stale).await, checked("second"));
    let url = format!("{file}?v={second}");
    assert_eq!(fetched(&server, &url).await, kept("second"));
}

#[tokio::test]
async fn a_thumbnail_is_kept_under_the_version_of_its_attachment() {
    let server = TestServer::start().await;
    let pixels = image::RgbImage::from_pixel(64, 64, image::Rgb([10, 0, 0]));
    let mut png = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let part = reqwest::multipart::Part::bytes(png.into_inner())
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
    let current = version(&server, "attachments", &att.file_name).await;
    assert!(fetched(&server, &format!("{thumb}?v={current}")).await.0);
    assert!(!fetched(&server, &format!("{thumb}?v=0")).await.0);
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
        // A folder does not take the place of an attachment
        ("COPY", "/dav/docs", "/dav/attachments/a.txt"),
        ("MOVE", "/dav/docs", "/dav/attachments/a.txt"),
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
        // A folder is answered with the list of what failed
        let failed = status.is_client_error() || status == StatusCode::MULTI_STATUS;
        if !failed || !lost.is_empty() {
            failures.push(format!("{method} {from} {to}: {status}, lost {lost:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
