//! LAN discovery beacon: advertises this farm-server over UDP so a wall on
//! another machine can find it without configuration.
//!
//! Every [`BEACON_INTERVAL`] one small JSON datagram
//! (`{ "name": ..., "port": ..., "version": 1 }`) goes to
//! `255.255.255.255:47810` ([`DISCOVERY_PORT`]) and to the subnet-directed
//! broadcasts of this host: several networks and Wi-Fi access points drop the
//! limited broadcast between machines while delivering directed ones. A
//! server bound to a loopback address sends it to `127.0.0.1` instead: only a
//! wall on the same machine could ever connect, and some sandboxes refuse the
//! broadcast.
//!
//! Enabled by default. `FARM_DISCOVERY=0` turns it off and
//! `FARM_DISCOVERY_PORT` moves the port (the wall reads the same variable). A
//! failing socket never fails the server: the task logs once and stops.

use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::net::UdpSocket;

type HmacSha256 = Hmac<Sha256>;

/// UDP port the wall listens on for server beacons.
pub const DISCOVERY_PORT: u16 = 47810;
/// How often the beacon is sent.
pub const BEACON_INTERVAL: Duration = Duration::from_secs(3);
/// Beacon wire version; receivers ignore anything else.
pub const BEACON_VERSION: u32 = 1;

/// One server advertisement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    /// Friendly server name (hostname or `FARM_NAME`).
    pub name: String,
    /// TCP port the server's HTTP/WS API listens on.
    pub port: u16,
    /// [`BEACON_VERSION`] at send time.
    pub version: u32,
    /// Unique per-server instance id so a wall can skip its own beacon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    /// Optional hex HMAC-SHA256 tag computed with `FARM_AUTH_TOKEN` proving
    /// that this server knows the shared token before clients ever send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_tag: Option<String>,
}

impl Beacon {
    /// Advertisement for a server named `name` on `port`.
    pub fn new(name: impl Into<String>, port: u16) -> Self {
        Self {
            name: name.into(),
            port,
            version: BEACON_VERSION,
            server_id: None,
            auth_tag: None,
        }
    }

    /// Attach a unique server identity to this beacon.
    pub fn with_server_id(mut self, server_id: impl Into<String>) -> Self {
        self.server_id = Some(server_id.into());
        self
    }

    /// Stamp an HMAC-SHA256 proof using `token` without ever transmitting the
    /// token itself over UDP broadcast.
    pub fn with_auth_tag(mut self, token: &str) -> Self {
        self.auth_tag = Some(self.compute_auth_tag(token));
        self
    }

    /// Verifies `self.auth_tag` against `token` in constant time.
    pub fn verify_auth_tag(&self, token: &str) -> bool {
        let Some(tag) = self.auth_tag.as_deref() else {
            return false;
        };
        let expected = self.compute_auth_tag(token);
        tag.as_bytes().ct_eq(expected.as_bytes()).into()
    }

    fn compute_auth_tag(&self, token: &str) -> String {
        let mut mac =
            HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
        mac.update(b"ldf-beacon-v1:");
        mac.update(self.server_id.as_deref().unwrap_or("").as_bytes());
        mac.update(b":");
        mac.update(self.port.to_string().as_bytes());
        mac.update(b":");
        mac.update(self.name.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// JSON bytes of one datagram.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a beacon is always encodable")
    }

    /// Parses a datagram; `None` for garbage, an unknown version or port 0.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let beacon: Self = serde_json::from_slice(bytes).ok()?;
        (beacon.version == BEACON_VERSION && beacon.port != 0).then_some(beacon)
    }
}

/// `FARM_DISCOVERY` parsing: unset or unrecognized is enabled; an explicit off
/// value (`0`, `false`, `no`, `off`) disables the beacon.
pub fn enabled(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => true,
    }
}

fn enabled_from_env() -> bool {
    enabled(env::var("FARM_DISCOVERY").ok().as_deref())
}

