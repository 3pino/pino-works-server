//! `/dav` の HTTP の結合テスト（PROPFIND・GET・書き込みの拒否・LOCK）。
//! 開発モード（`X-Dev-User`）で利用者を決める。

mod common;

use common::TestServer;
use disnans_shared::{Attachment, ClientEvent, SharedTrashListing};

const ALICE: &str = "alice@test";

fn method(name: &str) -> reqwest::Method {
    reqwest::Method::from_bytes(name.as_bytes()).unwrap()
}

async fn upload(server: &TestServer, name: &str, data: &[u8]) -> Attachment {
    let part = reqwest::multipart::Part::bytes(data.to_vec())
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
    assert_eq!(res.status(), 200);
    res.json().await.unwrap()
}

/// 添付を投稿して、本文（メッセージ）に付ける
async fn post_attachment(server: &TestServer, name: &str, data: &[u8]) {
    let a = upload(server, name, data).await;
    let mut ws = server.ws(ALICE).await;
    ws.post_with(ClientEvent::MessageSend {
        client_id: format!("c-{name}"),
        body: String::new(),
        attachment_ids: vec![a.id],
        reply_to: None,
        silent: false,
    })
    .await;
}

fn dav(server: &TestServer, m: &str, path: &str) -> reqwest::RequestBuilder {
    server
        .http
        .request(method(m), server.url(path))
        .header("X-Dev-User", ALICE)
}

#[tokio::test]
async fn root_lists_the_attachments_folder() {
    let server = TestServer::start().await;
    let res = dav(&server, "PROPFIND", "/dav/")
        .header("Depth", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 207, "{}", res.text().await.unwrap());
    let body = res.text().await.unwrap();
    assert!(body.contains("/dav/attachments/"), "{body}");
}

