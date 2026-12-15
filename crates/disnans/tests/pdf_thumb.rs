//! PDF のサムネイル（1 ページ目の WebP）の結合テスト。
//!
//! 添付はアップロードのときと、起動のあとに作る。共有フォルダのファイルは、`?thumb=1` で頼まれたときに作る。
//! `pdftoppm`（poppler-utils）が無い環境では、作る試験は飛ばす。

mod common;

use std::process::{Command, Stdio};

use common::TestServer;
use disnans_server::files;
use disnans_shared::Attachment;
use image::ImageFormat;
use serde_json::json;

const ALICE: &str = "alice@test";

/// 1 ページだけの最小の PDF（`width` x `height` pt）。xref も正しく作る。
fn pdf(width: u32, height: u32) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] >>"),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn poppler_installed() -> bool {
    Command::new("pdftoppm")
        .arg("-v")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

async fn upload(server: &TestServer, name: &str, mime: &str, data: Vec<u8>) -> Attachment {
    let part = reqwest::multipart::Part::bytes(data)
        .file_name(name.to_owned())
        .mime_str(mime)
        .unwrap();
    let res = server
        .http
        .post(server.url("/api/files"))
        .header("X-Dev-User", ALICE)
        .multipart(reqwest::multipart::Form::new().part("file", part))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());
    res.json().await.unwrap()
}

/// WebP の大きさ。poppler は短い辺を切り上げることがあるので、短い辺は 1px の差を許す（比べるのは、許す大きさに直したもの）。
fn size_of(bytes: &[u8]) -> (u32, u32) {
    let img = image::load_from_memory_with_format(bytes, ImageFormat::WebP).unwrap();
    let fix = |edge: u32| if edge == 241 { 240 } else { edge };
    (fix(img.width()), fix(img.height()))
}

async fn thumb_of(server: &TestServer, id: &str) -> reqwest::Response {
    server
        .get(ALICE, &format!("/api/files/{id}/thumb"))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_pdf_attachment_gets_a_thumbnail_at_upload() {
    if !poppler_installed() {
        eprintln!("pdftoppm が無いので、この試験は飛ばします");
        return;
    }
    let server = TestServer::start().await;
    let att = upload(&server, "doc.pdf", "application/pdf", pdf(200, 100)).await;
    // 本体は変換しない（種類も名前もそのまま）
    assert_eq!(att.mime, "application/pdf");
    assert_eq!(att.file_name, "doc.pdf");
    assert_eq!((att.width, att.height), (None, None));
    assert!(att.has_thumb);

    let res = thumb_of(&server, &att.id).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/webp");
    // 200x100 のページを、長辺 480 にする
    assert_eq!(size_of(&res.bytes().await.unwrap()), (480, 240));

    let body = server
        .get(ALICE, &format!("/api/files/{}", att.id))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), pdf(200, 100).as_slice());
}

#[tokio::test]
async fn whether_it_is_a_pdf_is_decided_by_content() {
    let server = TestServer::start().await;
    // 名前が PDF でも、中身が違えば作らない
    let fake = upload(&server, "fake.pdf", "application/pdf", b"hello".to_vec()).await;
    assert!(!fake.has_thumb);
    assert_eq!(thumb_of(&server, &fake.id).await.status(), 404);

    if !poppler_installed() {
        eprintln!("pdftoppm が無いので、この試験の後半は飛ばします");
        return;
    }
    // 種類も名前も PDF でなくても、中身が PDF なら作る
    let real = upload(
        &server,
        "scan.bin",
        "application/octet-stream",
        pdf(100, 100),
    )
    .await;
    assert!(real.has_thumb);
    assert_eq!(thumb_of(&server, &real.id).await.status(), 200);
}

