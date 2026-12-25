//! Origin, CORS, WebSocket, and Host checks for offsave.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use offsave_server::config::Config;
use offsave_server::state::SharedState;
use reqwest::{Method, Response};
use serde_json::json;
use server_kit::Profile;
use server_kit::auth::Identify;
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

async fn start(dev: bool) -> (String, SharedState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        dev,
        default_timezone: "Asia/Tokyo".into(),
        suspect_after_ms: 180_000,
        protection_grace_ms: 100,
        unlock_minutes: offsave_core::protocol::UNLOCK_MINUTES,
    };
    let (router, state) = offsave_server::build(config, (!dev).then(test_identify))
        .await
        .unwrap();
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
    (format!("http://{addr}"), state, dir)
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
async fn prod_allows_only_tauri_origins_and_rejects_others() {
    let (base, _state, _dir) = start(false).await;
    let client = reqwest::Client::new();

    for origin in ["tauri://localhost", "http://tauri.localhost"] {
        let res = client
            .get(format!("{base}/api/shared-settings"))
            .header("origin", origin)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{origin}");
        assert_eq!(
            res.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
        assert!(
            res.headers()
                .get("access-control-allow-credentials")
                .is_none(),
            "{origin}: must not allow credentials"
        );

        let preflight = client
            .request(Method::OPTIONS, format!("{base}/api/friends"))
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "content-type")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), 200, "preflight {origin}");
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
        assert!(
            preflight
                .headers()
                .get("access-control-allow-credentials")
                .is_none()
        );

        let put_preflight = client
            .request(Method::OPTIONS, format!("{base}/api/me/settings"))
            .header("origin", origin)
            .header("access-control-request-method", "PUT")
            .header("access-control-request-headers", "content-type")
            .send()
            .await
            .unwrap();
        assert_eq!(put_preflight.status(), 200, "preflight PUT {origin}");
        assert_eq!(
            put_preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
        assert!(
            put_preflight
                .headers()
                .get("access-control-allow-methods")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|m| m.contains("PUT")),
            "preflight PUT {origin}: missing PUT in allow-methods"
        );
        assert!(
            put_preflight
                .headers()
                .get("access-control-allow-credentials")
                .is_none()
        );
    }

    for bad in [
        "https://example.com",
        "null",
        "https://tauri.localhost",
        "http://localhost:5183",
        "http://localhost:5173",
    ] {
        let res = client
            .get(format!("{base}/api/me"))
            .header("origin", bad)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "GET {bad}");
        assert_no_cors(&res, &format!("GET {bad}"));

        let res = client
            .post(format!("{base}/api/devices"))
            .header("origin", bad)
            .header("content-type", "text/plain")
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "simple POST {bad}");
        assert_no_cors(&res, &format!("simple POST {bad}"));

        let preflight = client
            .request(Method::OPTIONS, format!("{base}/api/friends"))
            .header("origin", bad)
            .header("access-control-request-method", "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), 403, "preflight {bad}");
        assert_no_cors(&preflight, &format!("preflight {bad}"));
    }
}

#[tokio::test]
async fn dev_mode_adds_only_offsave_vite_origin() {
    let (base, _state, _dir) = start(true).await;
    let client = reqwest::Client::new();

    let ok = client
        .get(format!("{base}/api/me"))
        .header("origin", "http://localhost:5183")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(
        ok.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:5183")
    );

    let preflight = client
        .request(Method::OPTIONS, format!("{base}/api/me/settings"))
        .header("origin", "http://localhost:5183")
        .header("access-control-request-method", "PUT")
        .header("access-control-request-headers", "content-type,x-dev-user")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 200);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:5183")
    );

    let bad = client
        .get(format!("{base}/api/me"))
        .header("origin", "http://localhost:5173")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 403);
    assert_no_cors(&bad, "disnans dev origin");
}

#[tokio::test]
async fn websocket_and_requests_without_origin() {
    let (base, _state, _dir) = start(false).await;
    let client = reqwest::Client::new();

    let res = client
        .post(format!("{base}/api/devices"))
        .json(&json!({ "name": "phone", "platform": "android" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_no_cors(&res, "no origin POST");
    let token = res.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();

    let ws_url = format!("{}/api/ws/device", base.replacen("http://", "ws://", 1));

    for bad in [
        "https://example.com",
        "null",
        "https://tauri.localhost",
        "http://localhost:5183",
    ] {
        let mut req = ws_url.as_str().into_client_request().unwrap();
        req.headers_mut().insert("origin", bad.parse().unwrap());
        req.headers_mut()
            .insert("x-device-token", token.parse().unwrap());
        let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
        match err {
            WsError::Http(resp) => assert_eq!(resp.status(), 403, "{bad}"),
            other => panic!("{bad}: expected HTTP 403, got {other:?}"),
        }
    }

    let mut req = ws_url.as_str().into_client_request().unwrap();
    req.headers_mut()
        .insert("x-device-token", token.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.close(None).await.ok();
}

#[tokio::test]
async fn host_header_blocks_foreign_domains_and_allows_tailscale_forms() {
    let (base, _state, _dir) = start(false).await;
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
        default_timezone: "Asia/Tokyo".into(),
        suspect_after_ms: 180_000,
        protection_grace_ms: 100,
        unlock_minutes: offsave_core::protocol::UNLOCK_MINUTES,
    };
    let (router, _state) = offsave_server::build(config, Some(identify)).await.unwrap();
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
        .get(format!("{base}/api/me"))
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
async fn log_mode_allows_foreign_origin_and_mirrors_cors() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        dev: false,
        default_timezone: "Asia/Tokyo".into(),
        suspect_after_ms: 180_000,
        protection_grace_ms: 100,
        unlock_minutes: offsave_core::protocol::UNLOCK_MINUTES,
    };
    let (_, state) = offsave_server::build(config, Some(test_identify()))
        .await
        .unwrap();
    let router = offsave_server::app_with_origin_check(state, OriginCheckMode::Log);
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
    assert_eq!(
        res.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://example.com")
    );

    let preflight = client
        .request(Method::OPTIONS, format!("{base}/api/me/settings"))
        .header("origin", "https://example.com")
        .header("access-control-request-method", "PUT")
        .header("access-control-request-headers", "content-type")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 200);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://example.com")
    );

    let host = client
        .get(format!("{base}/api/me"))
        .header("host", "evil.example:8100")
        .send()
        .await
        .unwrap();
    assert_eq!(host.status(), 200);
}
