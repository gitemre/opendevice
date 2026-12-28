//! farm-server startup shared by the all-in-one `farm` and `farm server`.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context;
use axum::serve::ListenerExt;
use farm_server::state::Hub;

/// The address the all-in-one `farm` embeds its server on so peers on the
/// company LAN can connect when LAN sharing is explicitly toggled on (non-loopback
/// requests are rejected with 403 while LAN sharing is off).
pub const ALL_IN_ONE_BIND: &str = "0.0.0.0:8080";
/// `farm server`'s bind when neither `--bind` nor `FARM_BIND` is set
/// (loopback-only by default).
pub const DEFAULT_SERVER_BIND: &str = "127.0.0.1:8080";

fn env_flag(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn generate_local_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LocalSessionFile {
    pid: u32,
    port: u16,
    server_id: String,
    local_token: String,
}

fn local_session_path(port: u16) -> PathBuf {
    log_dir().join(format!("local-session-{port}.json"))
}

fn write_local_session_file(port: u16, server_id: &str, local_token: &str) -> std::io::Result<PathBuf> {
    let dir = log_dir();
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("local-session-{port}.json"));
    let payload = serde_json::to_vec(&LocalSessionFile {
        pid: std::process::id(),
        port,
        server_id: server_id.to_string(),
        local_token: local_token.to_string(),
    })
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path)?;
    file.write_all(&payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

fn read_local_session_file(port: u16, expected_server_id: &str) -> Option<String> {
    let path = local_session_path(port);
    let text = fs::read_to_string(path).ok()?;
    let session: LocalSessionFile = serde_json::from_str(&text).ok()?;
    if session.port == port
        && session.server_id == expected_server_id
        && !session.local_token.is_empty()
    {
        Some(session.local_token)
    } else {
        None
    }
}

/// Normalizes wildcard bind addresses (`0.0.0.0`, `::`) to loopback for local
/// dialers (`farm-wall`, `device-farm-agent`, `/health` probe).
fn local_connect_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::from(([127, 0, 0, 1], v4.port()))
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port()))
        }
        other => other,
    }
}

/// Persistent per-user directory where OpenDevice stores `opendevice.log` and
/// `agent.log` for troubleshooting and "Report a Problem" diagnostic bundles.
pub fn log_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("OPENDEVICE_LOG_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Logs")
                .join("OpenDevice");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("OpenDevice").join("logs");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Ok(state) = std::env::var("XDG_STATE_HOME")
            && !state.trim().is_empty()
        {
            return PathBuf::from(state).join("opendevice").join("logs");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("opendevice")
                .join("logs");
        }
    }
    std::env::temp_dir().join("opendevice-logs")
}

/// Rotates `path` to `<path>.prev` when it exceeds `max_bytes` so logs stay
/// bounded on disk across long-lived installations.
pub fn open_rotating_log(path: &Path, max_bytes: u64) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len() >= max_bytes
    {
        let mut prev = path.as_os_str().to_os_string();
        prev.push(".prev");
        let _ = fs::remove_file(&prev);
        let _ = fs::rename(path, &prev);
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[derive(Clone)]
struct SharedFileWriter {
    file: Arc<Mutex<File>>,
}

struct SharedFileGuard<'a> {
    file: &'a Mutex<File>,
}

impl Write for SharedFileGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedFileWriter {
    type Writer = SharedFileGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        SharedFileGuard { file: &self.file }
    }
}

fn build_env_filter(default_filter: &str) -> tracing_subscriber::EnvFilter {
    let mut filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| default_filter.into());
    // Mainline DHT logs Windows WSAETIMEDOUT (os error 10060) as WARN on idle
    // UDP polls; silence unless the caller explicitly enables `mainline` logs.
    if !std::env::var("RUST_LOG")
        .unwrap_or_default()
        .contains("mainline")
        && let Ok(directive) = "mainline=error".parse()
    {
        filter = filter.add_directive(directive);
    }
    filter
}

