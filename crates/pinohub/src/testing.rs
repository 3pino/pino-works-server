//! A dev-mode server for the integration tests (`test-support` only).

use std::net::SocketAddr;

use server_kit::testing::Listening;

use crate::{Config, Pinohub, build};

pub struct DevServer {
    pub addr: SocketAddr,
    pub pinohub: Pinohub,
    pub dir: tempfile::TempDir,
    _server: Listening,
}

impl DevServer {
    pub async fn start() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            dev: true,
        };
        let (router, pinohub) = build(config, None).await.expect("pinohub");
        let server = Listening::start(router).await;
        Self {
            addr: server.addr,
            pinohub,
            dir,
            _server: server,
        }
    }

    pub fn url(&self, path: &str) -> String {
        self._server.url(path)
    }

    pub fn ws_url(&self, dev_user: &str) -> String {
        self._server.ws_url("/api/ws", dev_user)
    }
}