/// The UDP port to advertise on: `FARM_DISCOVERY_PORT` when it parses,
/// [`DISCOVERY_PORT`] otherwise.
pub fn port_from_env() -> u16 {
    env::var("FARM_DISCOVERY_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .filter(|port| *port != 0)
        .unwrap_or(DISCOVERY_PORT)
}

/// The server's advertised name: `FARM_NAME`, then the OS hostname.
pub fn server_name() -> String {
    for key in ["FARM_NAME", "HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    if let Ok(value) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "farm-server".to_string())
}

/// Where a server bound to `bind_ip` sends its beacon: loopback for a
/// loopback bind (a remote wall could never connect anyway), broadcast
/// otherwise.
fn beacon_targets(bind_ip: IpAddr, port: u16, local: Option<Ipv4Addr>) -> Vec<SocketAddr> {
    if bind_ip.is_loopback() {
        return vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))];
    }
    broadcast_targets(port, local)
}

/// Broadcast targets for this host: the limited broadcast plus the
/// subnet-directed broadcasts derived from `local`.
///
/// The subnet mask cannot be read without extra dependencies, so the two
/// overwhelmingly common masks (/24 and /16) are both covered; a wrong guess
/// is simply ignored by the network.
fn broadcast_targets(port: u16, local: Option<Ipv4Addr>) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::from((Ipv4Addr::BROADCAST, port))];
    let Some(ip) = local else { return targets };
    let [a, b, c, _] = ip.octets();
    for addr in [Ipv4Addr::new(a, b, c, 255), Ipv4Addr::new(a, b, 255, 255)] {
        let target = SocketAddr::from((addr, port));
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

/// The host's outbound IPv4 address, learned by "connecting" a UDP socket
/// (which sends nothing) and reading back the address the OS picked.
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(1, 1, 1, 1), 53)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Spawns the beacon task for a server listening on `bind`, unless
/// `FARM_DISCOVERY` disables discovery. Never blocks the caller.
pub fn spawn(bind: SocketAddr) -> Option<tokio::task::JoinHandle<()>> {
    if !enabled_from_env() {
        return None;
    }
    let name = server_name();
    let local = (!bind.ip().is_loopback()).then(local_ipv4).flatten();
    let targets = beacon_targets(bind.ip(), port_from_env(), local);
    tracing::info!(%name, ?targets, "discovery beacon enabled");
    Some(tokio::spawn(async move {
        beacon_loop(name, bind.port(), targets).await
    }))
}

/// Spawns a hub-aware beacon task that reacts immediately when LAN sharing is
/// toggled on or off and stamps each datagram with the hub's `server_id`.
pub fn spawn_for_hub(
    bind: SocketAddr,
    hub: std::sync::Arc<crate::state::Hub>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !enabled_from_env() {
        return None;
    }
    let port = port_from_env();
    tracing::info!(
        name = %hub.server_name(),
        server_id = %hub.server_id(),
        lan_shared = hub.lan_shared(),
        "discovery beacon enabled"
    );
    Some(tokio::spawn(async move {
        beacon_loop_for_hub(bind, port, hub).await
    }))
}

async fn beacon_loop_for_hub(
    bind: SocketAddr,
    discovery_port: u16,
    hub: std::sync::Arc<crate::state::Hub>,
) {
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await {
        Ok(socket) => socket,
        Err(err) => {
            tracing::warn!(%err, "discovery beacon disabled: cannot bind a UDP socket");
            return;
        }
    };
    if let Err(err) = socket.set_broadcast(true) {
        tracing::warn!(%err, "discovery beacon disabled: cannot enable broadcast");
        return;
    }
    let mut beacon = Beacon::new(hub.server_name(), bind.port()).with_server_id(hub.server_id());
    if let Some(token) = hub.auth_token() {
        beacon = beacon.with_auth_tag(token);
    }
    let bytes = beacon.encode();
    let notify = hub.sharing_notify();
    let mut ticker = tokio::time::interval(BEACON_INTERVAL);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = notify.notified() => {}
        }
        let targets = if !bind.ip().is_loopback() && hub.lan_shared() {
            broadcast_targets(discovery_port, local_ipv4())
        } else {
            vec![SocketAddr::from((Ipv4Addr::LOCALHOST, discovery_port))]
        };
        for target in &targets {
            let _ = socket.send_to(&bytes, target).await;
        }
    }
}