/// Installs the process tracing subscriber (no-op if one is already set).
pub fn init_tracing(default_filter: &str) {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let filter = build_env_filter(default_filter);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .try_init();
}

/// Installs persistent rotating file logging to `<log_dir>/opendevice.log`
/// (and mirrors to stderr when `RUST_LOG` is explicitly set).
pub fn init_app_logging() -> Option<PathBuf> {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let dir = log_dir();
    let log_path = dir.join("opendevice.log");
    let default_filter = "farm_server=info,farm_wall=info,farm_app=info,device_farm_p2p=info";
    let filter = build_env_filter(default_filter);
    let mirror_stderr = std::env::var_os("RUST_LOG").is_some();

    if let Ok(file) = open_rotating_log(&log_path, 2 * 1024 * 1024) {
        let writer = SharedFileWriter {
            file: Arc::new(Mutex::new(file)),
        };
        let file_layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(writer);
        if mirror_stderr {
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(file_layer)
                .with(tracing_subscriber::fmt::layer())
                .try_init();
        } else {
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(file_layer)
                .try_init();
        }
        return Some(log_path);
    }

    if mirror_stderr {
        init_tracing(default_filter);
    }
    None
}

/// A farm-server available to this process: either one this process started
/// in a background thread, or an existing one already listening on the port.
pub struct EmbeddedServer {
    addr: SocketAddr,
    owned: bool,
    local_token: Option<String>,
    session_file: Option<PathBuf>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EmbeddedServer {
    /// The address the server is reachable on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Whether this process started the server (false when reusing one).
    pub fn owned(&self) -> bool {
        self.owned
    }

    /// Per-launch loopback token required for local HTTP/WS requests when
    /// `FARM_AUTH_TOKEN` is unset.
    pub fn local_token(&self) -> Option<&str> {
        self.local_token.as_deref()
    }

    /// `http://host:port`, the base URL the local wall and agent expect.
    pub fn base_url(&self) -> String {
        format!("http://{}", local_connect_addr(self.addr))
    }

    /// Stops the server when this process owns it and waits for the thread.
    /// A reused server is left running.
    pub fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(path) = self.session_file.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for EmbeddedServer {
    fn drop(&mut self) {
        // Ask a server we own to stop; the runtime's graceful shutdown ends
        // the thread. The thread is detached here (shutdown() joins).
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(path) = self.session_file.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Starts a farm-server on `addr`, in a background tokio thread.
///
/// When the address is already taken by a verified OpenDevice farm-server (its
/// `/health` returns `200 ok` with `X-OpenDevice-Server` and we can authenticate
/// to `/api/sharing`), the existing server is reused instead of failing. When a
/// *different* application (or another OS user's locked OpenDevice server) holds
/// the default port, automatically falls back to the first free port in
/// `port+1..=port+20` (or an OS-assigned ephemeral port).
pub fn start(addr: SocketAddr) -> anyhow::Result<EmbeddedServer> {
    // On macOS and Windows, binding `0.0.0.0:<port>` can succeed even when
    // another process already holds `127.0.0.1:<port>`, causing all loopback
    // traffic to be hijacked by the foreign server. Probe loopback first.
    let listener = if addr.port() != 0 && loopback_port_occupied(addr) {
        let probe = local_connect_addr(addr);
        if let Some(reused_token) = probe_reusable_server(probe) {
            return Ok(EmbeddedServer {
                addr: probe,
                owned: false,
                local_token: reused_token,
                session_file: None,
                shutdown: None,
                thread: None,
            });
        }
        bind_fallback_port(addr).with_context(|| {
            format!("{addr} is already in use on loopback by another app and fallback bind failed")
        })?
    } else {
        match TcpListener::bind(addr) {
            Ok(listener) => listener,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                let probe = local_connect_addr(addr);
                if let Some(reused_token) = probe_reusable_server(probe) {
                    return Ok(EmbeddedServer {
                        addr: probe,
                        owned: false,
                        local_token: reused_token,
                        session_file: None,
                        shutdown: None,
                        thread: None,
                    });
                }
                bind_fallback_port(addr).with_context(|| {
                    format!("{addr} is already in use by another app and fallback bind failed")
                })?
            }
            Err(_) if !addr.ip().is_loopback() => {
                let fallback = local_connect_addr(addr);
                match TcpListener::bind(fallback) {
                    Ok(listener) => listener,
                    Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                        if let Some(reused_token) = probe_reusable_server(fallback) {
                            return Ok(EmbeddedServer {
                                addr: fallback,
                                owned: false,
                                local_token: reused_token,
                                session_file: None,
                                shutdown: None,
                                thread: None,
                            });
                        }
                        bind_fallback_port(fallback)
                            .with_context(|| format!("bind farm-server to {fallback}"))?
                    }
                    Err(err) => {
                        return Err(err).with_context(|| format!("bind farm-server to {fallback}"));
                    }
                }
            }
            Err(err) => return Err(err).with_context(|| format!("bind farm-server to {addr}")),
        }
    };
    listener
        .set_nonblocking(true)
        .context("set the embedded farm-server listener non-blocking")?;
    let local = listener
        .local_addr()
        .context("read the embedded farm-server address")?;

    farm_server::state::cleanup_stale_staged_installs();
    let auth_token = std::env::var("FARM_AUTH_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    let local_token = auth_token.is_none().then(generate_local_token);
    let initial_lan_shared = env_flag("FARM_SHARE_LAN");
    let hub = Arc::new(
        Hub::new()
            .with_auth_token(auth_token)
            .with_local_token(local_token.clone())
            .with_lan_shared(initial_lan_shared)
            .with_allow_remote_agents(env_flag("FARM_ALLOW_REMOTE_AGENTS"))
            .with_allow_lan_install(env_flag("FARM_ALLOW_LAN_INSTALL")),
    );
    let session_file = local_token
        .as_deref()
        .and_then(|tok| write_local_session_file(local.port(), hub.server_id(), tok).ok());

    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("farm-server".into())
        .spawn(move || serve(listener, hub, stop))
        .context("spawn the embedded farm-server thread")?;
    Ok(EmbeddedServer {
        addr: local,
        owned: true,
        local_token,
        session_file,
        shutdown: Some(shutdown),
        thread: Some(thread),
    })
}

/// Serves the hub on `listener` until `stop` fires (graceful shutdown).
fn serve(listener: TcpListener, hub: Arc<Hub>, stop: tokio::sync::oneshot::Receiver<()>) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(%err, "embedded farm-server runtime failed");
            return;
        }
    };
    runtime.block_on(async move {
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(err) => {
                tracing::error!(%err, "embedded farm-server listener failed");
                return;
            }
        };
        let addr = listener.local_addr().ok();
        farm_server::reaper::spawn(hub.clone(), farm_server::reaper::ReaperConfig::default());
        let beacon = addr.and_then(|bind| farm_server::discovery::spawn_for_hub(bind, hub.clone()));
        let listener = listener.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        tracing::info!(
            ?addr,
            lan_shared = hub.lan_shared(),
            local_auth = hub.local_token().is_some(),
            "embedded farm-server listening"
        );
        let served = axum::serve(
            listener,
            farm_server::router(hub).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop.await;
        })
        .await;
        if let Some(beacon) = beacon {
            beacon.abort();
        }
        if let Err(err) = served {
            tracing::error!(%err, "embedded farm-server stopped");
        }
    });
}

