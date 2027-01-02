//! A dev-mode server with a share in a temporary directory, for the integration tests
//! (`test-support` only). It has a runtime of its own, so that blocking clients can use it: call
//! it from ordinary threads.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use pinohub_sync_protocol::hash::hash_bytes;
use server_kit::testing::Listening;
use tokio::runtime::Runtime;

use crate::{
    CHANGES_PAGE, Config, FILES_PAGE, HISTORY_PAGE, PUBLIC, Share, SyncServer, VERSIONS_PAGE,
    build, db, lock,
};

const SHARE_ID: &str = "test-share";
const MARKER: &str = ".pino-shared-id";
const TABLES: [&str; 12] = [
    "folders",
    "positions",
    "entries",
    "versions",
    "conflicts",
    "kept",
    "watchers",
    "asides",
    "undos",
    "changes",
    "change_items",
    "reports",
];

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// How long a file of the share has to be still before it is read.
    pub settle: Duration,
    /// Watch the share, as the real server does.
    pub watch: bool,
    pub changes_page: usize,
    pub versions_page: usize,
    pub history_page: usize,
    pub files_page: usize,
    pub min_free_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            settle: Duration::ZERO,
            watch: false,
            changes_page: CHANGES_PAGE,
            versions_page: VERSIONS_PAGE,
            history_page: HISTORY_PAGE,
            files_page: FILES_PAGE,
            min_free_bytes: 0,
        }
    }
}

struct Running {
    // dropped in this order: the listener before its runtime
    listening: Listening,
    server: SyncServer,
    pinohub: pinohub_server::Pinohub,
    runtime: Runtime,
}

fn run(dir: &Path, options: Options) -> Running {
    let root = dir.join("share");
    let data_dir = dir.join("data");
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
    config.min_free_bytes = options.min_free_bytes;
    config.settle = options.settle;
    config.watch = options.watch;
    config.changes_page = options.changes_page;
    config.versions_page = options.versions_page;
    config.history_page = options.history_page;
    config.files_page = options.files_page;
    let (router, server) = runtime
        .block_on(build(config, pinohub.clone()))
        .expect("sync");
    let app = Router::new()
        .nest("/pinohub", pinohub_router)
        .nest("/pinohub/api/sync", router);
    let listening = runtime.block_on(Listening::start(app));
    Running {
        listening,
        server,
        pinohub,
        runtime,
    }
}

pub struct DevSync {
    // dropped in this order: the server before its directory
    running: Running,
    options: Options,
    dir: PathBuf,
    /// The directory, when this server made it and removes it.
    owned: Option<tempfile::TempDir>,
}

impl DevSync {
    pub fn start(options: Options) -> Self {
        let owned = tempfile::tempdir().expect("temporary directory");
        let mut server = Self::start_in(owned.path(), options);
        server.owned = Some(owned);
        server
    }

    /// A server on a directory of the caller, which may hold what an earlier server left (one
    /// which was killed, say).
    pub fn start_in(dir: &Path, options: Options) -> Self {
        let root = dir.join("share");
        fs::create_dir_all(root.join(PUBLIC)).expect("share");
        fs::write(root.join(MARKER), SHARE_ID).expect("marker");
        Self {
            running: run(dir, options),
            options,
            dir: dir.to_owned(),
            owned: None,
        }
    }

    /// Stops the server and starts it again on the same data. It gets another address.
    pub fn restart(self) -> Self {
        let options = self.options;
        self.restart_with(options)
    }

    /// [`DevSync::restart`] with other options.
    pub fn restart_with(self, options: Options) -> Self {
        let Self {
            running,
            options: _,
            dir,
            owned,
        } = self;
        drop(running);
        Self {
            running: run(&dir, options),
            options,
            dir,
            owned,
        }
    }

