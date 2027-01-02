//! 条件付きの `PUT`（`If-Match`・`If-None-Match`）: 本文を受け取っている間にファイルが変わったら、
//! 置き換えずに 412 を返す。

mod common;

use std::time::Duration;

use common::TestServer;
use reqwest::{Method, RequestBuilder, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const ALICE: &str = "alice@test";
const LOCKINFO: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>"#;

fn request(server: &TestServer, method: &str, path: &str) -> RequestBuilder {
    server
        .http
        .request(
            Method::from_bytes(method.as_bytes()).unwrap(),
            server.url(path),
        )
        .header("X-Dev-User", ALICE)
}

async fn put(server: &TestServer, path: &str, data: &str) {
    let res = request(server, "PUT", path).body(data.to_owned()).send();
    let status = res.await.unwrap().status();
    assert!(status.is_success(), "PUT {path}: {status}");
}

async fn content(server: &TestServer, path: &str) -> (u16, String) {
    let res = request(server, "GET", path).send().await.unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

async fn etag(server: &TestServer, path: &str) -> String {
    let res = request(server, "GET", path).send().await.unwrap();
    assert_eq!(res.status(), 200, "{path}");
    res.headers()["etag"].to_str().unwrap().to_owned()
}

/// Files of the shared folder which are still being received.
fn receiving(server: &TestServer) -> Vec<u64> {
    std::fs::read_dir(server.state.config.shared_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".disnans-tmp-"))
        .map(|e| e.metadata().map_or(0, |m| m.len()))
        .collect()
}

/// A `PUT` of which the server has the first part: it has looked at the conditions, and waits for the rest.
struct Sending {
    connection: TcpStream,
}

impl Sending {
    /// `path` is a file right under the shared folder.
    async fn start(server: &TestServer, path: &str, headers: &[(&str, &str)]) -> Sending {
        let mut head = format!(
            "PUT {path} HTTP/1.1\r\nHost: {}\r\nX-Dev-User: {ALICE}\r\nContent-Length: 12\r\nConnection: close\r\n",
            server.addr
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\nfirst ");
        let mut connection = TcpStream::connect(server.addr).await.unwrap();
        connection.write_all(head.as_bytes()).await.unwrap();
        for _ in 0..1000 {
            if receiving(server) == [6] {
                return Sending { connection };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server did not start to receive {path}");
    }

    /// Sends the rest of the content and gives the status of the answer.
    async fn finish(mut self) -> u16 {
        self.connection.write_all(b"second").await.unwrap();
        let mut answer = Vec::new();
        self.connection.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer);
        let status = answer.split(' ').nth(1);
        status.and_then(|s| s.parse().ok()).expect("a status line")
    }
}

#[tokio::test]
async fn a_file_which_changed_while_the_content_arrived_is_not_replaced() {
    for other in ["/dav/a.txt", "/api/shared/a.txt"] {
        let server = TestServer::start().await;
        put(&server, "/dav/a.txt", "as it was").await;
        let before = etag(&server, "/dav/a.txt").await;

        let sending = Sending::start(&server, "/dav/a.txt", &[("If-Match", &before)]).await;
        put(&server, other, "written meanwhile").await;
        assert_eq!(sending.finish().await, 412, "{other}");

        let now = content(&server, "/dav/a.txt").await;
        assert_eq!(now, (200, "written meanwhile".to_owned()), "{other}");
        assert!(receiving(&server).is_empty(), "{other}");
    }
}

#[tokio::test]
async fn a_file_which_did_not_change_is_replaced() {
    let server = TestServer::start().await;
    put(&server, "/dav/a.txt", "as it was").await;
    let before = etag(&server, "/dav/a.txt").await;

    let sending = Sending::start(&server, "/dav/a.txt", &[("If-Match", &before)]).await;
    assert_eq!(sending.finish().await, 204);

    let now = content(&server, "/dav/a.txt").await;
    assert_eq!(now, (200, "first second".to_owned()));
}

#[tokio::test]
async fn a_file_deleted_or_renamed_while_the_content_arrived_does_not_come_back() {
    for method in ["DELETE", "MOVE"] {
        let server = TestServer::start().await;
        put(&server, "/dav/a.txt", "as it was").await;
        let before = etag(&server, "/dav/a.txt").await;

        let sending = Sending::start(&server, "/dav/a.txt", &[("If-Match", &before)]).await;
        let res = request(&server, method, "/dav/a.txt")
            .header("Destination", server.url("/dav/b.txt"))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success(), "{method}: {}", res.status());
        assert_eq!(sending.finish().await, 412, "{method}");

        let gone = content(&server, "/dav/a.txt").await.0;
        assert_eq!(gone, StatusCode::NOT_FOUND.as_u16(), "{method}");
    }
}

#[tokio::test]
async fn a_new_file_does_not_replace_one_made_while_its_content_arrived() {
    let server = TestServer::start().await;
    let sending = Sending::start(&server, "/dav/new.txt", &[("If-None-Match", "*")]).await;
    put(&server, "/dav/new.txt", "made meanwhile").await;
    assert_eq!(sending.finish().await, 412);

    let now = content(&server, "/dav/new.txt").await;
    assert_eq!(now, (200, "made meanwhile".to_owned()));
    assert!(receiving(&server).is_empty());
}

#[tokio::test]
async fn of_two_new_files_of_one_name_only_one_is_made() {
    let server = TestServer::start().await;
    let first = Sending::start(&server, "/dav/new.txt", &[("If-None-Match", "*")]).await;
    let second = request(&server, "PUT", "/dav/new.txt")
        .header("If-None-Match", "*")
        .body("second writer")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 201);
    assert_eq!(first.finish().await, 412);
    let now = content(&server, "/dav/new.txt").await;
    assert_eq!(now, (200, "second writer".to_owned()));
}

#[tokio::test]
async fn a_write_without_a_condition_still_replaces() {
    let server = TestServer::start().await;
    put(&server, "/dav/a.txt", "as it was").await;

    let sending = Sending::start(&server, "/dav/a.txt", &[]).await;
    put(&server, "/dav/a.txt", "written meanwhile").await;
    assert_eq!(sending.finish().await, 204);

    let now = content(&server, "/dav/a.txt").await;
    assert_eq!(now, (200, "first second".to_owned()));
}

#[tokio::test]
async fn the_holder_of_a_lock_keeps_it_when_a_write_is_refused() {
    let server = TestServer::start().await;
    put(&server, "/dav/a.txt", "as it was").await;
    let before = etag(&server, "/dav/a.txt").await;
    let lock = request(&server, "LOCK", "/dav/a.txt")
        .header("Timeout", "Second-3600")
        .body(LOCKINFO)
        .send()
        .await
        .unwrap();
    assert_eq!(lock.status(), 200);
    let token = lock.headers()["lock-token"].to_str().unwrap();
    let held = format!("({token})");

    let headers = [("If", held.as_str()), ("If-Match", before.as_str())];
    let sending = Sending::start(&server, "/dav/a.txt", &headers).await;
    // The REST API does not know the locks of WebDAV
    put(&server, "/api/shared/a.txt", "written meanwhile").await;
    assert_eq!(sending.finish().await, 412);
    let now = content(&server, "/dav/a.txt").await;
    assert_eq!(now, (200, "written meanwhile".to_owned()));

    let without = request(&server, "PUT", "/dav/a.txt").body("other");
    assert_eq!(without.send().await.unwrap().status(), 423);
    let current = etag(&server, "/dav/a.txt").await;
    let again = request(&server, "PUT", "/dav/a.txt")
        .header("If", &held)
        .header("If-Match", current)
        .body("mine")
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 204);
    assert_eq!(content(&server, "/dav/a.txt").await, (200, "mine".to_owned()));
}

/// The refusals of `attachments/` are the same with a condition: its contents are never replaced.
#[tokio::test]
async fn a_condition_does_not_change_the_rules_of_the_attachments() {
    let server = TestServer::start().await;
    let path = "/dav/attachments/a.txt";
    put(&server, path, "").await;
    let empty = etag(&server, path).await;
    put(&server, path, "content").await;

    for (name, value) in [
        ("If-Match", empty.as_str()),
        ("If-Match", "*"),
        ("If-None-Match", "*"),
    ] {
        let status = request(&server, "PUT", path)
            .header(name, value)
            .body("other")
            .send()
            .await
            .unwrap()
            .status();
        assert!(
            status == 409 || status == 412,
            "{name}: {value}: {status}"
        );
        assert_eq!(content(&server, path).await, (200, "content".to_owned()));
    }
}
