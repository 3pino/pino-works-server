//! A dev-mode server for the integration tests (`test-support` only).

use std::net::SocketAddr;

use crate::{Config, Pinohub, build};

pub struct DevServer {
    pub addr: SocketAddr,
    pub pinohub: Pinohub,
    pub dir: tempfile::TempDir,
}

impl DevServer {
    pub async fn start() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            dev: true,
        };
        let (router, pinohub) = build(config, None).await.expect("pinohub");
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
        Self { addr, pinohub, dir }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    pub fn ws_url(&self, dev_user: &str) -> String {
        format!("ws://{}/api/ws?dev_user={}", self.addr, dev_user)
    }
}
