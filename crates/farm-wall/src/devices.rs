//! `/api/devices` polling on a background thread.
//!
//! One poll covers every known server: the wall's configured one plus the farm
//! servers the discovery listener heard from recently. The lists are merged
//! with the configured server first; a device id that appears twice keeps its
//! first entry and is noted in [`DevicesSnapshot::duplicates`]. Every device
//! carries the base URL of its own server ([`DevicesSnapshot::server_of`]), so
//! preview connections and the control permission check know where it lives.
//!
//! The UI thread never blocks on the network: a worker thread fetches the
//! device lists every [`POLL_INTERVAL`], stores the newest snapshot, and wakes
//! the app through the [`Waker`] installed from `AppSpec::setup`. `AppSpec::poll`
//! takes the snapshot and updates the state.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use device_farm_protocol::DeviceInfo;
use rune::Waker;

use crate::discovery::{DiscoveredServer, Discovery};

/// How often the wall refreshes its device list.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// One farm server the wall polls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerInfo {
    /// Base URL, e.g. `http://192.168.1.20:8080` (no trailing slash).
    pub base_url: String,
    /// Friendly name from the beacon (`None` for a URL-only server).
    pub name: Option<String>,
}

impl ServerInfo {
    /// The chip label: the discovered name or the bare host:port.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| host_port(&self.base_url))
    }
}

/// LAN sharing status reported by the local server's `GET /api/sharing`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct SharingState {
    pub shared: bool,
    pub server_id: String,
    pub server_name: String,
    pub lan_address: Option<String>,
}

/// A merged device list plus where each device came from.
#[derive(Clone, Debug, Default)]
pub struct DevicesSnapshot {
    /// Every device, server by server (configured server first).
    pub devices: Vec<DeviceInfo>,
    /// The servers that were polled, in the same order.
    pub servers: Vec<ServerInfo>,
    /// Device id -> base URL of the server that listed it.
    pub server_of: HashMap<String, String>,
    /// Device ids listed by more than one server (the first one kept).
    pub duplicates: Vec<String>,
    /// Per-server failures; the snapshot is still `Ok` while one server answers.
    pub errors: Vec<String>,
    /// Local host LAN sharing status, when `/api/sharing` is supported.
    pub sharing: Option<SharingState>,
}

impl DevicesSnapshot {
    /// Whether a new poll carries exactly the same data as this one. The wall
    /// is woken only for a real change, so an idle window does no work.
    pub fn same_as(&self, other: &Self) -> bool {
        self.servers == other.servers
            && self.server_of == other.server_of
            && self.duplicates == other.duplicates
            && self.errors == other.errors
            && self.sharing == other.sharing
            && self.devices.len() == other.devices.len()
            && self
                .devices
                .iter()
                .zip(&other.devices)
                .all(|(a, b)| same_device(a, b))
    }
}

fn same_device(a: &DeviceInfo, b: &DeviceInfo) -> bool {
    a.id == b.id
        && a.name == b.name
        && a.platform == b.platform
        && a.model == b.model
        && a.os_version == b.os_version
        && a.serial == b.serial
        && a.status == b.status
        && a.screen_width == b.screen_width
        && a.screen_height == b.screen_height
        && a.density_dpi == b.density_dpi
        && a.battery_level == b.battery_level
        && a.temperature_celsius == b.temperature_celsius
        && a.connected_at == b.connected_at
        && a.last_seen == b.last_seen
}

/// One poll result: the merged lists, or a human-readable failure.
pub type Snapshot = Result<DevicesSnapshot, String>;

/// Shared handle to the polling thread's latest result.
#[derive(Clone, Default)]
pub struct DeviceFeed {
    inner: Arc<FeedInner>,
}

#[derive(Default)]
struct FeedInner {
    latest: Mutex<Option<Snapshot>>,
    waker: Mutex<Option<Waker>>,
    started: AtomicBool,
    discovery: Discovery,
    refresh_signal: (Mutex<bool>, Condvar),
}

