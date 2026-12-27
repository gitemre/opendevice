//! farm-server binary: tracing init, bind address, serve.

use std::{net::SocketAddr, sync::Arc};

use axum::serve::ListenerExt;
use farm_server::{router, state::Hub};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Bind address when `FARM_BIND` is unset (loopback-only by default).
const DEFAULT_BIND: &str = "127.0.0.1:8080";

fn env_flag(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "farm_server=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let bind: SocketAddr = std::env::var("FARM_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.to_string())
        .parse()?;

    let recordings_dir =
        std::env::var("FARM_RECORDINGS").unwrap_or_else(|_| "recordings".to_string());
    let max_mb = match std::env::var("FARM_RECORDINGS_MAX_MB") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(
                    %err,
                    value = %raw,
                    "invalid FARM_RECORDINGS_MAX_MB; pruning disabled"
                );
                0
            }
        },
        Err(_) => 1024,
    };
    let max_bytes = (max_mb > 0).then(|| max_mb.saturating_mul(1024 * 1024));
    let hub =
        match farm_server::recordings::RecordingStore::with_max_bytes(&recordings_dir, max_bytes) {
            Ok(store) => {
                match store.prune() {
                    Ok(removed) if removed > 0 => {
                        tracing::info!(removed, max_mb, "pruned old recordings");
                    }
                    Ok(_) => {}
                    Err(err) => tracing::warn!(%err, "recording prune failed"),
                }
                match store.cleanup_orphans() {
                    Ok(removed) if removed > 0 => {
                        tracing::info!(removed, "removed orphan recording sidecars");
                    }
                    Ok(_) => {}
                    Err(err) => tracing::warn!(%err, "recording orphan cleanup failed"),
                }
                tracing::info!(dir = %recordings_dir, max_mb, "legacy recording archive available; automatic recording disabled");
                Hub::new().with_recordings(std::sync::Arc::new(store))
            }
            Err(err) => {
                tracing::warn!(%err, dir = %recordings_dir, "recordings disabled");
                Hub::new()
            }
        };
    farm_server::state::cleanup_stale_staged_installs();
    let auth_token = std::env::var("FARM_AUTH_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    if auth_token.is_some() {
        tracing::info!(
            "FARM_AUTH_TOKEN enabled: API and WebSocket endpoints require bearer/query auth"
        );
    } else if !bind.ip().is_loopback() {
        tracing::warn!(
            %bind,
            "farm-server is bound to a non-loopback address without FARM_AUTH_TOKEN; set FARM_AUTH_TOKEN on untrusted networks"
        );
    }
    let hub = Arc::new(
        hub.with_auth_token(auth_token)
            .with_allow_remote_agents(env_flag("FARM_ALLOW_REMOTE_AGENTS"))
            .with_allow_lan_install(env_flag("FARM_ALLOW_LAN_INSTALL")),
    );
    farm_server::reaper::spawn(hub.clone(), farm_server::reaper::ReaperConfig::default());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let bind = listener.local_addr()?;
    tracing::info!(?bind, "farm-server listening");
    // Advertise the actual bound port (FARM_BIND may have asked for :0).
    farm_server::discovery::spawn_for_hub(bind, hub.clone());
    let listener = listener.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    axum::serve(
        listener,
        router(hub).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
