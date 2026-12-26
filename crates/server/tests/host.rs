// The unified router mounts each app under its name; the legacy routers serve an app at the root.

use std::net::SocketAddr;

use axum::Router;
use pino_works_server::config::Config;
use pino_works_server::{Apps, build};

async fn start_apps_with(dir: &std::path::Path, origin_check: Option<&str>) -> Apps {
    let data = dir.to_string_lossy().into_owned();
    let origin_check = origin_check.map(str::to_owned);
    let config = Config::from_vars(|name| match name {
        "PINO_DATA_DIR" => Some(data.clone()),
        "PINO_DEV" => Some("1".into()),
        "PINO_TAILSCALE_SOCKET" => Some("/nonexistent".into()),
        "PINO_ORIGIN_CHECK" => origin_check.clone(),
        _ => None,
    })
    .unwrap();
    build(&config).await.unwrap()
}

async fn start_apps(dir: &std::path::Path) -> Apps {
    start_apps_with(dir, None).await
}

async fn serve(router: Router) -> String {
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
    format!("http://{addr}")
}

async fn get_json(url: &str, user: &str) -> (u16, serde_json::Value) {
    let res = reqwest::Client::new()
        .get(url)
        .header("X-Dev-User", user)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(serde_json::Value::Null))
}

#[tokio::test]
async fn apps_are_mounted_under_their_names() {
    let dir = tempfile::tempdir().unwrap();
    let apps = start_apps(dir.path()).await;
    let base = serve(apps.router()).await;

    let (status, me) = get_json(&format!("{base}/disnans/api/me"), "alice@example").await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["login_name"], "alice@example");

    let (status, me) = get_json(&format!("{base}/offsave/api/me"), "alice@example").await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["user"]["login_name"], "alice@example");

    let (status, me) = get_json(&format!("{base}/pinohub/api/me"), "alice@example").await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["login"], "alice@example");

    // Not at the root: an app is reached only through its name
    let (status, _) = get_json(&format!("{base}/api/me"), "alice@example").await;
    assert_eq!(status, 404);

    // Each app keeps its own data directory
    assert!(dir.path().join("disnans/disnans.db").exists());
    assert!(dir.path().join("offsave/offsave.db").exists());
    assert!(dir.path().join("pinohub/pinohub.db").exists());
}

#[tokio::test]
async fn sync_is_served_only_when_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let apps = start_apps(dir.path()).await;
    assert!(apps.sync.is_none());
    let base = serve(apps.router()).await;
    let (status, _) = get_json(&format!("{base}/pinohub/api/sync/folders"), "alice@example").await;
    assert_eq!(status, 404);
    assert!(!dir.path().join("pinohub/sync.db").exists());

    // without the external share it does not start
    let other = tempfile::tempdir().unwrap();
    let data = other.path().to_string_lossy().into_owned();
    let config = Config::from_vars(|name| match name {
        "PINO_DATA_DIR" => Some(data.clone()),
        "PINO_DEV" | "PINOHUB_SYNC" => Some("1".into()),
        "PINO_TAILSCALE_SOCKET" => Some("/nonexistent".into()),
        _ => None,
    })
    .unwrap();
    let failed = build(&config).await.err().expect("no share");
    assert!(
        failed.to_string().contains("DISNANS_SHARED_MODE"),
        "{failed}"
    );
}

#[tokio::test]
async fn health_reports_the_version_and_every_app() {
    let dir = tempfile::tempdir().unwrap();
    let apps = start_apps(dir.path()).await;
    let base = serve(apps.router()).await;

    let (status, body) = get_json(&format!("{base}/api/health"), "x").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["version"], pino_works_server::VERSION);
    assert_eq!(body["apps"]["disnans"], true);
    assert_eq!(body["apps"]["offsave"], true);
    assert_eq!(body["apps"]["pinohub"], true);
    assert_eq!(body["storage"]["disnans_shared"], "not_configured");

    // The apps' own health stays under their names
    let (status, _) = get_json(&format!("{base}/disnans/api/health"), "x").await;
    assert_eq!(status, 200);

    // Root health rejects foreign Origin and Host headers
    let client = reqwest::Client::new();
    let res = client
        .get(format!("{base}/api/health"))
        .header("origin", "https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let res = client
        .get(format!("{base}/api/health"))
        .header("host", "evil.example:8100")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
}