impl DeviceFeed {
    /// Starts polling every known server forever on a worker thread. Safe to
    /// call more than once (later calls do nothing); normally called from
    /// `App::on_ready`.
    pub fn start(&self, base_url: String) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("farm-wall-devices".into())
            .spawn(move || poll_loop(&base_url, &inner))
            .expect("spawn the device poll thread");
    }

    /// The discovery handle this feed reads; the app starts its listener in
    /// `on_ready` so tests and scenes never bind the UDP port.
    pub fn discovery(&self) -> Discovery {
        self.inner.discovery.clone()
    }

    /// Installs the UI waker (called from `AppSpec::setup`).
    pub fn set_waker(&self, waker: Waker) {
        *self.inner.waker.lock().expect("waker lock") = Some(waker);
    }

    /// Takes the newest snapshot, if one arrived since the last take.
    pub fn take(&self) -> Option<Snapshot> {
        self.inner.latest.lock().expect("latest lock").take()
    }

    /// Toggles LAN sharing on `base_url` asynchronously and triggers an
    /// immediate snapshot refresh.
    pub fn set_lan_sharing(&self, base_url: String, shared: bool) {
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("farm-wall-sharing".into())
            .spawn(move || {
                let url = format!("{}/api/sharing", base_url.trim_end_matches('/'));
                let mut req = ureq::post(&url)
                    .timeout(REQUEST_TIMEOUT)
                    .set("Content-Type", "application/json");
                if let Some(token) = crate::auth::bearer_token_for_url(&url) {
                    req = req.set("Authorization", &format!("Bearer {token}"));
                }
                let body = serde_json::json!({ "shared": shared }).to_string();
                let _ = req.send_string(&body);
                let (lock, cvar) = &inner.refresh_signal;
                *lock.lock().expect("refresh lock") = true;
                cvar.notify_one();
            })
            .ok();
    }
}

fn poll_loop(base_url: &str, inner: &FeedInner) {
    let pool = FetchPool::new(FETCH_WORKERS);
    let mut last: Option<Snapshot> = None;
    loop {
        let snapshot = poll_once(base_url, &inner.discovery, &pool);
        let changed = match (&last, &snapshot) {
            (Some(Ok(old)), Ok(new)) => !old.same_as(new),
            (Some(Err(old)), Err(new)) => old != new,
            _ => true,
        };
        last = Some(snapshot.clone());
        // An unchanged poll neither wakes the app nor rebuilds its view.
        if changed {
            *inner.latest.lock().expect("latest lock") = Some(snapshot);
            let waker = inner.waker.lock().expect("waker lock").clone();
            if let Some(waker) = waker {
                waker();
            }
        }
        let (lock, cvar) = &inner.refresh_signal;
        let mut guard = lock.lock().expect("refresh lock");
        if !*guard {
            let (g, _) = cvar
                .wait_timeout(guard, POLL_INTERVAL)
                .expect("refresh condvar");
            guard = g;
        }
        *guard = false;
    }
}

/// One full poll: resolve the server list, fetch them in parallel, merge.
fn poll_once(default_base: &str, discovery: &Discovery, pool: &FetchPool) -> Snapshot {
    let sharing = fetch_sharing(default_base);
    let local_id = sharing.as_ref().map(|s| s.server_id.as_str());
    let local_name = sharing.as_ref().map(|s| s.server_name.as_str());
    let servers = server_list(default_base, local_id, local_name, &discovery.servers());
    let results = pool.fetch_all(&servers);
    let mut snap = merge(servers, results)?;
    snap.sharing = sharing;
    Ok(snap)
}

/// The configured server first, then discovered ones, deduplicated by
/// host:port and `server_id`.
fn server_list(
    default_base: &str,
    local_server_id: Option<&str>,
    local_server_name: Option<&str>,
    discovered: &[DiscoveredServer],
) -> Vec<ServerInfo> {
    let default_base = default_base.trim_end_matches('/').to_string();
    let mut servers = vec![ServerInfo {
        base_url: default_base.clone(),
        name: local_server_name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string),
    }];
    let mut seen: HashSet<String> = HashSet::from([host_port(&default_base)]);
    for server in discovered {
        if let (Some(local), Some(remote)) = (local_server_id, server.server_id.as_deref())
            && local == remote
        {
            if servers[0].name.is_none() && !server.name.trim().is_empty() {
                servers[0].name = Some(server.name.clone());
            }
            continue;
        }
        let base_url = server.base_url();
        let key = host_port(&base_url);
        if !seen.insert(key.clone()) {
            if let Some(entry) = servers
                .iter_mut()
                .find(|entry| host_port(&entry.base_url) == key)
                && entry.name.is_none()
            {
                entry.name = Some(server.name.clone());
            }
            continue;
        }
        servers.push(ServerInfo {
            base_url,
            name: Some(server.name.clone()),
        });
    }
    servers
}

