//! 共有フォルダのルールの結合テスト。
//! 直下にも普通にファイルを置ける。`attachments` と `.trash` は予約名。

mod common;

use common::TestServer;

const ALICE: &str = "alice@test";

fn dav(server: &TestServer, m: &str, path: &str) -> reqwest::RequestBuilder {
    server
        .http
        .request(reqwest::Method::from_bytes(m.as_bytes()).unwrap(), server.url(path))
        .header("X-Dev-User", ALICE)
}

fn shared(server: &TestServer) -> std::path::PathBuf {
    server.state.config.shared_dir()
}

async fn status(server: &TestServer, m: &str, path: &str, body: Option<&str>) -> u16 {
    let mut b = dav(server, m, path);
    if let Some(body) = body {
        b = b.body(body.to_owned());
    }
    b.send().await.unwrap().status().as_u16()
}

async fn op(server: &TestServer, body: serde_json::Value) -> reqwest::Response {
    server
        .http
        .post(server.url("/api/shared"))
        .header("X-Dev-User", ALICE)
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn files_at_the_root_are_ordinary_files() {
    let server = TestServer::start().await;
    let dir = shared(&server);
    assert_eq!(status(&server, "PUT", "/api/shared/new.txt", Some("x")).await, 200);
    assert_eq!(status(&server, "PUT", "/dav/dav.txt", Some("y")).await, 201);
    assert_eq!(status(&server, "GET", "/api/shared/new.txt", None).await, 200);

    std::fs::create_dir_all(dir.join("d")).unwrap();
    std::fs::write(dir.join("d").join("a.txt"), b"a").unwrap();
    let res = op(&server, serde_json::json!({"op": "copy", "from": "d/a.txt", "to": "b.txt"})).await;
    assert!(res.status().is_success(), "{}", res.status());
    let res = op(&server, serde_json::json!({"op": "move", "from": "d/a.txt", "to": "c.txt"})).await;
    assert!(res.status().is_success(), "{}", res.status());
    assert!(dir.join("b.txt").is_file() && dir.join("c.txt").is_file());

    assert_eq!(status(&server, "DELETE", "/api/shared/new.txt", None).await, 204);
    assert!(!dir.join("new.txt").exists());
}

#[tokio::test]
async fn folders_can_be_made_at_the_root_but_not_reserved_names() {
    let server = TestServer::start().await;
    assert!(op(&server, serde_json::json!({"op": "mkdir", "path": "photos"})).await.status().is_success());
    for name in ["attachments", "Attachments", ".trash", ".TRASH"] {
        let res = op(&server, serde_json::json!({"op": "mkdir", "path": name})).await;
        assert_eq!(res.status(), 403, "{name}");
        let body: serde_json::Value = res.json().await.unwrap();
        assert!(body["message"].as_str().unwrap().contains("使用できません"), "{body}");
    }
    assert_eq!(status(&server, "PUT", "/api/shared/.Trash", Some("x")).await, 403);
    assert!(!shared(&server).join(".Trash").exists());
}

// ---- アップロード時は、添付の名前の [ ] | を _ に直す ----

async fn upload_status(server: &TestServer, name: &str) -> (u16, serde_json::Value) {
    let part = reqwest::multipart::Part::bytes(b"data".to_vec())
        .file_name(name.to_owned())
        .mime_str("text/plain")
        .unwrap();
    let form = reqwest::multipart::Form::new().part("file", part);
    let res = server
        .http
        .post(server.url("/api/files"))
        .header("X-Dev-User", ALICE)
        .multipart(form)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let body = res.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

#[tokio::test]
async fn attachment_names_with_brackets_or_bar_are_normalized_at_upload() {
    let server = TestServer::start().await;
    for (name, expected) in [("a[1].txt", "a_1_.txt"), ("x]y.png", "x_y.png"), ("p|q.pdf", "p_q.pdf")] {
        let (status, body) = upload_status(&server, name).await;
        assert_eq!(status, 200, "{name}");
        assert_eq!(body["file_name"], expected, "{name}");
    }
    // ふつうの名前は今までどおり（同じ名前は name (2) になる）
    assert_eq!(upload_status(&server, "report.txt").await.0, 200);
    assert_eq!(upload_status(&server, "report.txt").await.1["file_name"], "report (2).txt");
}
