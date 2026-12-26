//! A dev-mode server with a share in a temporary directory, for the integration tests
//! (`test-support` only). It has a runtime of its own, so that blocking clients can use it: call
//! it from ordinary threads.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use server_kit::testing::Listening;
use tokio::runtime::Runtime;

use crate::{CHANGES_PAGE, Config, PUBLIC, Share, SyncServer, build, db, lock};

const SHARE_ID: &str = "test-share";
const MARKER: &str = ".pino-shared-id";
const TABLES: [&str; 8] = [
    "folders",
    "positions",
    "entries",
    "versions",
    "conflicts",
    "kept",
    "watchers",
    "asides",
];

pub struct Options {
    /// How long a file of the share has to be still before it is read.
    pub settle: Duration,
    /// Watch the share, as the real server does.
    pub watch: bool,
    pub changes_page: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            settle: Duration::ZERO,
            watch: false,
            changes_page: CHANGES_PAGE,
        }
    }
}

pub struct DevSync {
    // dropped in this order: the listener before its runtime, and that before the directory
    _listening: Listening,
    pub server: SyncServer,
    pub pinohub: pinohub_server::Pinohub,
    runtime: Runtime,
    url: String,
    dir: tempfile::TempDir,
}

impl DevSync {
    pub fn start(options: Options) -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path().join("share");
        fs::create_dir_all(root.join(PUBLIC)).expect("share");
        fs::write(root.join(MARKER), SHARE_ID).expect("marker");
        let data_dir = dir.path().join("data");
        let runtime = Runtime::new().expect("runtime");
        let (pinohub_router, pinohub) = runtime
            .block_on(pinohub_server::build(
                pinohub_server::Config {
                    data_dir: data_dir.clone(),
                    dev: true,
                },
                None,
            ))
            .expect("pinohub");
        let share = Share {
            root,
            check: Arc::new(|root: &Path| {
                fs::read_to_string(root.join(MARKER)).is_ok_and(|id| id == SHARE_ID)
            }),
            lock: Arc::default(),
            reserved: vec!["attachments".into(), ".trash".into()],
        };
        let mut config = Config::new(data_dir, share);
        config.min_free_bytes = 0;
        config.settle = options.settle;
        config.watch = options.watch;
        config.changes_page = options.changes_page;
        let (router, server) = runtime
            .block_on(build(config, pinohub.clone()))
            .expect("sync");
        let app = Router::new()
            .nest("/pinohub", pinohub_router)
            .nest("/pinohub/api/sync", router);
        let listening = runtime.block_on(Listening::start(app));
        let url = listening.url("");
        Self {
            _listening: listening,
            server,
            pinohub,
            runtime,
            url,
            dir,
        }
    }

    /// The server's address.
    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn block_on<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime.block_on(work)
    }

    /// The share's directory.
    pub fn share(&self) -> PathBuf {
        self.dir.path().join("share")
    }

    /// A sync folder's directory on the share.
    pub fn folder(&self, id: &str) -> PathBuf {
        let path: String = self.block_on(async {
            sqlx::query_scalar("SELECT path FROM folders WHERE id = ?")
                .bind(id)
                .fetch_one(&self.server.0.pool)
                .await
                .expect("the folder")
        });
        self.share().join(PUBLIC).join(path)
    }

    pub fn reconcile(&self, folder: &str) {
        self.block_on(self.server.reconcile(folder))
            .expect("read the share");
    }

    /// Looks at every file which changes took off the share.
    pub fn check_asides(&self) {
        self.block_on(self.server.check_asides(Duration::ZERO))
            .expect("asides");
    }

    pub fn set_storage(&self, available: bool) {
        let marker = self.share().join(MARKER);
        let away = self.share().join("marker-away");
        let (from, to) = if available {
            (away, marker)
        } else {
            (marker, away)
        };
        fs::rename(from, to).expect("move the marker");
    }

    /// A copy of the database.
    pub fn snapshot(&self) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.path().join(format!("snapshot-{number}.db"));
        self.block_on(async {
            sqlx::query("VACUUM INTO ?")
                .bind(path.to_string_lossy().into_owned())
                .execute(&self.server.0.pool)
                .await
                .expect("copy the DB");
        });
        path
    }

    /// Puts a copy of the database back. The share stays as it is.
    pub fn restore(&self, snapshot: &Path) {
        self.block_on(async {
            let mut conn = self.server.0.pool.acquire().await.expect("connection");
            sqlx::query("ATTACH DATABASE ? AS old")
                .bind(snapshot.to_string_lossy().into_owned())
                .execute(&mut *conn)
                .await
                .expect("attach");
            {
                let mut tx = db::write(&mut conn).await.expect("transaction");
                for table in TABLES {
                    for statement in [
                        format!("DELETE FROM main.{table}"),
                        format!("INSERT INTO main.{table} SELECT * FROM old.{table}"),
                    ] {
                        sqlx::query(&statement)
                            .execute(&mut *tx)
                            .await
                            .expect("copy back");
                    }
                }
                tx.commit().await.expect("commit");
            }
            sqlx::query("DETACH DATABASE old")
                .execute(&mut *conn)
                .await
                .expect("detach");
        });
        lock(&self.server.0.waiting).clear();
    }
}