    /// Holds the lock of the share's writers: a change of the share waits until it is dropped.
    pub fn hold_share(&self) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self.running.server.0.config.share.lock.clone();
        self.block_on(lock.lock_owned())
    }

    /// The server's address.
    pub fn url(&self) -> String {
        self.running.listening.url("")
    }

    pub fn pinohub(&self) -> &pinohub_server::Pinohub {
        &self.running.pinohub
    }

    pub fn block_on<T>(&self, work: impl Future<Output = T>) -> T {
        self.running.runtime.block_on(work)
    }

    /// The share's directory.
    pub fn share(&self) -> PathBuf {
        self.dir.join("share")
    }

    /// pinohub's data directory.
    pub fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    /// Reads what is in a user's 「アプリの設定」 into its index.
    pub fn reconcile_app_settings(&self, login: &str, folder: &str) {
        let users = &self.running.server.1;
        let user = hash_bytes(login.as_bytes());
        self.block_on(async {
            for state in users.states().await {
                if state.config.data_dir.ends_with(&user) {
                    crate::scan::reconcile(&state, folder)
                        .await
                        .map_err(|e| e.message)
                        .expect("read the app settings");
                }
            }
        });
    }

    pub fn backup(&self) {
        self.block_on(self.running.server.backup())
            .expect("back up");
    }

    /// A sync folder's directory on the share.
    pub fn folder(&self, id: &str) -> PathBuf {
        let path: String = self.block_on(async {
            sqlx::query_scalar("SELECT path FROM folders WHERE id = ?")
                .bind(id)
                .fetch_one(&self.running.server.0.pool)
                .await
                .expect("the folder")
        });
        self.share().join(PUBLIC).join(path)
    }

    pub fn reconcile(&self, folder: &str) {
        self.block_on(self.running.server.reconcile(folder))
            .expect("read the share");
    }

    /// Looks at every file which changes took off the share.
    pub fn check_asides(&self) {
        self.block_on(self.running.server.check_asides(Duration::ZERO))
            .expect("asides");
    }

    /// Makes the DB as a server which recorded no history left it. [`DevSync::restart`] it after.
    pub fn forget_history(&self) {
        self.block_on(async {
            for statement in [
                "DROP TABLE changes",
                "DROP TABLE change_items",
                "DROP TABLE reports",
                "ALTER TABLE entries DROP COLUMN maker",
                "ALTER TABLE folders DROP COLUMN history_seq",
                "ALTER TABLE folders DROP COLUMN history_gap",
                // 4 adds a column to `reports`, which 2 makes again
                "DELETE FROM _sqlx_migrations WHERE version IN (2, 4)",
            ] {
                sqlx::query(statement)
                    .execute(&self.running.server.0.pool)
                    .await
                    .expect("forget the history");
            }
        });
    }

    /// Moves a folder's position without a history, as a change made while an older server ran
    /// does.
    pub fn change_without_history(&self, folder: &str) {
        self.block_on(async {
            let pool = &self.running.server.0.pool;
            let seq: i64 =
                sqlx::query_scalar("UPDATE folders SET seq = seq + 1 WHERE id = ? RETURNING seq")
                    .bind(folder)
                    .fetch_one(pool)
                    .await
                    .expect("the position");
            sqlx::query("INSERT INTO positions (folder, seq, nonce) VALUES (?, ?, ?)")
                .bind(folder)
                .bind(seq)
                .bind(db::new_id())
                .execute(pool)
                .await
                .expect("the position");
        });
    }

    /// Makes a folder's history older, as if so long had passed.
    pub fn age_history(&self, folder: &str, by_ms: i64) {
        self.block_on(async {
            sqlx::query("UPDATE changes SET at_ms = at_ms - ? WHERE folder = ?")
                .bind(by_ms)
                .bind(folder)
                .execute(&self.running.server.0.pool)
                .await
                .expect("age the history");
        });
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
        let path = self.dir.join(format!("snapshot-{number}.db"));
        self.block_on(async {
            sqlx::query("VACUUM INTO ?")
                .bind(path.to_string_lossy().into_owned())
                .execute(&self.running.server.0.pool)
                .await
                .expect("copy the DB");
        });
        path
    }

    /// Puts a copy of the database back. The share stays as it is.
    pub fn restore(&self, snapshot: &Path) {
        let state = &self.running.server.0;
        self.block_on(async {
            let mut conn = state.pool.acquire().await.expect("connection");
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
        lock(&state.waiting).clear();
    }
}
