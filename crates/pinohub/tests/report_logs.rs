//! A report's text never reaches the log. Alone in its file: the subscriber is for the whole
//! process.

use std::io::Write;
use std::sync::{Arc, Mutex};

use pinohub_server::db::now_ms;
use pinohub_server::testing::DevServer;
use serde_json::json;

const MARKER: &str = "marker-of-the-report-text";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_text_is_not_logged() {
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let s = DevServer::start().await;
    let client = reqwest::Client::new();
    let send = |body: String| {
        client
            .post(s.url("/api/reports"))
            .header("content-type", "application/json")
            .body(body)
            .send()
    };
    let report = json!({
        "schema": 1, "app": "disnans", "version": "1", "platform": "linux", "os": "Linux",
        "text": MARKER,
    })
    .to_string();

    let res = send(report.clone()).await.unwrap();
    assert_eq!(res.status(), 201);
    let id = res.json::<serde_json::Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for path in [
        "/api/reports".to_owned(),
        format!("/api/reports/{id}"),
        format!("/api/reports/{id}/raw"),
    ] {
        client.get(s.url(&path)).send().await.unwrap();
    }
    // Refused and failed requests
    let res = send(format!("{{\"text\":\"{MARKER}\"")).await.unwrap();
    assert_eq!(res.status(), 400);
    let res = send(format!("{{\"schema\":\"{MARKER}\"}}")).await.unwrap();
    assert_eq!(res.status(), 400);
    sqlx::query(
        "CREATE TRIGGER fail BEFORE INSERT ON reports BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .execute(&s.pinohub.state().pool)
    .await
    .unwrap();
    assert_eq!(send(report).await.unwrap().status(), 500);
    client
        .delete(s.url(&format!("/api/reports/{id}")))
        .send()
        .await
        .unwrap();
    pinohub_server::push::cleanup(s.pinohub.state(), now_ms())
        .await
        .unwrap();

    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    // The capture works
    assert!(log.contains("内部エラー"), "{log}");
    assert!(!log.contains(MARKER));
}
