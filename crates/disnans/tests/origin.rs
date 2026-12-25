//! Origin, CORS, WebSocket, and Host checks for disnans.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use disnans_server::config::{Config, SharedMode};
use disnans_server::state::SharedState;
use reqwest::{Method, Response};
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
        image_max_edge: disnans_server::image_proc::DEFAULT_MAX_EDGE,
        shared_storage: None,
        shared_mode: SharedMode::Legacy,
        smb_group: None,
    };
    let (router, state) = disnans_server::build(config, (!dev).then(test_identify))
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
            .get(format!("{base}/api/me"))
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
            .request(Method::OPTIONS, format!("{base}/api/shared"))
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

        for (path, method, req_headers) in [
            ("/api/me", "PATCH", "content-type"),
            ("/api/shared/file.txt", "PUT", "content-type,range"),
        ] {
            let preflight = client
                .request(Method::OPTIONS, format!("{base}{path}"))
                .header("origin", origin)
                .header("access-control-request-method", method)
                .header("access-control-request-headers", req_headers)
                .send()
                .await
                .unwrap();
            assert_eq!(preflight.status(), 200, "preflight {method} {origin}");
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
                    .get("access-control-allow-methods")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|m| m.contains(method)),
                "preflight {method} {origin}: missing {method} in allow-methods"
            );
            assert!(
                preflight
                    .headers()
                    .get("access-control-allow-credentials")
                    .is_none()
            );
        }
    }

    for bad in [
        "https://example.com",
        "null",
        "https://tauri.localhost",
        "http://localhost:5173",
        "http://localhost:5183",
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
            .post(format!("{base}/api/notify/sample"))
            .header("origin", bad)
            .header("content-type", "text/plain")
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "simple POST {bad}");
        assert_no_cors(&res, &format!("simple POST {bad}"));

        let preflight = client
            .request(Method::OPTIONS, format!("{base}/api/shared"))
            .header("origin", bad)
            .header("access-control-request-method", "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), 403, "preflight {bad}");
        assert_no_cors(&preflight, &format!("preflight {bad}"));

        let dav = client
            .request(Method::OPTIONS, format!("{base}/dav/"))
            .header("origin", bad)
            .send()
            .await
            .unwrap();
        assert_eq!(dav.status(), 403, "DAV {bad}");
        assert_no_cors(&dav, &format!("DAV {bad}"));
    }
}

#[tokio::test]
async fn dev_mode_adds_only_disnans_vite_origin() {
    let (base, _state, _dir) = start(true).await;
    let client = reqwest::Client::new();

    let ok = client
        .get(format!("{base}/api/me"))
        .header("origin", "http://localhost:5173")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(
        ok.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:5173")
    );

    let preflight = client
        .request(Method::OPTIONS, format!("{base}/api/shared"))
        .header("origin", "http://localhost:5173")
        .header("access-control-request-method", "PUT")
        .header("access-control-request-headers", "x-dev-user")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 200);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:5173")
    );

    let bad = client
        .get(format!("{base}/api/me"))
        .header("origin", "http://localhost:5183")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 403);
    assert_no_cors(&bad, "offsave dev origin");
}

#[tokio::test]
async fn websocket_and_requests_without_origin() {
    let (base, _state, _dir) = start(false).await;
    let client = reqwest::Client::new();
    let ws_url = format!("{}/api/ws", base.replacen("http://", "ws://", 1));

    // Native clients without Origin still work, including WebDAV OPTIONS
    let res = client.get(format!("{base}/api/me")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers().get("access-control-allow-origin").is_none());
    assert!(
        res.headers()
            .get("access-control-allow-credentials")
            .is_none()
    );

    let dav = client
        .request(Method::OPTIONS, format!("{base}/dav/"))
        .send()
        .await
        .unwrap();
    assert!(dav.headers().contains_key("dav"), "DAV header missing");
    assert_no_cors(&dav, "DAV OPTIONS");

    for bad in [
        "https://example.com",
        "null",
        "https://tauri.localhost",
        "http://localhost:5173",
    ] {
        let mut req = ws_url.as_str().into_client_request().unwrap();
        req.headers_mut().insert("origin", bad.parse().unwrap());
        let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
        match err {
            WsError::Http(resp) => assert_eq!(resp.status(), 403, "{bad}"),
            other => panic!("{bad}: expected HTTP 403, got {other:?}"),
        }
    }

    // No Origin and allowed Tauri Origin can upgrade
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws.close(None).await.ok();

    for ok in ["tauri://localhost", "http://tauri.localhost"] {
        let mut req = ws_url.as_str().into_client_request().unwrap();
        req.headers_mut().insert("origin", ok.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.close(None).await.ok();
    }
}

#[tokio::test]
async fn host_header_blocks_foreign_domains_and_allows_tailscale_forms() {
    let (base, _state, _dir) = start(false).await;
    let client = reqwest::Client::new();

    for host in [
        "100.83.29.24:8100",
        "localhost:8100",
        "cucum-ubu24",
        "cucum-ubu24.tail695e9a.ts.net:8445",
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
        image_max_edge: disnans_server::image_proc::DEFAULT_MAX_EDGE,
        shared_storage: None,
        shared_mode: SharedMode::Legacy,
        smb_group: None,
    };
    let (router, _state) = disnans_server::build(config, Some(identify)).await.unwrap();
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
    let res = client
        .request(Method::OPTIONS, format!("{base}/dav/"))
        .header("origin", "https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // A request passing origin/host checks reaches auth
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
        image_max_edge: disnans_server::image_proc::DEFAULT_MAX_EDGE,
        shared_storage: None,
        shared_mode: SharedMode::Legacy,
        smb_group: None,
    };
    let (_, state) = disnans_server::build(config, Some(test_identify()))
        .await
        .unwrap();
    let router = disnans_server::routes::router_with_origin_check(state, OriginCheckMode::Log);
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
        .request(Method::OPTIONS, format!("{base}/api/me"))
        .header("origin", "https://example.com")
        .header("access-control-request-method", "PATCH")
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
