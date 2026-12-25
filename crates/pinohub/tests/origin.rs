//! Origin, CORS, WebSocket, and Host checks for pinohub.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pinohub_server::{Config, Identify, Pinohub, Profile, build};
use reqwest::{Method, Response};
use serde_json::json;
use server_kit::origin::OriginCheckMode;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn test_identify() -> Identify {
    Arc::new(|_, _| {
        Box::pin(async {
            Ok(Some(Profile {
                login_name: "alice@example".into(),
                display_name: "Alice".into(),
                avatar_url: None,
            }))
        })
    })
}

async fn start(dev: bool) -> (String, Pinohub, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        dev,
    };
    let (router, pinohub) = build(config, (!dev).then(test_identify)).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (format!("http://{addr}"), pinohub, dir)
}

fn assert_no_cors(res: &Response, label: &str) {
    for name in res.headers().keys() {
        assert!(
            !name.as_str().starts_with("access-control-"),
            "{label}: unexpected header {name}"
        );
    }
}

#[tokio::test]
async fn rejects_all_browser_origins_and_preflights() {
    let (base, pinohub, _dir) = start(false).await;
    let client = reqwest::Client::new();

    for origin in [
        "https://example.com",
        "null",
        "tauri://localhost",
        "http://tauri.localhost",
        "http://localhost:5193",
    ] {
        for (method, path) in [
            (Method::GET, "/api/me"),
            (Method::GET, "/api/users"),
            (Method::GET, "/api/clips"),
            (Method::POST, "/api/test"),
            (Method::OPTIONS, "/api/clips"),
            (Method::OPTIONS, "/api/test"),
        ] {
            let res = client
                .request(method.clone(), format!("{base}{path}"))
                .header("origin", origin)
                .header("access-control-request-method", "POST")
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 403, "{origin} {method} {path}");
            assert_no_cors(&res, &format!("{origin} {method} {path}"));
        }

        // Simple POSTs (form / text/plain) must not create clips
        for content_type in ["text/plain", "application/x-www-form-urlencoded"] {
            let res = client
                .post(format!("{base}/api/clips?kind=text&name=evil"))
                .header("origin", origin)
                .header("content-type", content_type)
                .body("evil")
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 403, "{origin} {content_type}");
            assert_no_cors(&res, &format!("{origin} {content_type}"));
        }
    }

    let clips: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clips")
        .fetch_one(&pinohub.state().pool)
        .await
        .unwrap();
    assert_eq!(clips, 0);
}

#[tokio::test]
async fn allows_requests_without_origin_and_without_cors_headers() {
    let (base, _pinohub, _dir) = start(false).await;
    let client = reqwest::Client::new();

    let res = client.get(format!("{base}/api/me")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_no_cors(&res, "GET /api/me");

    let res = client
        .post(format!("{base}/api/clips?kind=text&name=note"))
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_no_cors(&res, "POST /api/clips");

    let res = client
        .post(format!("{base}/api/reports"))
        .json(&json!({
            "schema": 1,
            "app": "pinohub",
            "version": "0.3.16",
            "platform": "android",
            "os": "Android 16",
            "text": "ok"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    assert_no_cors(&res, "POST /api/reports");

    let res = client
        .request(Method::OPTIONS, format!("{base}/api/clips"))
        .send()
        .await
        .unwrap();
    assert_no_cors(&res, "OPTIONS /api/clips");
}

#[tokio::test]
async fn websocket_rejects_origins_and_allows_native_clients() {
    let (base, _pinohub, _dir) = start(false).await;
    let ws_url = format!("{}/api/ws", base.replacen("http://", "ws://", 1));

    for origin in [
        "https://example.com",
        "null",
        "tauri://localhost",
        "http://tauri.localhost",
        "http://localhost:5193",
    ] {
        let mut req = ws_url.as_str().into_client_request().unwrap();
        req.headers_mut().insert("origin", origin.parse().unwrap());
        let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
        match err {
            WsError::Http(resp) => assert_eq!(resp.status(), 403, "{origin}"),
            other => panic!("{origin}: expected HTTP 403, got {other:?}"),
        }
    }

    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws.close(None).await.ok();
}

#[tokio::test]
async fn host_header_blocks_foreign_domains_and_allows_tailscale_forms() {
    let (base, _pinohub, _dir) = start(false).await;
    let client = reqwest::Client::new();

    for host in [
        "100.83.29.24:8100",
        "localhost:8100",
        "cucum-ubu24",
        "cucum-ubu24.tail695e9a.ts.net:8100",
    ] {
        let res = client
            .get(format!("{base}/api/me"))
            .header("host", host)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{host}");
    }

    for bad in ["evil.example:8100", "100.83.29.24.nip.io:8100"] {
        let res = client
            .get(format!("{base}/api/me"))
            .header("host", bad)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "{bad}");
    }
}

#[tokio::test]
async fn rejection_runs_before_auth() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_auth = calls.clone();
    let identify: Identify = Arc::new(move |_, _| {
        calls_in_auth.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(None) })
    });
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        dev: false,
    };
    let (router, _pinohub) = build(config, Some(identify)).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let res = client
        .get(format!("{base}/api/me"))
        .header("origin", "https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let res = client
        .get(format!("{base}/api/clips"))
        .header("host", "evil.example:8100")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let res = client.get(format!("{base}/api/me")).send().await.unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn log_mode_allows_foreign_origin_without_cors_headers() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        dev: false,
    };
    let (_, pinohub) = build(config, Some(test_identify())).await.unwrap();
    let router =
        pinohub_server::app_with_origin_check(pinohub.state().clone(), OriginCheckMode::Log);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let res = client
        .get(format!("{base}/api/me"))
        .header("origin", "https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_no_cors(&res, "pinohub log mode");

    let host = client
        .get(format!("{base}/api/me"))
        .header("host", "evil.example:8100")
        .send()
        .await
        .unwrap();
    assert_eq!(host.status(), 200);
    assert_no_cors(&host, "pinohub log mode host");
}
