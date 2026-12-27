//! LAN server discovery: listens for farm-server beacons on UDP 47810.
//!
//! farm-server sends a small JSON datagram every 3 s
//! (`{ "name": ..., "port": ..., "version": 1 }`), broadcast on a LAN and
//! unicast to loopback when it is bound locally. This module keeps one entry
//! per `host:port` with a last-seen time and hands the live ones to the device
//! poll, which merges their `/api/devices` lists. A server that stops
//! beaconing expires after [`SERVER_TTL`]; the wall's configured server is
//! polled even without discovery.
//!
//! The listener is a plain worker thread with a read timeout, like the other
//! network workers: the UI thread only reads the shared table.
//! `FARM_DISCOVERY=0` disables it and `FARM_DISCOVERY_PORT` moves the port.

use std::{
    collections::HashMap,
    env,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Deserialize;

/// UDP port the listener binds.
pub const DISCOVERY_PORT: u16 = 47810;
/// A server not heard from for this long is dropped.
pub const SERVER_TTL: Duration = Duration::from_secs(15);
/// Beacon wire version this wall understands.
const BEACON_VERSION: u32 = 1;
/// Hard cap on tracked discovered LAN servers to prevent UDP beacon flooding.
const MAX_DISCOVERED_SERVERS: usize = 64;
/// Read timeout so the listener thread can notice a closed socket.
const RECV_TIMEOUT: Duration = Duration::from_millis(500);

/// The fields of a server beacon this wall uses.
#[derive(Debug, Clone, Deserialize)]
struct Beacon {
    name: String,
    port: u16,
    version: u32,
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    auth_tag: Option<String>,
}

/// Parses one datagram; `None` for garbage, an unknown version or port 0.
fn decode_beacon(bytes: &[u8]) -> Option<Beacon> {
    let beacon: Beacon = serde_json::from_slice(bytes).ok()?;
    (beacon.version == BEACON_VERSION && beacon.port != 0).then_some(beacon)
}

/// One farm server heard through discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredServer {
    pub host: IpAddr,
    pub port: u16,
    pub name: String,
    pub server_id: Option<String>,
}

impl DiscoveredServer {
    /// The HTTP base URL the device poll and preview connections use.
    pub fn base_url(&self) -> String {
        match self.host {
            IpAddr::V4(ip) => format!("http://{ip}:{}", self.port),
            IpAddr::V6(ip) => format!("http://[{ip}]:{}", self.port),
        }
    }

    /// Dedupe key: one entry per host:port.
    fn key(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Servers heard from recently, each with its last-seen time.
struct ServerTable {
    ttl: Duration,
    servers: HashMap<String, (DiscoveredServer, Instant)>,
}

impl ServerTable {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            servers: HashMap::new(),
        }
    }

    /// Records one beacon; a repeated host:port refreshes it and takes the
    /// newest name. When `required_token` is `Some`, beacons without a valid
    /// HMAC-SHA256 `auth_tag` are ignored so rogue LAN broadcasters cannot
    /// inject spoofed servers or harvest the bearer token.
    fn record(
        &mut self,
        from: SocketAddr,
        beacon: Beacon,
        now: Instant,
        required_token: Option<&str>,
    ) -> Option<String> {
        if from.ip().is_unspecified() {
            return None;
        }
        if let Some(token) = required_token
            && !crate::auth::verify_beacon_hmac(
                &beacon.name,
                beacon.port,
                beacon.server_id.as_deref(),
                beacon.auth_tag.as_deref(),
                token,
            )
        {
            return None;
        }
        let fallback = format!("{}:{}", from.ip(), beacon.port);
        let name = beacon.name.trim();
        let server = DiscoveredServer {
            host: from.ip(),
            port: beacon.port,
            name: if name.is_empty() {
                fallback
            } else {
                name.to_string()
            },
            server_id: beacon.server_id,
        };
        let key = server.key();
        if !self.servers.contains_key(&key) && self.servers.len() >= MAX_DISCOVERED_SERVERS {
            self.servers
                .retain(|_, (_, seen)| now.duration_since(*seen) <= self.ttl);
            if self.servers.len() >= MAX_DISCOVERED_SERVERS {
                return None;
            }
        }
        let base_url = server.base_url();
        self.servers.insert(key, (server, now));
        Some(base_url)
    }

    /// Live servers, expired entries dropped, sorted for a stable poll order.
    fn live(&mut self, now: Instant) -> Vec<DiscoveredServer> {
        self.servers
            .retain(|_, (_, seen)| now.duration_since(*seen) <= self.ttl);
        let mut live: Vec<DiscoveredServer> = self
            .servers
            .values()
            .map(|(server, _)| server.clone())
            .collect();
        live.sort_by_key(DiscoveredServer::key);
        live
    }
}

impl Default for ServerTable {
    fn default() -> Self {
        Self::new(SERVER_TTL)
    }
}

/// Shared handle to the discovery listener's server table.
#[derive(Clone, Default)]
pub struct Discovery {
    inner: Arc<Mutex<ServerTable>>,
    started: Arc<AtomicBool>,
}

impl Discovery {
    /// Starts the listener thread on `port`. Safe to call more than once
    /// (later calls do nothing); a bind failure only disables discovery.
    pub fn start(&self, port: u16) {
        if !enabled(env::var("FARM_DISCOVERY").ok().as_deref()) {
            return;
        }
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("farm-wall-discovery".into())
            .spawn(move || listen(port, inner))
            .expect("spawn the discovery thread");
    }