#[tokio::test]
async fn legacy_routers_serve_an_app_at_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let apps = start_apps(dir.path()).await;
    let disnans = serve(apps.disnans_router.clone()).await;
    let offsave = serve(apps.offsave_router.clone()).await;

    let (status, me) = get_json(&format!("{disnans}/api/me"), "bob@example").await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["login_name"], "bob@example");
    let (status, me) = get_json(&format!("{offsave}/api/me"), "bob@example").await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["user"]["login_name"], "bob@example");

    // Both routes reach the same data as the unified router
    let unified = serve(apps.router()).await;
    let (_, users) = get_json(&format!("{unified}/disnans/api/users"), "carol@example").await;
    let names: Vec<_> = users
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["login_name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"bob@example".to_owned()), "{names:?}");
}

fn assert_no_cors(res: &reqwest::Response, label: &str) {
    for name in res.headers().keys() {
        assert!(
            !name.as_str().starts_with("access-control-"),
            "{label}: unexpected header {name}"
        );
    }
}

#[tokio::test]
async fn unified_router_rejects_foreign_origin_and_host() {
    let dir = tempfile::tempdir().unwrap();
    let apps = start_apps(dir.path()).await;
    let base = serve(apps.router()).await;
    let client = reqwest::Client::new();

    for path in [
        "/disnans/api/me",
        "/disnans/dav/",
        "/offsave/api/me",
        "/pinohub/api/me",
        "/api/health",
    ] {
        for bad_origin in ["https://example.com", "null"] {
            let res = client
                .get(format!("{base}{path}"))
                .header("X-Dev-User", "alice@example")
                .header("origin", bad_origin)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 403, "{path} {bad_origin}");
            assert_no_cors(&res, &format!("{path} {bad_origin}"));
        }

        let res = client
            .get(format!("{base}{path}"))
            .header("X-Dev-User", "alice@example")
            .header("host", "evil.example:8100")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "{path} bad host");
    }

    // Disnans and Offsave allow Tauri's packaged origin; Pinohub and root health reject it
    for path in ["/disnans/api/me", "/offsave/api/me"] {
        let res = client
            .get(format!("{base}{path}"))
            .header("X-Dev-User", "alice@example")
            .header("origin", "tauri://localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(
            res.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("tauri://localhost")
        );
    }
    for path in ["/pinohub/api/me", "/api/health"] {
        let res = client
            .get(format!("{base}{path}"))
            .header("X-Dev-User", "alice@example")
            .header("origin", "tauri://localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "{path}");
        assert_no_cors(&res, path);
    }
}

#[tokio::test]
async fn origin_check_log_mode_allows_and_mirrors_cors() {
    let dir = tempfile::tempdir().unwrap();
    let apps = start_apps_with(dir.path(), Some("log")).await;
    let base = serve(apps.router()).await;
    let client = reqwest::Client::new();
    let foreign = "https://example.com";

    // Disnans and Offsave allow foreign origins and mirror CORS on both GET and preflight
    for (path, preflight_path, method) in [
        ("/disnans/api/me", "/disnans/api/me", "PATCH"),
        ("/offsave/api/me", "/offsave/api/me/settings", "PUT"),
    ] {
        let res = client
            .get(format!("{base}{path}"))
            .header("X-Dev-User", "alice@example")
            .header("origin", foreign)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(
            res.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(foreign)
        );

        let preflight = client
            .request(reqwest::Method::OPTIONS, format!("{base}{preflight_path}"))
            .header("origin", foreign)
            .header("access-control-request-method", method)
            .header("access-control-request-headers", "content-type,x-dev-user")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), 200, "preflight {preflight_path}");
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(foreign)
        );
    }

    // Pinohub and root health allow requests through in log mode, still without CORS headers
    for path in ["/pinohub/api/me", "/api/health"] {
        let res = client
            .get(format!("{base}{path}"))
            .header("X-Dev-User", "alice@example")
            .header("origin", foreign)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_no_cors(&res, path);
    }

    // Foreign Host also passes in log mode
    for path in [
        "/disnans/api/me",
        "/offsave/api/me",
        "/pinohub/api/me",
        "/api/health",
    ] {
        let res = client
            .get(format!("{base}{path}"))
            .header("X-Dev-User", "alice@example")
            .header("host", "evil.example:8100")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path} host");
    }
}