fn loopback_port_occupied(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    let probe = local_connect_addr(addr);
    TcpStream::connect_timeout(&probe, Duration::from_millis(80)).is_ok()
}

/// Finds the first free port in `port+1..=port+20` (skipping ports already
/// occupied on loopback), falling back to an OS-assigned ephemeral port.
fn bind_fallback_port(preferred: SocketAddr) -> std::io::Result<TcpListener> {
    let base_port = preferred.port();
    if base_port > 0 {
        for offset in 1..=20u16 {
            if let Some(port) = base_port.checked_add(offset) {
                let candidate = SocketAddr::new(preferred.ip(), port);
                if loopback_port_occupied(candidate) {
                    continue;
                }
                if let Ok(listener) = TcpListener::bind(candidate) {
                    return Ok(listener);
                }
            }
        }
    }
    TcpListener::bind(SocketAddr::new(preferred.ip(), 0))
}

/// Probes `addr` to verify it is a genuine OpenDevice `farm-server` that this
/// OS user can authenticate to. Returns `Some(local_token)` if reusable, or
/// `None` if `addr` is a foreign app or belongs to another user/session.
fn probe_reusable_server(addr: SocketAddr) -> Option<Option<String>> {
    let server_id = opendevice_health_server_id(addr)?;
    let recovered_local = read_local_session_file(addr.port(), &server_id);
    let auth_for_probe = std::env::var("FARM_AUTH_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| recovered_local.clone());
    if sharing_probe_ok(addr, auth_for_probe.as_deref()) {
        Some(recovered_local)
    } else {
        None
    }
}

fn opendevice_health_server_id(addr: SocketAddr) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let request = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    if !response.starts_with("HTTP/1.1 200") || !response.ends_with("ok") {
        return None;
    }
    let head = response.split("\r\n\r\n").next()?;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("x-opendevice-server")
        {
            let id = value.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn sharing_probe_ok(addr: SocketAddr, token: Option<&str>) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let auth_header = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "GET /api/sharing HTTP/1.1\r\nHost: {addr}\r\n{auth_header}Connection: close\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.starts_with("HTTP/1.1 200")
}

#[cfg(test)]
fn health_ok(addr: SocketAddr) -> bool {
    opendevice_health_server_id(addr).is_some()
}

/// `farm server [--bind ADDR]`: the standalone server, with recordings.
pub fn run_server(bind: Option<String>) -> anyhow::Result<()> {
    init_tracing("farm_server=info");
    let bind: SocketAddr = bind
        .or_else(|| std::env::var("FARM_BIND").ok())
        .unwrap_or_else(|| DEFAULT_SERVER_BIND.to_string())
        .parse()
        .context("invalid farm-server bind address")?;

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
                Hub::new().with_recordings(Arc::new(store))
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
    let hub = hub
        .with_auth_token(auth_token)
        .with_allow_remote_agents(env_flag("FARM_ALLOW_REMOTE_AGENTS"))
        .with_allow_lan_install(env_flag("FARM_ALLOW_LAN_INSTALL"));

    let runtime = tokio::runtime::Runtime::new().context("start the tokio runtime")?;
    runtime.block_on(async move {
        let hub = Arc::new(hub);
        farm_server::reaper::spawn(hub.clone(), farm_server::reaper::ReaperConfig::default());
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .with_context(|| format!("bind farm-server to {bind}"))?;
        let bind = listener
            .local_addr()
            .context("read farm-server bound address")?;
        tracing::info!(?bind, "farm-server listening");
        farm_server::discovery::spawn_for_hub(bind, hub.clone());
        let listener = listener.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        axum::serve(
            listener,
            farm_server::router(hub).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .context("serve farm-server")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ephemeral() -> SocketAddr {
        "127.0.0.1:0".parse().expect("valid address")
    }

    /// The server thread may need a moment to start accepting after the
    /// listener is bound; retry briefly instead of racing it.
    fn wait_healthy(addr: SocketAddr) -> bool {
        for _ in 0..100 {
            if health_ok(addr) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn embedded_server_answers_health_on_an_ephemeral_port() {
        let server = start(ephemeral()).expect("start the embedded server");
        assert!(server.owned(), "a free port is ours");
        assert_ne!(server.addr().port(), 0, "the real port is reported");
        assert!(
            wait_healthy(server.addr()),
            "GET /health answers on {}",
            server.addr()
        );
        server.shutdown();
    }

    #[test]
    fn starting_on_a_running_server_reuses_it() {
        let first = start(ephemeral()).expect("start the first server");
        assert!(wait_healthy(first.addr()));

        let second = start(first.addr()).expect("reuse the running server");
        assert!(!second.owned(), "the second handle does not own the server");
        assert_eq!(second.addr(), first.addr());
        assert_eq!(second.base_url(), format!("http://{}", first.addr()));
        // Dropping the reuse handle must not stop the original server.
        drop(second);
        assert!(health_ok(first.addr()), "the owned server still runs");

        first.shutdown();
    }

    #[test]
    fn starting_on_a_port_held_by_another_app_falls_back_to_a_free_port() {
        let foreign = TcpListener::bind("127.0.0.1:0").expect("bind foreign listener");
        let busy_addr = foreign.local_addr().expect("foreign addr");

        let server = start(busy_addr).expect("should fall back to a free port");
        assert!(server.owned(), "fallback server is owned");
        assert_ne!(server.addr().port(), busy_addr.port());
        assert!(
            wait_healthy(server.addr()),
            "fallback server answers /health on {}",
            server.addr()
        );

        server.shutdown();
        drop(foreign);
    }

    #[test]
    fn wildcard_bind_falls_back_when_loopback_port_is_occupied_by_foreign_app() {
        let foreign = TcpListener::bind("127.0.0.1:0").expect("bind foreign listener");
        let port = foreign.local_addr().expect("foreign addr").port();
        let wildcard = SocketAddr::from(([0, 0, 0, 0], port));

        let server = start(wildcard).expect("wildcard bind must detect loopback occupant");
        assert!(server.owned());
        assert_ne!(
            server.addr().port(),
            port,
            "must not dual-bind on top of a foreign 127.0.0.1 listener"
        );
        let connect_addr = local_connect_addr(server.addr());
        assert!(
            wait_healthy(connect_addr),
            "fallback server answers /health on {connect_addr}"
        );

        server.shutdown();
        drop(foreign);
    }

    #[test]
    fn foreign_app_returning_200_ok_on_health_without_opendevice_header_is_not_reused() {
        let foreign = TcpListener::bind("127.0.0.1:0").expect("bind fake health server");
        let busy_addr = foreign.local_addr().expect("addr");
        std::thread::spawn(move || {
            for mut stream in foreign.incoming().flatten() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });

        let server = start(busy_addr).expect("must fall back instead of hijacking foreign /health");
        assert!(server.owned(), "must NOT reuse a foreign /health listener");
        assert_ne!(server.addr().port(), busy_addr.port());
        server.shutdown();
    }
}

#[cfg(test)]
#[tokio::test]
async fn p2p_timeout_logs_the_attempted_socket_without_pairing_material() {
    use device_farm_p2p::P2pSession;
    let path = std::env::temp_dir().join(format!("od-punch-{}.log", rand::random::<u64>()));
    let file = std::fs::File::create_new(&path).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(file)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    // Bound but silent, so there is no reliance on a public STUN server.
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap().to_string();
    let session = P2pSession::prepare(Some("ws://127.0.0.1:8080"), true)
        .await
        .unwrap();
    let result = session
        .upgrade_as_host_with_timeout(
            &[addr.clone(), "invalid-candidate".into()],
            "private-fingerprint",
            [11; 32],
            std::time::Duration::from_millis(100),
        )
        .await;
    assert!(matches!(result, Err(ref err) if err.contains("timed out")));
    drop(guard);
    let log = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(path);
    assert!(
        log.contains("UDP hole-punching timed out") && log.contains(&addr),
        "{log}"
    );
    assert!(!log.contains("private-fingerprint") && !log.contains("invalid-candidate"));
}
