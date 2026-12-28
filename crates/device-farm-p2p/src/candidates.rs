//! UDP candidate gathering (STUN reflexive + local interface addresses).

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket},
    time::Duration,
};

use tokio::net::UdpSocket;

use crate::stun;

const DEFAULT_STUN_PORT: u16 = 3478;
const PUBLIC_STUN_SERVERS: &[&str] = &["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
const STUN_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1_100);
const MAX_CANDIDATES: usize = 16;

/// Returns `false` when the operator explicitly disabled Direct P2P via
/// `LDF_P2P=0` / `false` / `off`.
pub fn is_p2p_enabled() -> bool {
    std::env::var("LDF_P2P").ok().is_none_or(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// Extracts the host portion from a `ws(s)://` or `http(s)://` relay URL.
pub fn relay_host(relay_url: &str) -> Option<String> {
    let trimmed = relay_url.trim();
    let rest = trimmed
        .strip_prefix("wss://")
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let authority = rest.split('/').next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    let host = host.trim();
    (!host.is_empty()).then(|| host.to_string())
}

fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "localhost"
        || lower == "::1"
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn allow_loopback_candidates(relay_url: Option<&str>) -> bool {
    if std::env::var("LDF_P2P_ALLOW_LOOPBACK")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    {
        return true;
    }
    relay_url
        .and_then(relay_host)
        .is_some_and(|host| is_loopback_host(&host))
}

/// Computes the STUN server list to query for reflexive UDP candidates.
pub fn stun_servers_for(relay_url: Option<&str>) -> Vec<String> {
    if let Ok(raw) = std::env::var("LDF_STUN_SERVERS") {
        return raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }

    // When testing against a local loopback relay, avoid external STUN network
    // probes unless explicitly configured via `LDF_STUN_SERVERS`.
    if relay_url
        .and_then(relay_host)
        .is_some_and(|host| is_loopback_host(&host))
    {
        return Vec::new();
    }

    let mut out = Vec::new();
    if let Some(host) = relay_url.and_then(relay_host) {
        if host.contains(':') {
            out.push(format!("[{host}]:{DEFAULT_STUN_PORT}"));
        } else {
            out.push(format!("{host}:{DEFAULT_STUN_PORT}"));
        }
    }
    for server in PUBLIC_STUN_SERVERS {
        if !out.iter().any(|existing| existing == server) {
            out.push((*server).to_string());
        }
    }
    out
}

/// Discovers local outbound IPv4 addresses by asking the OS routing table
/// (UDP `connect()` sends zero packets) for common public and RFC1918 routes.
fn probe_local_ipv4s() -> Vec<Ipv4Addr> {
    const ROUTE_PROBES: &[&str] = &[
        "1.1.1.1:80",
        "8.8.8.8:80",
        "192.168.0.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
    ];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for target in ROUTE_PROBES {
        let Ok(sock) = StdUdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if sock.connect(target).is_ok()
            && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
        {
            let ip = *v4.ip();
            if !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() && seen.insert(ip) {
                out.push(ip);
            }
        }
    }
    out
}

pub(crate) fn stun_only() -> bool {
    std::env::var("LDF_P2P_STUN_ONLY").as_deref() == Ok("1")
}

/// Gathers deduplicated UDP `ip:port` candidates for `socket`:
/// 1. STUN reflexive public `ip:port` (if reachable)
/// 2. Local LAN IPv4 interface addresses on `socket`'s bound port
/// 3. `127.0.0.1:<port>` when talking to a loopback relay or opted in via env
pub async fn gather_candidates(socket: &UdpSocket, relay_url: Option<&str>) -> Vec<String> {
    let Ok(local_addr) = socket.local_addr() else {
        return Vec::new();
    };
    let port = local_addr.port();

    let mut seen = HashSet::<SocketAddr>::new();
    let mut out = Vec::<String>::new();
    let mut push = |addr: SocketAddr| {
        if out.len() < MAX_CANDIDATES && seen.insert(addr) {
            out.push(addr.to_string());
        }
    };

    let stun_servers = stun_servers_for(relay_url);
    if !stun_servers.is_empty()
        && let Some(reflexive) =
            stun::query_first_stun(socket, &stun_servers, STUN_DISCOVERY_TIMEOUT).await
    {
        push(reflexive);
    }

    // Diagnostic mode: never silently take a LAN shortcut when testing the
    // path through a STUN mapping. A failed STUN lookup yields no candidates.
    if stun_only() {
        return out;
    }

    if !local_addr.ip().is_unspecified() && !local_addr.ip().is_loopback() {
        push(local_addr);
    } else {
        for ip in probe_local_ipv4s() {
            push(SocketAddr::new(IpAddr::V4(ip), port));
        }
    }

    if allow_loopback_candidates(relay_url) || local_addr.ip().is_loopback() {
        push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }

    out
}

/// Parses and sanitizes remote UDP candidates received in `ControlMsg::P2pOffer`.
pub fn parse_peer_candidates(raw: &[String], allow_loopback: bool) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw.iter().take(MAX_CANDIDATES) {
        let Ok(addr) = item.trim().parse::<SocketAddr>() else {
            continue;
        };
        if addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast() {
            continue;
        }
        if addr.ip().is_loopback() && !allow_loopback {
            continue;
        }
        if seen.insert(addr) {
            out.push(addr);
        }
    }
    out
}

/// Whether loopback peer candidates should be accepted for this relay URL.
pub fn peer_loopback_allowed(relay_url: Option<&str>) -> bool {
    allow_loopback_candidates(relay_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_relay_host_cleanly() {
        assert_eq!(
            relay_host("wss://relay.example.com:8443/ws/client").as_deref(),
            Some("relay.example.com")
        );
        assert_eq!(
            relay_host("ws://127.0.0.1:8080").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(relay_host("https://[::1]:8080/").as_deref(), Some("::1"));
    }

    #[test]
    fn filters_loopback_unless_explicitly_allowed() {
        let raw = vec![
            "127.0.0.1:5000".to_string(),
            "203.0.113.10:5000".to_string(),
            "0.0.0.0:5000".to_string(),
            "203.0.113.10:0".to_string(),
        ];
        let wan = parse_peer_candidates(&raw, false);
        assert_eq!(wan, vec!["203.0.113.10:5000".parse().unwrap()]);

        let local = parse_peer_candidates(&raw, true);
        assert_eq!(local.len(), 2);
    }
}