/// The `host:port` authority of a base URL, lowercased: the discovery dedupe
/// key (`http://Host:8080/` and `http://host:8080` are the same server).
fn host_port(base_url: &str) -> String {
    let authority = base_url.trim().trim_end_matches('/');
    let authority = authority
        .split_once("://")
        .map_or(authority, |(_, rest)| rest);
    authority
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// How many fetch workers stay alive across polls.
const FETCH_WORKERS: usize = 4;

/// One job: a server to poll and where to send its result.
type FetchJob = (
    ServerInfo,
    std::sync::mpsc::Sender<(ServerInfo, Result<Vec<DeviceInfo>, String>)>,
);

/// A small persistent pool. Workers are reused every poll instead of a thread
/// per server per poll; one lane per worker keeps `recv` from serializing them.
struct FetchPool {
    lanes: Vec<std::sync::mpsc::Sender<FetchJob>>,
    next: AtomicUsize,
}

impl FetchPool {
    fn new(workers: usize) -> Self {
        let mut lanes = Vec::with_capacity(workers);
        for i in 0..workers {
            let (tx, rx) = std::sync::mpsc::channel::<FetchJob>();
            std::thread::Builder::new()
                .name(format!("farm-wall-fetch-{i}"))
                .spawn(move || {
                    while let Ok((server, done)) = rx.recv() {
                        let url = format!("{}/api/devices", server.base_url);
                        let _ = done.send((server, fetch(&url)));
                    }
                })
                .expect("spawn a fetch worker");
            lanes.push(tx);
        }
        Self {
            lanes,
            next: AtomicUsize::new(0),
        }
    }

    /// Fetches every server's list in parallel, keeping the server order so
    /// the merge is deterministic.
    fn fetch_all(
        &self,
        servers: &[ServerInfo],
    ) -> Vec<(ServerInfo, Result<Vec<DeviceInfo>, String>)> {
        let mut pending = Vec::with_capacity(servers.len());
        for server in servers {
            let lane = self.next.fetch_add(1, Ordering::Relaxed) % self.lanes.len();
            let (done, result) = std::sync::mpsc::channel();
            let sent = self.lanes[lane].send((server.clone(), done)).is_ok();
            pending.push((server.clone(), result, sent));
        }
        pending
            .into_iter()
            .map(|(server, result, sent)| {
                if !sent {
                    return (server, Err("fetch worker stopped".into()));
                }
                result
                    .recv()
                    .unwrap_or_else(|_| (server, Err("fetch worker stopped".into())))
            })
            .collect()
    }
}

/// Merges per-server results: an online copy always supersedes a stale
/// `Offline` entry from an earlier server (e.g. a phone unplugged from this
/// machine and plugged into a teammate's host); otherwise the first server
/// wins a device id and later copies are noted.
fn merge(
    servers: Vec<ServerInfo>,
    results: Vec<(ServerInfo, Result<Vec<DeviceInfo>, String>)>,
) -> Snapshot {
    let mut snapshot = DevicesSnapshot {
        servers,
        ..DevicesSnapshot::default()
    };
    for (server, result) in results {
        match result {
            Ok(devices) => {
                for device in devices {
                    if let Some(kept) = snapshot.server_of.get(&device.id).cloned() {
                        let replaced = device.status != device_farm_protocol::DeviceStatus::Offline
                            && snapshot.devices.iter_mut().any(|existing| {
                                if existing.id == device.id
                                    && existing.status == device_farm_protocol::DeviceStatus::Offline
                                {
                                    *existing = device.clone();
                                    true
                                } else {
                                    false
                                }
                            });
                        if replaced {
                            snapshot
                                .server_of
                                .insert(device.id.clone(), server.base_url.clone());
                        } else {
                            snapshot.duplicates.push(format!(
                                "{} on {} (kept on {})",
                                device.id, server.base_url, kept
                            ));
                        }
                        continue;
                    }
                    snapshot
                        .server_of
                        .insert(device.id.clone(), server.base_url.clone());
                    snapshot.devices.push(device);
                }
            }
            Err(err) => snapshot.errors.push(format!("{}: {err}", server.base_url)),
        }
    }
    if snapshot.devices.is_empty() && !snapshot.errors.is_empty() {
        return Err(snapshot.errors.join("; "));
    }
    Ok(snapshot)
}

fn fetch(url: &str) -> Result<Vec<DeviceInfo>, String> {
    let mut request = ureq::get(url).timeout(REQUEST_TIMEOUT);
    if let Some(token) = crate::auth::bearer_token_for_url(url) {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let body = request
        .call()
        .map_err(|err| format!("server unreachable: {err}"))?
        .into_string()
        .map_err(|err| format!("read /api/devices: {err}"))?;
    serde_json::from_str(&body).map_err(|err| format!("parse /api/devices: {err}"))
}

fn fetch_sharing(base_url: &str) -> Option<SharingState> {
    let url = format!("{}/api/sharing", base_url.trim_end_matches('/'));
    let mut request = ureq::get(&url).timeout(Duration::from_millis(800));
    if let Some(token) = crate::auth::bearer_token_for_url(&url) {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let body = request.call().ok()?.into_string().ok()?;
    serde_json::from_str(&body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::{DeviceStatus, Platform};
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, TcpListener};

    const DEVICES_JSON: &str = r#"[{"id":"pixel-8","name":"Pixel 8","platform":"Android","model":null,"os_version":null,"serial":"abc","status":"Idle","screen_width":1080,"screen_height":2400,"density_dpi":null,"battery_level":0.8,"temperature_celsius":null,"connected_at":0,"last_seen":0}]"#;

    fn device(id: &str) -> DeviceInfo {
        DeviceInfo {
            id: id.to_string(),
            name: format!("device {id}"),
            platform: Platform::Android,
            model: None,
            os_version: None,
            serial: "test".into(),
            status: DeviceStatus::Idle,
            screen_width: 1080,
            screen_height: 2400,
            density_dpi: None,
            battery_level: None,
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        }
    }

    fn server(base_url: &str, name: Option<&str>) -> ServerInfo {
        ServerInfo {
            base_url: base_url.to_string(),
            name: name.map(str::to_string),
        }
    }

    fn discovered(port: u16, name: &str) -> DiscoveredServer {
        DiscoveredServer {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            name: name.into(),
            server_id: None,
        }
    }

    /// Serves one JSON response on a loopback port and returns the URL.
    fn serve_once(body: &'static str) -> String {
        serve_once_after(body, Duration::ZERO)
    }

    /// Like [`serve_once`], but the response is delayed so the caller can
    /// install its waker before the poll thread finishes.
    fn serve_once_after(body: &'static str, delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /api/sharing ") {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
                std::thread::sleep(delay);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .expect("write response");
                break;
            }
        });
        format!("http://{addr}/api/devices")
    }

    #[test]
    fn fetch_parses_the_device_list() {
        let url = serve_once(DEVICES_JSON);
        let devices = fetch(&url).expect("fetch");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "pixel-8");
        assert_eq!(devices[0].screen_width, 1080);
        assert_eq!(devices[0].status, DeviceStatus::Idle);
    }

    #[test]
    fn fetch_reports_an_unreachable_server() {
        let addr = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("addr")
        };
        let err = fetch(&format!("http://{addr}/api/devices")).expect_err("must fail");
        assert!(err.starts_with("server unreachable"), "{err}");
    }

    #[test]
    fn the_feed_delivers_a_snapshot_and_wakes_the_ui() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let url = serve_once_after(DEVICES_JSON, Duration::from_millis(100));
        let base = url.trim_end_matches("/api/devices").to_string();
        let feed = DeviceFeed::default();
        feed.start(base.clone());

        let woke = Arc::new(AtomicBool::new(false));
        let woke_waker = Arc::clone(&woke);
        feed.set_waker(Arc::new(move || woke_waker.store(true, Ordering::SeqCst)));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut snapshot = None;
        while std::time::Instant::now() < deadline {
            if let Some(s) = feed.take() {
                snapshot = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let snapshot = snapshot.expect("a snapshot arrives").expect("fetch ok");
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(
            snapshot.server_of.get("pixel-8").map(String::as_str),
            Some(base.as_str())
        );
        assert!(woke.load(Ordering::SeqCst), "the waker woke the UI");
    }

    #[test]
    fn the_server_list_starts_with_the_configured_server_and_dedupes() {
        let mut self_beacon = discovered(8080, "this-machine");
        self_beacon.host = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        self_beacon.server_id = Some("local-uuid".into());

        let servers = server_list(
            "http://127.0.0.1:8080/",
            Some("local-uuid"),
            None,
            &[
                self_beacon,
                discovered(8080, "this-machine"),
                discovered(8102, "second-machine"),
                discovered(8102, "second-machine"),
            ],
        );
        assert_eq!(
            servers.len(),
            2,
            "one entry per host:port and self-beacon skipped"
        );
        assert_eq!(servers[0].base_url, "http://127.0.0.1:8080");
        assert_eq!(
            servers[0].name.as_deref(),
            Some("this-machine"),
            "the beacon names the configured server too"
        );
        assert_eq!(servers[1].base_url, "http://127.0.0.1:8102");
        assert_eq!(servers[1].label(), "second-machine");
    }

    #[test]
    fn a_url_without_a_name_is_labelled_by_host_port() {
        assert_eq!(
            server("http://192.168.1.20:8080", None).label(),
            "192.168.1.20:8080"
        );
        assert_eq!(host_port("HTTP://Host:8080/"), "host:8080");
        assert_eq!(host_port("https://farm.example"), "farm.example");
    }

    #[test]
    fn merged_lists_keep_the_first_device_and_map_its_server() {
        let first = server("http://127.0.0.1:8080", Some("alpha"));
        let second = server("http://127.0.0.1:8102", Some("beta"));
        let snapshot = merge(
            vec![first.clone(), second.clone()],
            vec![
                (first, Ok(vec![device("shared"), device("only-a")])),
                (second, Ok(vec![device("shared"), device("only-b")])),
            ],
        )
        .expect("at least one server answered");

        let ids: Vec<&str> = snapshot.devices.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["shared", "only-a", "only-b"]);
        assert_eq!(
            snapshot.server_of.get("shared").map(String::as_str),
            Some("http://127.0.0.1:8080"),
            "the first server wins a shared id"
        );
        assert_eq!(
            snapshot.server_of.get("only-b").map(String::as_str),
            Some("http://127.0.0.1:8102"),
            "each device keeps its own server"
        );
        assert_eq!(snapshot.duplicates.len(), 1);
        assert!(
            snapshot.duplicates[0].contains("shared"),
            "{:?}",
            snapshot.duplicates
        );
        assert_eq!(snapshot.servers.len(), 2);
    }

    #[test]
    fn online_device_supersedes_stale_offline_copy_from_earlier_server() {
        let local = server("http://127.0.0.1:8080", Some("mac"));
        let remote = server("http://192.168.1.104:8080", Some("win"));
        let mut stale = device("ios-12");
        stale.status = device_farm_protocol::DeviceStatus::Offline;
        let mut live = device("ios-12");
        live.status = device_farm_protocol::DeviceStatus::Busy;

        let snapshot = merge(
            vec![local.clone(), remote.clone()],
            vec![(local, Ok(vec![stale])), (remote, Ok(vec![live]))],
        )
        .expect("merged");

        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(
            snapshot.devices[0].status,
            device_farm_protocol::DeviceStatus::Busy
        );
        assert_eq!(
            snapshot.server_of.get("ios-12").map(String::as_str),
            Some("http://192.168.1.104:8080")
        );
        assert!(snapshot.duplicates.is_empty());
    }

    #[test]
    fn a_second_server_still_reports_when_the_first_is_down() {
        let first = server("http://127.0.0.1:8080", None);
        let second = server("http://127.0.0.1:8102", Some("beta"));
        let snapshot = merge(
            vec![first.clone(), second.clone()],
            vec![
                (first, Err("server unreachable".into())),
                (second, Ok(vec![device("remote")])),
            ],
        )
        .expect("the second server answered");
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(
            snapshot.errors,
            vec!["http://127.0.0.1:8080: server unreachable"]
        );
    }

    #[test]
    fn all_servers_down_is_an_error() {
        let first = server("http://127.0.0.1:8080", None);
        let second = server("http://127.0.0.1:8102", None);
        let err = merge(
            vec![first.clone(), second.clone()],
            vec![
                (first, Err("server unreachable".into())),
                (second, Err("server unreachable".into())),
            ],
        )
        .expect_err("nothing answered");
        assert!(err.contains("8080") && err.contains("8102"), "{err}");
    }
}
