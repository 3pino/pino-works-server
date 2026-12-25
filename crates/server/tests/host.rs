// The unified router mounts each app under its name; the legacy routers serve an app at the root.

use std::net::SocketAddr;

use axum::Router;
use pino_works_server::config::Config;
use pino_works_server::{Apps, build};

async fn start_apps(dir: &std::path::Path) -> Apps {
    let data = dir.to_string_lossy().into_owned();
    let config = Config::from_vars(|name| match name {
        "PINO_DATA_DIR" => Some(data.clone()),
        "PINO_DEV" => Some("1".into()),
        "PINO_TAILSCALE_SOCKET" => Some("/nonexistent".into()),
        _ => None,
    })
    .unwrap();
    build(&config).await.unwrap()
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