#[tokio::test]
async fn posted_attachments_are_listed_and_readable() {
    let server = TestServer::start().await;
    post_attachment(&server, "report.txt", b"hello dav").await;
    // 投稿前のアップロードは見えない
    upload(&server, "draft.txt", b"not posted").await;

    let res = dav(&server, "PROPFIND", "/dav/attachments/")
        .header("Depth", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 207);
    let body = res.text().await.unwrap();
    assert!(body.contains("report.txt"), "{body}");
    assert!(!body.contains("draft.txt"), "{body}");

    let res = dav(&server, "GET", "/dav/attachments/report.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.bytes().await.unwrap().as_ref(), b"hello dav");

    let res = dav(&server, "GET", "/dav/attachments/draft.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
}

#[tokio::test]
async fn range_reads_work() {
    let server = TestServer::start().await;
    post_attachment(&server, "range.txt", b"0123456789").await;
    let res = dav(&server, "GET", "/dav/attachments/range.txt")
        .header("Range", "bytes=2-4")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 206);
    assert_eq!(res.bytes().await.unwrap().as_ref(), b"234");
}

#[tokio::test]
async fn attachments_accept_new_files_and_keep_the_reserved_folder() {
    let server = TestServer::start().await;
    post_attachment(&server, "keep.txt", b"keep").await;

    // 同じ名前には書けない。新しい添付は直接作れる
    let res = dav(&server, "PUT", "/dav/attachments/keep.txt")
        .body("changed")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 409);
    let res = dav(&server, "PUT", "/dav/attachments/new.txt")
        .body("fresh")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.status());
    let res = dav(&server, "GET", "/dav/attachments/keep.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(res.text().await.unwrap(), "keep");

    // 名前の変更（attachments の中だけ）
    let res = dav(&server, "MOVE", "/dav/attachments/new.txt")
        .header("Destination", server.url("/dav/attachments/renamed.txt"))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "MOVE {}", res.status());
    assert_eq!(
        dav(&server, "GET", "/dav/attachments/new.txt")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    // 予約のフォルダそのもの・フォルダの作成は拒否
    for (m, path) in [
        ("MKCOL", "/dav/attachments/newdir"),
        ("DELETE", "/dav/attachments"),
        ("DELETE", "/dav/attachments/"),
        ("DELETE", "/dav"),
    ] {
        let res = dav(&server, m, path).send().await.unwrap();
        assert!(
            matches!(res.status().as_u16(), 403 | 405),
            "{m} {path} -> {}",
            res.status()
        );
    }
    // 添付のフォルダを消そうとして、中身も消えていないこと
    let res = dav(&server, "PROPFIND", "/dav/attachments/")
        .header("Depth", "1")
        .send()
        .await
        .unwrap();
    let body = res.text().await.unwrap();
    assert!(
        body.contains("keep.txt") && body.contains("renamed.txt"),
        "{body}"
    );

    // 共有フォルダへは移動できない（コピーだけ）
    let res = dav(&server, "MOVE", "/dav/attachments/renamed.txt")
        .header("Destination", server.url("/dav/moved.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403, "MOVE 先が共有フォルダ");
    assert_eq!(
        dav(&server, "GET", "/dav/attachments/renamed.txt")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}
#[tokio::test]
async fn paths_outside_the_listing_are_not_found() {
    let server = TestServer::start().await;
    post_attachment(&server, "a.txt", b"a").await;
    for path in [
        "/dav/nothing",
        "/dav/attachments/nothing.txt",
        "/dav/attachments/..%2F..%2Fdata",
        "/dav/attachments/a.txt/x",
    ] {
        let res = dav(&server, "GET", path).send().await.unwrap();
        // 見つからない（404）か、不正なパス（400）。どちらでも本文は返らない
        assert!(
            res.status() == 404 || res.status() == 400,
            "{path} -> {}",
            res.status()
        );
    }
}

#[tokio::test]
async fn lock_and_unlock_are_available_for_windows_clients() {
    let server = TestServer::start().await;
    post_attachment(&server, "lock.txt", b"l").await;
    let res = dav(&server, "LOCK", "/dav/attachments/lock.txt")
        .header("Timeout", "Second-60")
        .body(
            r#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());
}

const LOCKINFO: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>"#;

/// LOCKs the file and gives the `If` header which a holder of the lock sends.
async fn lock(server: &TestServer, path: &str) -> String {
    let res = dav(server, "LOCK", path)
        .header("Timeout", "Second-3600")
        .body(LOCKINFO)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let token = res.headers().get("lock-token").unwrap().to_str().unwrap();
    format!("({token})")
}

async fn status(request: reqwest::RequestBuilder) -> u16 {
    request.send().await.unwrap().status().as_u16()
}

async fn rename(server: &TestServer, from: &str, to: &str) -> u16 {
    status(dav(server, "MOVE", from).header("Destination", server.url(to))).await
}

async fn text(server: &TestServer, path: &str) -> (u16, String) {
    let res = dav(server, "GET", path).send().await.unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

/// Windows sends this DELETE by itself after a copy over a file was refused.
#[tokio::test]
async fn a_delete_under_the_lock_of_a_refused_put_keeps_the_attachment() {
    let server = TestServer::start().await;
    post_attachment(&server, "kept.txt", b"original").await;
    let path = "/dav/attachments/kept.txt";
    let held = lock(&server, path).await;
    let put = dav(&server, "PUT", path)
        .header("If", &held)
        .body("changed");
    assert_eq!(status(put).await, 409);
    let delete = dav(&server, "DELETE", path).header("If", &held);
    assert_eq!(status(delete).await, 423);
    let again = dav(&server, "DELETE", path).header("If", &held);
    assert_eq!(status(again).await, 423);
    assert_eq!(text(&server, path).await, (200, "original".to_owned()));

    // The lock is gone, so the file can be renamed and deleted although no UNLOCK came
    let renamed = "/dav/attachments/renamed.txt";
    assert_eq!(rename(&server, path, renamed).await, 201);
    assert_eq!(status(dav(&server, "DELETE", renamed)).await, 204);
}

#[tokio::test]
async fn other_deletes_under_a_lock_are_not_refused() {
    let server = TestServer::start().await;
    // Without a refused PUT
    post_attachment(&server, "mine.txt", b"mine").await;
    let path = "/dav/attachments/mine.txt";
    let held = lock(&server, path).await;
    let delete = dav(&server, "DELETE", path).header("If", &held);
    assert_eq!(status(delete).await, 204);

    // A new file is sent empty, and its content next
    let path = "/dav/attachments/new.txt";
    assert_eq!(status(dav(&server, "PUT", path).body("")).await, 201);
    let held = lock(&server, path).await;
    let put = dav(&server, "PUT", path).header("If", &held).body("new");
    assert!(status(put).await < 300);
    let delete = dav(&server, "DELETE", path).header("If", &held);
    assert_eq!(status(delete).await, 204);
}

#[tokio::test]
async fn an_attachment_deleted_over_webdav_can_be_restored() {
    let server = TestServer::start().await;
    let a = upload(&server, "gone.txt", b"original").await;
    let mut ws = server.ws(ALICE).await;
    ws.post_with(ClientEvent::MessageSend {
        client_id: "c".into(),
        body: String::new(),
        attachment_ids: vec![a.id.clone()],
        reply_to: None,
        silent: false,
    })
    .await;
    let path = "/dav/attachments/gone.txt";
    // rclone: a refused PUT without a lock, then DELETE
    assert_eq!(status(dav(&server, "PUT", path).body("changed")).await, 409);
    assert_eq!(status(dav(&server, "DELETE", path)).await, 204);
    let file = format!("/api/files/{}", a.id);
    assert_eq!(text(&server, &file).await.0, 410);
    assert!(server.messages("").await[0].attachments[0].deleted);

    let trash: SharedTrashListing = server.get_json(ALICE, "/api/shared-trash").await;
    let [entry] = trash.entries.as_slice() else {
        panic!("{:?}", trash.entries);
    };
    assert_eq!(entry.original_path, "attachments/gone.txt");
    let restore = server
        .post_json(
            ALICE,
            "/api/shared-trash",
            &serde_json::json!({"op": "restore", "id": entry.id}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(restore.status(), 200);
    assert_eq!(text(&server, &file).await, (200, "original".to_owned()));
    assert!(!server.messages("").await[0].attachments[0].deleted);
}

/// What Windows sends after writing a file. It removes the file when this fails.
async fn proppatch(server: &TestServer, path: &str, properties: &str) -> (u16, String) {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8" ?><D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:"><D:set><D:prop>{properties}</D:prop></D:set></D:propertyupdate>"#
    );
    let res = dav(server, "PROPPATCH", path)
        .body(body)
        .send()
        .await
        .unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

#[tokio::test]
async fn the_modification_time_windows_sets_is_kept_for_shared_files() {
    let server = TestServer::start().await;
    assert_eq!(status(dav(&server, "MKCOL", "/dav/docs")).await, 201);
    let path = "/dav/docs/a.txt";
    assert_eq!(status(dav(&server, "PUT", path).body("a")).await, 201);
    post_attachment(&server, "posted.txt", b"p").await;
    let posted = "/dav/attachments/posted.txt";
    let posted_at = modified(&server, "attachments/posted.txt").await;

    let windows = "<Z:Win32CreationTime>Mon, 04 Mar 2024 21:07:08 GMT</Z:Win32CreationTime>\
        <Z:Win32LastModifiedTime>Mon, 04 Mar 2024 21:07:08 GMT</Z:Win32LastModifiedTime>\
        <Z:Win32FileAttributes>00000020</Z:Win32FileAttributes>";
    for target in [path, posted] {
        let (status, body) = proppatch(&server, target, windows).await;
        assert_eq!(status, 207, "{body}");
        assert!(body.contains("200 OK") && !body.contains("403"), "{body}");
    }
    assert_eq!(modified(&server, "docs/a.txt").await, 1_709_586_428_000);
    assert_eq!(modified(&server, "attachments/posted.txt").await, posted_at);

    // A property of a client's own is not kept
    let (status, body) = proppatch(&server, path, r#"<x:note xmlns:x="urn:x">n</x:note>"#).await;
    assert_eq!(status, 207, "{body}");
    assert!(body.contains("403 Forbidden"), "{body}");
}

/// The modification time (ms) in the listing of the shared folder.
async fn modified(server: &TestServer, path: &str) -> i64 {
    let (folder, name) = path.rsplit_once('/').unwrap();
    let listing: serde_json::Value = server
        .get_json(ALICE, &format!("/api/shared/{folder}"))
        .await;
    let entries = listing["entries"].as_array().unwrap();
    let entry = entries.iter().find(|e| e["name"] == name).unwrap();
    entry["modified"].as_i64().unwrap()
}

/// The letters of a name can be composed (NFC) or not (NFD). Names on disk are composed.
#[tokio::test]
async fn a_decomposed_name_is_taken_by_the_composed_one() {
    let server = TestServer::start().await;
    // ガ-é.txt
    let composed = "\u{30ac}-\u{e9}.txt";
    let decomposed = "\u{30ab}\u{3099}-e\u{301}.txt";
    let dav_path = format!("/dav/attachments/{composed}");
    let put = dav(&server, "PUT", &dav_path).body("first");
    assert_eq!(status(put).await, 201);
    let other = format!("/dav/attachments/{decomposed}");
    let put = dav(&server, "PUT", &other).body("second");
    assert_eq!(status(put).await, 409);
    let rest = format!("/api/shared/attachments/{decomposed}");
    assert_eq!(status(dav(&server, "PUT", &rest).body("second")).await, 409);
    assert_eq!(text(&server, &dav_path).await, (200, "first".to_owned()));

    // A name which cannot be taken as it is
    let unusable = "/dav/attachments/e\u{301}.txt";
    assert_eq!(status(dav(&server, "PUT", unusable).body("x")).await, 403);
}

#[tokio::test]
async fn options_advertises_the_methods_and_dav_class() {
    let server = TestServer::start().await;
    post_attachment(&server, "opt.txt", b"o").await;
    // 添付（ファイル）には読み取りと書き込みの印が付く。フォルダには PROPFIND など
    let res = dav(&server, "OPTIONS", "/dav/attachments/opt.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let allow = res
        .headers()
        .get("allow")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(allow.contains("GET") && allow.contains("LOCK"), "{allow}");
    let res = dav(&server, "OPTIONS", "/dav/").send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers().get("dav").is_some(), "DAV: ヘッダーがある");
    let allow = res
        .headers()
        .get("allow")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(allow.contains("PROPFIND"), "{allow}");
}