async fn beacon_loop(name: String, server_port: u16, targets: Vec<SocketAddr>) {
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await {
        Ok(socket) => socket,
        Err(err) => {
            tracing::warn!(%err, "discovery beacon disabled: cannot bind a UDP socket");
            return;
        }
    };
    if let Err(err) = socket.set_broadcast(true) {
        tracing::warn!(%err, "discovery beacon disabled: cannot enable broadcast");
        return;
    }
    let bytes = Beacon::new(name, server_port).encode();
    let mut ticker = tokio::time::interval(BEACON_INTERVAL);
    loop {
        ticker.tick().await;
        let mut delivered = false;
        let mut last_error = None;
        for target in &targets {
            match socket.send_to(&bytes, target).await {
                Ok(_) => delivered = true,
                Err(err) => last_error = Some((*target, err)),
            }
        }
        if !delivered {
            if let Some((target, err)) = last_error {
                tracing::warn!(%err, %target, "discovery beacon stopped");
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_roundtrips() {
        let beacon = Beacon::new("studio-mac", 8080);
        let decoded = Beacon::decode(&beacon.encode()).expect("decodes");
        assert_eq!(decoded, beacon);
        assert_eq!(decoded.version, BEACON_VERSION);
        assert_eq!(decoded.port, 8080);
    }

    #[test]
    fn decode_rejects_bad_datagrams() {
        assert!(Beacon::decode(b"not json").is_none());
        assert!(Beacon::decode(br#"{"name":"x","port":0,"version":1}"#).is_none());
        assert!(
            Beacon::decode(br#"{"name":"x","port":8080,"version":2}"#).is_none(),
            "a newer wire version is ignored"
        );
    }

    #[test]
    fn the_enable_flag_defaults_to_on() {
        assert!(enabled(None), "unset means enabled");
        for value in ["1", "true", "yes", "on", ""] {
            assert!(enabled(Some(value)), "{value:?} stays enabled");
        }
        for value in ["0", "false", "no", "off", " OFF "] {
            assert!(!enabled(Some(value)), "{value:?} disables");
        }
    }

    #[test]
    fn loopback_servers_beacon_locally() {
        assert_eq!(
            beacon_targets(Ipv4Addr::LOCALHOST.into(), DISCOVERY_PORT, None),
            vec![SocketAddr::from((Ipv4Addr::LOCALHOST, DISCOVERY_PORT))]
        );
    }

    #[test]
    fn lan_servers_cover_limited_and_directed_broadcasts() {
        let targets = beacon_targets(
            Ipv4Addr::UNSPECIFIED.into(),
            DISCOVERY_PORT,
            Some(Ipv4Addr::new(192, 168, 1, 42)),
        );
        for expected in [
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(192, 168, 1, 255),
            Ipv4Addr::new(192, 168, 255, 255),
        ] {
            assert!(
                targets.contains(&SocketAddr::from((expected, DISCOVERY_PORT))),
                "{expected} in {targets:?}"
            );
        }
        assert_eq!(targets.len(), 3, "no duplicates");
    }

    #[tokio::test]
    async fn a_beacon_reaches_a_local_listener() {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = receiver.local_addr().unwrap().port();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let beacon = Beacon::new("test", 9000);
        sender
            .send_to(&beacon.encode(), (Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut buffer = [0u8; 256];
        let (len, _) =
            tokio::time::timeout(Duration::from_secs(2), receiver.recv_from(&mut buffer))
                .await
                .expect("a datagram arrives")
                .unwrap();
        assert_eq!(Beacon::decode(&buffer[..len]), Some(beacon));
    }

    #[test]
    fn beacon_auth_tag_proves_shared_token_and_detects_tampering() {
        let beacon = Beacon::new("studio-mac", 8080)
            .with_server_id("srv-123")
            .with_auth_tag("shared-secret");
        let decoded = Beacon::decode(&beacon.encode()).expect("decodes");
        assert!(decoded.verify_auth_tag("shared-secret"));
        assert!(!decoded.verify_auth_tag("wrong-secret"));

        let mut tampered = decoded.clone();
        tampered.port = 9999;
        assert!(!tampered.verify_auth_tag("shared-secret"));

        let untagged = Beacon::new("studio-mac", 8080).with_server_id("srv-123");
        assert!(!untagged.verify_auth_tag("shared-secret"));
    }
}