#[tokio::test]
async fn old_pdf_attachments_get_thumbnails_after_start() {
    if !poppler_installed() {
        eprintln!("pdftoppm が無いので、この試験は飛ばします");
        return;
    }
    let server = TestServer::start().await;
    let att = upload(&server, "old.pdf", "application/pdf", pdf(100, 200)).await;
    assert!(att.has_thumb);
    // このサムネイルを作る前のアップロードに戻す
    std::fs::remove_file(files::thumb_path(&server.state.config, &att.id)).unwrap();
    sqlx::query("UPDATE files SET has_thumb = 0 WHERE id = ?")
        .bind(&att.id)
        .execute(&server.state.pool)
        .await
        .unwrap();
    assert_eq!(thumb_of(&server, &att.id).await.status(), 404);

    let made = files::backfill_pdf_thumbs(&server.state).await.unwrap();
    assert_eq!(made, 1);
    let res = thumb_of(&server, &att.id).await;
    assert_eq!(res.status(), 200);
    assert_eq!(size_of(&res.bytes().await.unwrap()), (240, 480));
    let has_thumb: bool = sqlx::query_scalar("SELECT has_thumb FROM files WHERE id = ?")
        .bind(&att.id)
        .fetch_one(&server.state.pool)
        .await
        .unwrap();
    assert!(has_thumb);
    // 2 回目は、作るものが無い
    assert_eq!(files::backfill_pdf_thumbs(&server.state).await.unwrap(), 0);
}

fn shared(server: &TestServer, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
    server
        .http
        .request(method, server.url(path))
        .header("X-Dev-User", ALICE)
}

async fn put(server: &TestServer, path: &str, body: Vec<u8>) {
    let res = shared(server, reqwest::Method::PUT, path)
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{path}: {}", res.status());
}

fn thumb_files(server: &TestServer) -> usize {
    std::fs::read_dir(server.dir.path().join("thumbs"))
        .unwrap()
        .count()
}

#[tokio::test]
async fn a_shared_pdf_gets_a_thumbnail_when_asked_and_it_follows_the_file() {
    if !poppler_installed() {
        eprintln!("pdftoppm が無いので、この試験は飛ばします");
        return;
    }
    let server = TestServer::start().await;
    let res = shared(&server, reqwest::Method::POST, "/api/shared")
        .json(&json!({"op": "mkdir", "path": "docs"}))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    put(&server, "/api/shared/docs/a.pdf", pdf(200, 100)).await;
    assert_eq!(thumb_files(&server), 0, "頼まれるまで作らない");

    let res = shared(
        &server,
        reqwest::Method::GET,
        "/api/shared/docs/a.pdf?thumb=1",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/webp");
    assert_eq!(res.headers()["x-content-type-options"], "nosniff");
    // 同じ URL で中身が変わりうるので、毎回確認させる
    assert_eq!(res.headers()["cache-control"], "private, no-cache");
    assert_eq!(size_of(&res.bytes().await.unwrap()), (480, 240));
    assert_eq!(thumb_files(&server), 1);

    // 2 回目は、置き場のものを返す
    let again = shared(
        &server,
        reqwest::Method::GET,
        "/api/shared/docs/a.pdf?thumb=1",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(size_of(&again.bytes().await.unwrap()), (480, 240));
    assert_eq!(thumb_files(&server), 1);

    // ファイルが変わると、サムネイルも変わる（古い版は消える）
    put(&server, "/api/shared/docs/a.pdf", pdf(100, 200)).await;
    let changed = shared(
        &server,
        reqwest::Method::GET,
        "/api/shared/docs/a.pdf?thumb=1",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(size_of(&changed.bytes().await.unwrap()), (240, 480));
    assert_eq!(thumb_files(&server), 1);

    // thumb の無い要求は、ふつうに中身
    let body = shared(&server, reqwest::Method::GET, "/api/shared/docs/a.pdf")
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), pdf(100, 200).as_slice());
}

#[tokio::test]
async fn a_shared_file_that_is_not_a_pdf_has_no_thumbnail() {
    let server = TestServer::start().await;
    shared(&server, reqwest::Method::POST, "/api/shared")
        .json(&json!({"op": "mkdir", "path": "docs"}))
        .send()
        .await
        .unwrap();
    put(&server, "/api/shared/docs/a.txt", b"hello".to_vec()).await;
    put(&server, "/api/shared/docs/fake.pdf", b"hello".to_vec()).await;
    for path in ["a.txt", "fake.pdf"] {
        let res = shared(
            &server,
            reqwest::Method::GET,
            &format!("/api/shared/docs/{path}?thumb=1"),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), 404, "{path}");
    }
    assert_eq!(thumb_files(&server), 0);
}