    /// Servers heard from within [`SERVER_TTL`].
    pub fn servers(&self) -> Vec<DiscoveredServer> {
        self.inner
            .lock()
            .expect("discovery lock")
            .live(Instant::now())
    }
}

fn listen(port: u16, inner: Arc<Mutex<ServerTable>>) {
    let socket = match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(socket) => socket,
        Err(err) => {
            eprintln!("farm-wall: discovery listener on udp/{port} unavailable: {err}");
            return;
        }
    };
    let _ = socket.set_read_timeout(Some(RECV_TIMEOUT));
    let mut buffer = [0u8; 1024];
    loop {
        match socket.recv_from(&mut buffer) {
            Ok((len, from)) => {
                if let Some(beacon) = decode_beacon(&buffer[..len]) {
                    let required_token = crate::auth::shared_auth_token();
                    let recorded = inner.lock().expect("discovery lock").record(
                        from,
                        beacon,
                        Instant::now(),
                        required_token.as_deref(),
                    );
                    if let Some(base_url) = recorded
                        && required_token.is_some()
                    {
                        crate::auth::mark_verified_server(&base_url);
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => {
                eprintln!("farm-wall: discovery listener stopped: {err}");
                return;
            }
        }
    }
}

/// `FARM_DISCOVERY` parsing, matching farm-server: unset or unrecognized is
/// enabled; `0`, `false`, `no` and `off` disable discovery.
fn enabled(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => true,
    }
}

/// The UDP port to listen on: `FARM_DISCOVERY_PORT` when it parses,
/// [`DISCOVERY_PORT`] otherwise.
pub fn port_from_env() -> u16 {
    env::var("FARM_DISCOVERY_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .filter(|port| *port != 0)
        .unwrap_or(DISCOVERY_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn from() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 51000))
    }

    fn beacon(name: &str, port: u16) -> Beacon {
        Beacon {
            name: name.into(),
            port,
            version: BEACON_VERSION,
            server_id: None,
            auth_tag: None,
        }
    }

    #[test]
    fn beacons_roundtrip_and_reject_bad_datagrams() {
        let datagram = br#"{"name":"studio","port":8080,"version":1}"#;
        let decoded = decode_beacon(datagram).expect("decodes");
        assert_eq!(decoded.name, "studio");
        assert_eq!(decoded.port, 8080);

        assert!(decode_beacon(b"nope").is_none());
        assert!(
            decode_beacon(br#"{"name":"studio","port":8080,"version":9}"#).is_none(),
            "a newer version is ignored"
        );
        assert!(
            decode_beacon(br#"{"name":"studio","port":0,"version":1}"#).is_none(),
            "port 0 is not a server"
        );
    }

    #[test]
    fn servers_dedupe_by_host_port_and_take_the_newest_name() {
        let mut table = ServerTable::default();
        let at = Instant::now();
        table.record(from(), beacon("old-name", 8080), at, None);
        table.record(from(), beacon("new-name", 8080), at, None);
        let live = table.live(at);
        assert_eq!(live.len(), 1, "one entry per host:port");
        assert_eq!(live[0].name, "new-name");
        assert_eq!(live[0].base_url(), "http://192.168.1.20:8080");

        // A second server on another port is its own entry.
        table.record(from(), beacon("other", 8102), at, None);
        assert_eq!(table.live(at).len(), 2);
    }

    #[test]
    fn servers_expire_after_the_ttl() {
        let mut table = ServerTable::default();
        let at = Instant::now();
        table.record(from(), beacon("studio", 8080), at, None);
        assert_eq!(
            table.live(at + SERVER_TTL - Duration::from_millis(1)).len(),
            1
        );
        assert!(
            table
                .live(at + SERVER_TTL + Duration::from_millis(1))
                .is_empty()
        );

        // A repeated beacon refreshes the entry past its old expiry.
        table.record(
            from(),
            beacon("studio", 8080),
            at + Duration::from_secs(10),
            None,
        );
        assert_eq!(table.live(at + Duration::from_secs(20)).len(), 1);
    }

    #[test]
    fn an_empty_name_falls_back_to_host_port() {
        let mut table = ServerTable::default();
        let at = Instant::now();
        table.record(from(), beacon("  ", 8080), at, None);
        assert_eq!(table.live(at)[0].name, "192.168.1.20:8080");
    }

    #[test]
    fn server_table_caps_entries_and_enforces_beacon_auth_tag() {
        let mut table = ServerTable::default();
        let at = Instant::now();
        // Unauthenticated beacon rejected when token is required.
        assert!(
            table
                .record(from(), beacon("rogue", 8080), at, Some("team-secret"))
                .is_none()
        );
        assert!(table.live(at).is_empty());

        // Table caps total discovered entries at MAX_DISCOVERED_SERVERS.
        for i in 0..(MAX_DISCOVERED_SERVERS + 10) {
            let src = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 50000));
            table.record(src, beacon(&format!("srv-{i}"), 8000 + i as u16), at, None);
        }
        assert_eq!(table.live(at).len(), MAX_DISCOVERED_SERVERS);
    }

    #[test]
    fn the_enable_flag_defaults_to_on() {
        assert!(enabled(None));
        assert!(enabled(Some("1")));
        for value in ["0", "false", "no", "off"] {
            assert!(!enabled(Some(value)), "{value}");
        }
    }
}
