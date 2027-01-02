//! Thumbnails of images in the share (`GET /api/shared/{path}?thumb=1`).

mod common;

use std::io::Cursor;

use common::TestServer;
use disnans_shared::{Attachment, ClientEvent};
use image::{ImageFormat, RgbImage};
use serde_json::json;

const ALICE: &str = "alice@test";

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    RgbImage::from_pixel(width, height, image::Rgb([200, 10, 10]))
        .write_to(&mut out, ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn request(server: &TestServer, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
    server
        .http
        .request(method, server.url(path))
        .header("X-Dev-User", ALICE)
}

async fn get(server: &TestServer, path: &str) -> reqwest::Response {
    request(server, reqwest::Method::GET, path)
        .send()
        .await
        .unwrap()
}

async fn put(server: &TestServer, path: &str, body: Vec<u8>) {
    let res = request(server, reqwest::Method::PUT, path)
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{path}: {}", res.status());
}

/// The size of the WebP answered
async fn size(res: reqwest::Response) -> (u32, u32) {
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/webp");
    let bytes = res.bytes().await.unwrap();
    let image = image::load_from_memory_with_format(&bytes, ImageFormat::WebP).unwrap();
    (image.width(), image.height())
}

fn thumb_files(server: &TestServer) -> usize {
    std::fs::read_dir(server.dir.path().join("thumbs"))
        .unwrap()
        .count()
}

#[tokio::test]
async fn a_shared_image_gets_a_thumbnail_when_asked_and_it_follows_the_file() {
    let server = TestServer::start().await;
    let res = request(&server, reqwest::Method::POST, "/api/shared")
        .json(&json!({"op": "mkdir", "path": "pics"}))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    put(&server, "/api/shared/pics/a.png", png(960, 480)).await;
    assert_eq!(thumb_files(&server), 0);

    let thumb = "/api/shared/pics/a.png?thumb=1";
    assert_eq!(size(get(&server, thumb).await).await, (480, 240));
    assert_eq!(size(get(&server, thumb).await).await, (480, 240));
    assert_eq!(thumb_files(&server), 1);

    put(&server, "/api/shared/pics/a.png", png(480, 960)).await;
    assert_eq!(size(get(&server, thumb).await).await, (240, 480));
    assert_eq!(thumb_files(&server), 1);

    // what has no picture
    put(&server, "/api/shared/pics/b.png", b"hello".to_vec()).await;
    for path in ["pics/b.png", "pics/none.png", "pics"] {
        let res = get(&server, &format!("/api/shared/{path}?thumb=1")).await;
        assert_eq!(res.status(), 404, "{path}");
    }
    assert_eq!(thumb_files(&server), 1);
}

/// Disnans asks by the attachment's ID and Fixplor by its place in the share: one copy serves both
#[tokio::test]
async fn an_attachment_has_one_thumbnail_by_its_id_and_by_its_path() {
    let server = TestServer::start().await;
    let part = reqwest::multipart::Part::bytes(png(960, 480))
        .file_name("pic.png")
        .mime_str("image/png")
        .unwrap();
    let res = request(&server, reqwest::Method::POST, "/api/files")
        .multipart(reqwest::multipart::Form::new().part("file", part))
        .send()
        .await
        .unwrap();
    let att: Attachment = res.json().await.unwrap();
    let mut ws = server.ws(ALICE).await;
    ws.post_with(ClientEvent::MessageSend {
        client_id: "c-pic".into(),
        body: String::new(),
        attachment_ids: vec![att.id.clone()],
        reply_to: None,
        silent: false,
    })
    .await;

    let by_id = get(&server, &format!("/api/files/{}/thumb", att.id)).await;
    assert_eq!(size(by_id).await, (480, 240));
    let by_path = format!("/api/shared/attachments/{}?thumb=1", att.file_name);
    assert_eq!(size(get(&server, &by_path).await).await, (480, 240));
    assert_eq!(thumb_files(&server), 1);
}
