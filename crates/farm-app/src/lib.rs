//! farm-app: the single `farm` binary that bundles the device farm.
//!
//! One install, one entry point. With no arguments `farm` starts an embedded
//! `farm-server` (or reuses one already listening on the port) and opens the
//! native Rune wall against it. The subcommands run each piece alone:
//! `server`, `wall`, `relay` and `agent`. The standalone binaries
//! (`farm-server`, `farm-wall`, `farm-relay`, `device-farm-agent`) keep
//! working unchanged for development and for deployments that want one
//! process per role.

pub mod cli;
#[cfg(target_os = "macos")]
mod legacy_agent;
pub mod server;

use std::net::SocketAddr;

/// Runs the `farm` CLI and returns when the selected mode finishes.
pub fn run() -> anyhow::Result<()> {
    match cli::parse(std::env::args().skip(1))? {
        cli::Command::AllInOne => run_all_in_one(),
        cli::Command::Server { bind } => server::run_server(bind),
        cli::Command::Wall => {
            farm_wall::run();
            Ok(())
        }
        cli::Command::Relay {
            bind,
            enrollment_token,
            trust_proxy,
            trust_proxy_header,
            stun_bind,
        } => run_relay(
            bind,
            enrollment_token,
            trust_proxy,
            trust_proxy_header,
            stun_bind,
        ),
        cli::Command::Agent { args } => run_agent(&args),
        cli::Command::Help(topic) => {
            print!("{}", topic.usage());
            Ok(())
        }
    }
}

/// Managed child `device-farm-agent` running alongside the all-in-one `farm`
/// window, terminated cleanly when the window exits.
struct LocalAgentGuard(std::process::Child);

