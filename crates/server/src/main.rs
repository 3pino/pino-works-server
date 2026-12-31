use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::serve::ListenerExt;
use pino_works_server::config::{Config, command_data_dir};
use pino_works_server::legacy;
use pino_works_server::update::{self, RESTART_EXIT_CODE, Restart};
use pino_works_server::{BoxError, VERSION};
use pinohub_server::versions;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// After a stop is requested, how long to wait for connections to close.
const STOP_GRACE: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--version" | "-V") => {
            println!("{}", update::version_line(VERSION));
            return Ok(());
        }
        // The versions each device's pinohub sent: for the server's owner
        Some("devices") => {
            let json = match args.next() {
                None => false,
                Some(arg) if arg.to_str() == Some("--json") && args.next().is_none() => true,
                Some(_) => return Err("Usage: pino-works-server devices [--json]".into()),
            };
            let data = command_data_dir(
                std::env::var_os("PINO_DATA_DIR").map(Into::into),
                std::env::current_exe().ok().as_deref(),
            );
            let db = data.join("pinohub").join("pinohub.db");
            if !db.is_file() {
                return Err(format!("No database at {} (set PINO_DATA_DIR)", db.display()).into());
            }
            let devices = versions::list(&db).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&devices)?);
            } else {
                print!("{}", versions::table(&devices));
            }
            return Ok(());
        }
        Some("stage-disnans-attachments") => {
            let (Some(snapshot), Some(output), None) = (args.next(), args.next(), args.next())
            else {
                return Err(
                    "Usage: pino-works-server stage-disnans-attachments <snapshot> <stage>".into(),
                );
            };
            let count =
                disnans_server::attachment_stage::stage(Path::new(&snapshot), Path::new(&output))
                    .await?;
            println!("Verified {count} staged Disnans attachments");
            return Ok(());
        }
        Some("stage-disnans-share") => {
            let (Some(snapshot), Some(output), None) = (args.next(), args.next(), args.next())
            else {
                return Err(
                    "Usage: pino-works-server stage-disnans-share <snapshot> <stage>".into(),
                );
            };
            let count =
                disnans_server::share_stage::stage(Path::new(&snapshot), Path::new(&output))
                    .await?;
            println!("Verified staged Disnans share and {count} attachments");
            return Ok(());
        }
        Some("cutover-disnans-share") => {
            let (Some(data), Some(generation), None) = (args.next(), args.next(), args.next())
            else {
                return Err(
                    "Usage: pino-works-server cutover-disnans-share <disnans-data> <new-generation>"
                        .into(),
                );
            };
            let count =
                disnans_server::cutover::cutover(Path::new(&data), Path::new(&generation)).await?;
            println!(
                "The Disnans share holds {count} attachments; set DISNANS_SHARED_MODE=external"
            );
            return Ok(());
        }
        Some(command @ ("backup-disnans-legacy" | "backup-disnans-shared")) => {
            let (Some(data), Some(generation), None) = (args.next(), args.next(), args.next())
            else {
                return Err(format!(
                    "Usage: pino-works-server {command} <disnans-data> <new-generation>"
                )
                .into());
            };
            let data = Path::new(&data);
            let generation = Path::new(&generation);
            if command == "backup-disnans-legacy" {
                disnans_server::offline_backup::create_legacy(data, generation).await?;
            } else {
                disnans_server::offline_backup::create(data, generation).await?;
            }
            println!("Verified Disnans backup generation");
            return Ok(());
        }
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new("info,pino_works_server=debug,disnans_server=debug,offsave_server=debug,pinohub_server=debug,sync_server=debug")
        }))
        .init();

    let config = Config::from_env()?;
    if config.dev {
        tracing::warn!("dev mode: no whois; the user comes from X-Dev-User / ?dev_user=");
    }
    if config.origin_check == server_kit::origin::OriginCheckMode::Log {
        tracing::warn!(
            "PINO_ORIGIN_CHECK=log: foreign Origin/Host requests are logged only and not rejected"
        );
    }
    tracing::info!(data_dir = %config.data_dir.display(), "data directory");
    let apps = pino_works_server::build(&config).await?;

    // Bind everything first, so that a taken port fails the start (systemd retries)
    let unified = apps.router();
    let mut listeners: Vec<(SocketAddr, &str, Router)> =
        vec![(config.bind, "unified", unified.clone())];
    if let Some(local) = config.local_bind {
        listeners.push((local, "unified, loopback for Tailscale Serve", unified));
    }
    for addr in &config.legacy_disnans {
        listeners.push((
            *addr,
            "legacy disnans",
            legacy::note_use(apps.disnans_router.clone(), "legacy disnans"),
        ));
    }
    for addr in &config.legacy_offsave {
        listeners.push((
            *addr,
            "legacy offsave",
            legacy::note_use(apps.offsave_router.clone(), "legacy offsave"),
        ));
    }
    let mut bound = Vec::new();
    for (addr, label, router) in listeners {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("cannot listen on {addr} ({label}): {e}"))?;
        tracing::info!("listening on {addr} ({label})");
        bound.push((listener, router));
    }

    let restart = Arc::new(Restart::default());
    tracing::info!(
        version = VERSION,
        auto_update = config.auto_update,
        "3pino Works Server started"
    );
    if config.auto_update {
        update::spawn_update_task(
            apps.clone(),
            restart.clone(),
            update::RELEASE_API_URL.into(),
        );
    }

    let stop = CancellationToken::new();
    tokio::spawn(stop_on_signal(stop.clone(), restart.clone()));

    let mut servers = JoinSet::new();
    for (listener, router) in bound {
        let stop = stop.clone();
        servers.spawn(async move {
            // Without it a small answer waits for the acknowledgement of what was sent before
            // (Nagle): some 40 ms for each small file.
            let listener = listener.tap_io(|stream| {
                if let Err(e) = stream.set_nodelay(true) {
                    tracing::debug!("cannot set TCP_NODELAY: {e}");
                }
            });
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
        });
    }

    // Stop gracefully; give up waiting for connections after STOP_GRACE
    let forced = {
        let stop = stop.clone();
        let apps = apps.clone();
        async move {
            stop.cancelled().await;
            apps.close_connections();
            tokio::time::sleep(STOP_GRACE).await;
        }
    };
    let result = tokio::select! {
        result = wait_all(&mut servers, &stop) => result,
        _ = forced => {
            tracing::warn!("connections did not close in time; exiting anyway");
            Ok(())
        }
    };
    result?;

    if restart.requested() {
        tracing::info!("exiting with code {RESTART_EXIT_CODE} to restart");
        std::process::exit(RESTART_EXIT_CODE);
    }
    Ok(())
}

/// Waits for every listener to finish. One finishing before a stop was requested is an error
/// (systemd restarts the server).
async fn wait_all(
    servers: &mut JoinSet<std::io::Result<()>>,
    stop: &CancellationToken,
) -> Result<(), BoxError> {
    while let Some(joined) = servers.join_next().await {
        let outcome = match joined {
            Ok(Ok(())) if stop.is_cancelled() => continue,
            Ok(Ok(())) => "stopped unexpectedly".to_owned(),
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };
        stop.cancel();
        return Err(format!("a listener failed: {outcome}").into());
    }
    Ok(())
}

/// Ctrl+C, SIGTERM, or a restart request after an update.
async fn stop_on_signal(stop: CancellationToken, restart: Arc<Restart>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        _ = restart.wait() => {},
    }
    tracing::info!("stopping");
    stop.cancel();
}
