//! farm-relay binary: CLI/env config, tracing init, bind and serve.

use std::net::SocketAddr;

use anyhow::{Context, bail};
use axum::serve::ListenerExt;
use farm_relay::{RelayConfig, TrustedProxyHeader, new_state, router};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const DEFAULT_BIND: &str = "127.0.0.1:8080";
const USAGE: &str = concat!(
    "Usage: farm-relay [--bind <addr>] --enrollment-token <token> [--trust-proxy] [--trust-proxy-header <mode>] [--stun-bind <addr>]\n",
    "Options:\n",
    "  --bind <addr>                  Bind address (env LDF_BIND, default 127.0.0.1:8080)\n",
    "  --enrollment-token <token>     Relay enrollment token (env LDF_ENROLLMENT_TOKEN)\n",
    "  --trust-proxy                  Read client IP from reverse-proxy headers (env LDF_TRUST_PROXY=1)\n",
    "  --trust-proxy-header <mode>    Proxy header mode: x-real-ip (default), cf-connecting-ip, x-forwarded-for (env LDF_TRUST_PROXY_HEADER)\n",
    "  --stun-bind <addr>             Optional UDP STUN responder for Direct P2P (env LDF_STUN_BIND, e.g. 0.0.0.0:3478)\n",
    "  -h, --help                     Show this help message",
);

fn parse_bool_env(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_args(
    args: impl Iterator<Item = String>,
) -> anyhow::Result<(
    SocketAddr,
    String,
    bool,
    TrustedProxyHeader,
    Option<SocketAddr>,
)> {
    let mut bind = std::env::var("LDF_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_string());
    let mut token = std::env::var("LDF_ENROLLMENT_TOKEN").ok();
    let mut trust_proxy = parse_bool_env("LDF_TRUST_PROXY");
    let mut trust_proxy_header_raw = std::env::var("LDF_TRUST_PROXY_HEADER").ok();
    let mut stun_bind = std::env::var("LDF_STUN_BIND")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                bind = args.next().context("--bind requires an address")?;
            }
            "--enrollment-token" => {
                token = Some(args.next().context("--enrollment-token requires a value")?);
            }
            "--trust-proxy" => {
                trust_proxy = true;
            }
            "--trust-proxy-header" => {
                trust_proxy_header_raw = Some(
                    args.next()
                        .context("--trust-proxy-header requires a value")?,
                );
            }
            "--stun-bind" => {
                stun_bind = Some(args.next().context("--stun-bind requires an address")?);
            }
            other => {
                if let Some(value) = other.strip_prefix("--bind=") {
                    bind = value.to_string();
                } else if let Some(value) = other.strip_prefix("--enrollment-token=") {
                    token = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--trust-proxy-header=") {
                    trust_proxy_header_raw = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--stun-bind=") {
                    stun_bind = Some(value.to_string());
                } else {
                    bail!("unknown argument");
                }
            }
        }
    }
    let token = token.unwrap_or_default();
    if token.is_empty() {
        bail!("missing enrollment token: pass --enrollment-token or set LDF_ENROLLMENT_TOKEN");
    }
    let bind: SocketAddr = bind
        .parse()
        .with_context(|| format!("invalid bind address: {bind}"))?;
    let trust_proxy_header = match trust_proxy_header_raw {
        Some(raw) => TrustedProxyHeader::parse(&raw).map_err(anyhow::Error::msg)?,
        None => TrustedProxyHeader::XRealIp,
    };
    let stun_bind = stun_bind
        .map(|addr| {
            addr.parse::<SocketAddr>()
                .with_context(|| format!("invalid stun bind address: {addr}"))
        })
        .transpose()?;
    Ok((bind, token, trust_proxy, trust_proxy_header, stun_bind))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let (bind, token, trust_proxy, trust_proxy_header, stun_bind) = parse_args(args.into_iter())?;
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "farm_relay=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let _stun_task = if let Some(stun_addr) = stun_bind {
        let (local, task) = device_farm_p2p::spawn_stun_server(stun_addr)
            .await
            .with_context(|| format!("bind UDP STUN responder to {stun_addr}"))?;
        tracing::info!(%local, "farm-relay STUN responder listening");
        Some(task)
    } else {
        None
    };

    let state = new_state(
        RelayConfig::new(token)
            .with_trust_proxy(trust_proxy)
            .with_trust_proxy_header(trust_proxy_header),
    );
    let listener = tokio::net::TcpListener::bind(bind).await?.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    tracing::info!(%bind, trust_proxy, ?trust_proxy_header, "farm-relay listening");
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
