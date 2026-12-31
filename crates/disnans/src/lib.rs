//! disnans のサーバー。API は disnans の `docs/api/rest.md` を参照。
//!
//! pino-works-server が `/disnans` の下に載せる（ライブラリだけ。起動・自動更新はホストが持つ）。

pub mod attachment_change;
pub mod attachment_names;
pub mod attachment_publication;
mod attachment_removal;
pub mod attachments;
pub mod auth;
pub mod avatars;
pub mod backup;
pub mod calls;
pub mod chat;
pub mod config;
pub mod db;
pub mod diag;
pub mod error;
pub mod files;
pub mod hub;
pub mod image_proc;
pub mod links;
pub mod noreplace;
pub mod notify;
pub mod offline_backup;
pub mod pdf_thumb;
pub mod plugins;
pub mod presence;
pub mod routes;
mod safe_fs;
pub mod sessions;
pub mod shared_storage;
mod smb;
pub mod state;
pub mod store;
#[cfg(feature = "test-support")]
pub mod testing;
mod thumb_cache;
pub mod trash;
pub mod webdav;
pub mod ws;

use std::sync::Arc;

use axum::Router;
use server_kit::auth::Identify;

use crate::config::Config;
use crate::hub::Hub;
use crate::notify::WsNotifier;
use crate::state::{AppState, SharedState};

/// How often unfinished writes to the share are tried again.
const ATTACHMENT_RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Replay journaled writes to the share. A failure stays journaled for the next attempt.
pub async fn recover_attachments(state: &AppState) {
    {
        let _guard = state.write_lock().await;
        if let Err(err) = attachment_change::recover(state).await {
            tracing::warn!("Attachment edit is pending: {err:?}");
        }
        if let Err(err) = attachment_removal::recover(state).await {
            tracing::warn!("Attachment removal is pending: {err:?}");
        }
    }
    if let Err(err) = attachment_publication::recover(state).await {
        tracing::warn!("Attachment publication is pending: {err:?}");
    }
}

fn spawn_attachment_retry(state: SharedState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(ATTACHMENT_RETRY_EVERY).await;
            recover_attachments(&state).await;
        }
    });
}

/// データディレクトリと DB を用意し、ルーターを作る。投稿されなかったファイルの掃除も始める。
///
/// サーバーは `into_make_service_with_connect_info::<SocketAddr>()` で動かすこと
/// （認証に接続元のアドレスを使う）。
/// `identify`: who sent a request (the host's whois); not used in dev mode.
pub async fn build(
    config: Config,
    identify: Option<Identify>,
) -> Result<(Router, SharedState), Box<dyn std::error::Error + Send + Sync>> {
    build_with_push(config, identify, None).await
}

/// [`build`] と同じ。`push` があれば、通知と既読の位置を pinohub の push にも送る。
pub async fn build_with_push(
    config: Config,
    identify: Option<Identify>,
    push: Option<Arc<dyn notify::PushSink>>,
) -> Result<(Router, SharedState), Box<dyn std::error::Error + Send + Sync>> {
    use shared_storage::StorageStatus;

    // A missing disk only takes the share away: the server still starts.
    match config.shared_storage_status().await {
        StorageStatus::Ready => tracing::info!("Disnans shared storage marker verified"),
        StorageStatus::Unavailable => tracing::warn!("Disnans shared storage marker not verified"),
        StorageStatus::NotConfigured => config.storage().create_local()?,
    }
    std::fs::create_dir_all(config.files_dir())?;
    std::fs::create_dir_all(config.plugins_dir())?;
    std::fs::create_dir_all(config.avatars_dir())?;
    std::fs::create_dir_all(config.thumbs_dir())?;
    // 前回の途中で残った一時ファイルは捨てる
    let _ = std::fs::remove_dir_all(config.tmp_dir());
    std::fs::create_dir_all(config.tmp_dir())?;

    let pool = db::connect(&config.db_path()).await?;
    shared_storage::bind(&pool, &config).await?;
    let hub = Arc::new(Hub::new());
    let mut notifier = WsNotifier::new(hub.clone());
    if let Some(sink) = push {
        notifier = notifier.with_push(sink, pool.clone());
    }
    let notifier = Arc::new(notifier);
    let state: SharedState = Arc::new(AppState::new(config, pool, hub, notifier, identify));

    recover_attachments(&state).await;
    // 途中で止まったゴミ箱の操作を先に回復する（終わるまで、ルートも周期の処理も始めない）
    // Without the disk, pending entries are recovered when the trash is next used.
    if shared_storage::require_ready(&state.config).await.is_ok() {
        trash::recover(&state).await?;
    }
    files::spawn_cleanup_task(state.clone());
    calls::spawn_sweep_task(state.clone());
    spawn_attachment_retry(state.clone());
    if let Some(group) = state.config.smb_group.clone() {
        smb::spawn(state.clone(), group);
    }
    // 内蔵のバックアップ（既定で有効。DISNANS_BACKUP=0 で止める）
    if backup::enabled() {
        backup::spawn_daily_task(state.clone());
    }
    Ok((routes::router(state.clone()), state))
}
