//! 「アプリの設定」 (`/api/sync/private`): the same API as the share's sync folders, served for each user
//! from a place of their own in the data directory. It is not on the share, so SMB and the other apps
//! do not see it; a request reaches only what is its sender's, so nobody reads or writes another's,
//! and a content's hash does not fetch what another user stored. Its one folder synchronises a fixed
//! list of files (`pinohub_sync_protocol::app_settings`).
//!
//! `<data>/private/<hash of the login name>/`: the DB and `backup/`, and `storage/` as a share is.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State as AxumState};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use pinohub_server::{Pinohub, Profile};
use pinohub_sync_protocol::api::code;
use pinohub_sync_protocol::hash;
use server_kit::auth::CurrentUser;
use server_kit::error::AppError;
use server_kit::origin::{self, AllowedOrigins};
use tower::ServiceExt;

use crate::{BoxError, Config, PUBLIC, Share, State, routes};

/// What is kept free on the disk of the data directory, which the apps' DBs are on: Kakiume's dictionaries are
/// hundreds of MB.
const MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// One user's server.
#[derive(Clone)]
struct Instance {
    router: Router,
    state: Arc<State>,
}

/// The servers of the users.
pub(crate) struct Users {
    dir: PathBuf,
    /// The settings of the share's server, which each user's takes.
    config: Config,
    pinohub: Pinohub,
    /// By the name of the user's directory.
    open: tokio::sync::Mutex<HashMap<String, Instance>>,
}

impl Users {
    /// Opens the servers of those who have one: what a stop left is finished and their storage is
    /// watched without waiting for a request.
    pub(crate) async fn new(config: &Config, pinohub: Pinohub) -> Arc<Self> {
        let users = Arc::new(Self {
            dir: config.data_dir.join("private"),
            config: config.clone(),
            pinohub,
            open: Default::default(),
        });
        for name in users.existing() {
            if let Err(e) = users.instance(&name).await {
                tracing::error!("sync: cannot open the app settings of a user: {e}");
            }
        }
        users
    }

    fn existing(&self) -> Vec<String> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(e) => {
                tracing::error!("sync: cannot list the app settings: {e}");
                return Vec::new();
            }
        };
        entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| hash::is_hash(name))
            .collect()
    }

    /// The server of the directory `name`, opened when it is not yet.
    async fn instance(&self, name: &str) -> Result<Instance, BoxError> {
        let mut open = self.open.lock().await;
        let vacant = match open.entry(name.to_owned()) {
            Entry::Occupied(found) => return Ok(found.get().clone()),
            Entry::Vacant(vacant) => vacant,
        };
        let dir = self.dir.join(name);
        let root = dir.join("storage");
        create_private(&self.dir)?;
        create_private(&root.join(PUBLIC))?;
        let mut config = self.config.clone();
        config.data_dir = dir;
        config.share = Share {
            root,
            // it is part of the data directory: there when its directories are
            check: Arc::new(|_: &Path| true),
            lock: Arc::default(),
            reserved: Vec::new(),
        };
        config.app_settings = true;
        // the share's own limit is of the share: this one is beside the DBs of the apps
        config.min_free_bytes = config.min_free_bytes.min(MIN_FREE_BYTES);
        let state = crate::open(config, self.pinohub.clone()).await?;
        let instance = Instance {
            router: routes::router(state.clone()),
            state,
        };
        Ok(vacant.insert(instance).clone())
    }

    /// The states of the servers which are open.
    pub(crate) async fn states(&self) -> Vec<Arc<State>> {
        self.open
            .lock()
            .await
            .values()
            .map(|i| i.state.clone())
            .collect()
    }
}

/// Makes a directory which only the server reads.
fn create_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Sends a request on to the server of who sends it.
async fn dispatch(
    AxumState(users): AxumState<Arc<Users>>,
    CurrentUser(user): CurrentUser<Profile>,
    request: Request,
) -> Response {
    let name = hash::hash_bytes(user.login_name.as_bytes());
    match users.instance(&name).await {
        Ok(instance) => instance.router.oneshot(request).await.into_response(),
        Err(e) => {
            tracing::error!("sync: cannot open the app settings of a user: {e}");
            AppError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                code::STORAGE_UNAVAILABLE,
                "アプリの設定を開けません",
            )
            .into_response()
        }
    }
}

/// The router of `/api/sync/private`.
pub(crate) fn router(users: Arc<Users>) -> Router {
    let pinohub = users.pinohub.state().clone();
    let origins = AllowedOrigins::none().with_mode(users.config.origin_check);
    Router::new()
        .fallback(dispatch)
        .layer(middleware::from_fn_with_state(
            pinohub,
            pinohub_server::auth::middleware,
        ))
        .layer(middleware::from_fn_with_state(origins, origin::check))
        .with_state(users)
}