impl Drop for LocalAgentGuard {
    fn drop(&mut self) {
        // Closing our end lets the agent shut down even on platforms where
        // the native UI exits the process without unwinding this guard.
        drop(self.0.stdin.take());
        for _ in 0..25 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawns `device-farm-agent --server <base_url>` in auto-USB hot-plug mode
/// when running interactively (not in `--snap`/`--scene`/`--tree` test modes
/// and not opted out via `FARM_NO_LOCAL_AGENT`). Passes `local_token` via
/// environment variable (`LDF_LOCAL_TOKEN`) rather than argv.
fn maybe_spawn_local_agent(base_url: &str, local_token: Option<&str>) -> Option<LocalAgentGuard> {
    if std::env::var_os("FARM_NO_LOCAL_AGENT").is_some()
        || std::env::var_os("FARM_WALL_SCENE").is_some()
    {
        return None;
    }
    let has_wall_test_flag = std::env::args()
        .skip(1)
        .any(|arg| matches!(arg.as_str(), "--snap" | "--scene" | "--tree"));
    if has_wall_test_flag {
        return None;
    }
    let exe = find_agent_binary()?;
    let mut cmd = std::process::Command::new(&exe);
    #[cfg(target_os = "macos")]
    legacy_agent::stop_orphans(&exe, base_url, &server::log_dir());
    cmd.args(["--server", base_url])
        .env("LDF_MANAGED_STDIN", "1")
        .stdin(std::process::Stdio::piped());
    if let Some(token) = local_token {
        cmd.env("LDF_LOCAL_TOKEN", token);
    }
    if std::env::var_os("RUST_LOG").is_none() {
        cmd.env("RUST_LOG", "info,mainline=error");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if std::env::var_os("RUST_LOG").is_none() {
        let agent_log = server::log_dir().join("agent.log");
        if let Ok(file) = server::open_rotating_log(&agent_log, 2 * 1024 * 1024)
            && let Ok(err_file) = file.try_clone()
        {
            cmd.stdout(std::process::Stdio::from(file))
                .stderr(std::process::Stdio::from(err_file));
        } else {
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
    }
    match cmd.spawn() {
        Ok(child) => {
            tracing::info!(agent = %exe.display(), server = %base_url, "started local USB device agent");
            eprintln!("farm: started local USB device agent ({})", exe.display());
            Some(LocalAgentGuard(child))
        }
        Err(err) => {
            tracing::error!(agent = %exe.display(), %err, "could not start local USB device agent");
            eprintln!(
                "farm: could not start local device agent ({}): {err}",
                exe.display()
            );
            None
        }
    }
}

/// The all-in-one mode: embedded server first, then the wall in this process.
///
/// The server runs on its own tokio runtime in a background thread, so the
/// Rune event loop owns the main thread. When another farm-server already
/// owns `127.0.0.1:8080` (a second `farm` window, or a dev `farm-server`) the
/// wall simply connects to it instead of failing to bind.
fn run_all_in_one() -> anyhow::Result<()> {
    let log_file = server::init_app_logging();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        log_file = ?log_file,
        "starting OpenDevice"
    );
    let addr: SocketAddr = server::ALL_IN_ONE_BIND
        .parse()
        .expect("ALL_IN_ONE_BIND is a valid socket address");
    let embedded = server::start(addr)?;
    if embedded.owned() {
        tracing::info!(url = %embedded.base_url(), "embedded farm-server listening");
        eprintln!("farm: farm-server listening on {}", embedded.base_url());
    } else {
        tracing::info!(url = %embedded.base_url(), "reusing existing farm-server");
        eprintln!(
            "farm: reusing the farm-server already running on {}",
            embedded.base_url()
        );
    }
    let _local_agent = if embedded.owned() {
        maybe_spawn_local_agent(&embedded.base_url(), embedded.local_token())
    } else {
        None
    };
    farm_wall::run_with_base_and_token(
        Some(embedded.base_url()),
        embedded.local_token().map(str::to_owned),
    );
    drop(_local_agent);
    embedded.shutdown();
    Ok(())
}

/// Runs the relay alone (`farm relay`), like the `farm-relay` binary.
fn run_relay(
    bind: Option<String>,
    enrollment_token: Option<String>,
    trust_proxy: bool,
    trust_proxy_header: Option<String>,
    stun_bind: Option<String>,
) -> anyhow::Result<()> {
    use anyhow::{Context, bail};

    let bind = bind
        .or_else(|| std::env::var("LDF_BIND").ok())
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let token = enrollment_token
        .or_else(|| std::env::var("LDF_ENROLLMENT_TOKEN").ok())
        .unwrap_or_default();
    let trust_proxy = trust_proxy
        || std::env::var("LDF_TRUST_PROXY").ok().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
    let trust_proxy_header = match trust_proxy_header
        .or_else(|| std::env::var("LDF_TRUST_PROXY_HEADER").ok())
    {
        Some(raw) => farm_relay::TrustedProxyHeader::parse(&raw).map_err(anyhow::Error::msg)?,
        None => farm_relay::TrustedProxyHeader::XRealIp,
    };
    let stun_bind = stun_bind
        .or_else(|| {
            std::env::var("LDF_STUN_BIND")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .map(|addr| {
            addr.parse::<SocketAddr>()
                .with_context(|| format!("invalid relay STUN bind address: {addr}"))
        })
        .transpose()?;
    if token.is_empty() {
        bail!("missing enrollment token: pass --enrollment-token or set LDF_ENROLLMENT_TOKEN");
    }
    let bind: SocketAddr = bind
        .parse()
        .with_context(|| format!("invalid relay bind address: {bind}"))?;

    server::init_tracing("farm_relay=info");
    let runtime = tokio::runtime::Runtime::new().context("start the tokio runtime")?;
    runtime.block_on(async move {
        use axum::serve::ListenerExt;
        let _stun_task = if let Some(stun_addr) = stun_bind {
            let (local, task) = device_farm_p2p::spawn_stun_server(stun_addr)
                .await
                .with_context(|| format!("bind UDP STUN responder to {stun_addr}"))?;
            tracing::info!(%local, "farm-relay STUN responder listening");
            Some(task)
        } else {
            None
        };
        let state = farm_relay::new_state(
            farm_relay::RelayConfig::new(token)
                .with_trust_proxy(trust_proxy)
                .with_trust_proxy_header(trust_proxy_header),
        );
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .with_context(|| format!("bind farm-relay to {bind}"))?
            .tap_io(|stream| {
                let _ = stream.set_nodelay(true);
            });
        tracing::info!(%bind, trust_proxy, ?trust_proxy_header, "farm-relay listening");
        axum::serve(
            listener,
            farm_relay::router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .context("serve farm-relay")
    })
}

/// Runs the host agent (`farm agent [ARGS...]`).
///
/// `device-farm-agent` exposes its whole command line, backend selection and
/// startup in its binary, not in its library (the lib exports the runtime,
/// admin server and backends as building blocks). Rather than duplicate that
/// large front end - or refactor a crate this change does not own - `farm`
/// locates the `device-farm-agent` binary (next to itself first, then `PATH`),
/// spawns it with the arguments untouched and waits, propagating its exit
/// code. That keeps `farm agent --android ...` and `--doctor` exactly as
/// documented for the standalone binary.
fn run_agent(args: &[String]) -> anyhow::Result<()> {
    use anyhow::{Context, bail};

    let exe = find_agent_binary().ok_or_else(|| {
        anyhow::anyhow!(
            "device-farm-agent not found next to {} or on PATH; build it with \
             `cargo build -p device-farm-agent` or install it alongside `farm`",
            std::env::current_exe()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "farm".to_string())
        )
    })?;
    let status = std::process::Command::new(&exe)
        .args(args)
        .status()
        .with_context(|| format!("spawn {}", exe.display()))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => bail!("device-farm-agent terminated by a signal"),
    }
}

/// Finds `device-farm-agent` beside the running `farm` binary, then on `PATH`.
fn find_agent_binary() -> Option<std::path::PathBuf> {
    let name = format!("device-farm-agent{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
}
