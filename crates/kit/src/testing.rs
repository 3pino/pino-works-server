//! For the apps' integration tests (the `testing` feature): an app's router served on a free
//! port of the loopback, with the peer address that authentication reads.

use std::net::SocketAddr;

use axum::Router;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// A router listening on `127.0.0.1:<free port>`. Stops when dropped.
pub struct Listening {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Listening {
    pub async fn start(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Self { addr, task }
    }

    /// `http://<addr><path>`.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    /// `ws://<addr><path>?dev_user=<user>` (dev mode names the user in the query).
    pub fn ws_url(&self, path: &str, dev_user: &str) -> String {
        format!("ws://{}{}?dev_user={}", self.addr, path, dev_user)
    }

    /// Stops serving and waits until the task has ended (the router and what it holds are dropped).
    pub async fn stop(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.task.abort();
    }
}
