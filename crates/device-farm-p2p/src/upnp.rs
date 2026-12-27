//! Best-effort UPnP IGD UDP port forwarding for zero-server Direct P2P.
//!
//! When the Host's home/office router supports UPnP IGD, temporarily mapping
//! the ephemeral QUIC UDP port lets even Guests behind strict Symmetric NAT
//! (e.g. 4G/5G cellular or corporate firewalls) connect directly without any
//! relay server.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use igd_next::{
    PortMappingProtocol, SearchOptions,
    aio::{Gateway, tokio as igd_tokio},
};

const UPNP_SEARCH_TIMEOUT: Duration = Duration::from_millis(900);
const UPNP_OP_TIMEOUT: Duration = Duration::from_millis(1_200);
const UPNP_LEASE_SECS: u32 = 300;
const UPNP_DESC: &str = "OpenDevice P2P";

/// Returns `false` when the user opted out of automatic router UPnP port
/// forwarding via `LDF_UPNP=0` / `false` / `off` / `no`.
pub fn is_upnp_enabled() -> bool {
    match std::env::var("LDF_UPNP") {
        Ok(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// Active temporary UPnP UDP port mapping on the LAN router.
///
/// Dropping this handle schedules a best-effort asynchronous `remove_port` on
/// the active Tokio runtime if [`Self::release`] was not awaited explicitly.
pub struct UpnpLease {
    gateway: Option<Gateway<igd_tokio::Tokio>>,
    external_addr: SocketAddr,
}

impl UpnpLease {
    /// External `public_ip:mapped_port` reachable from the internet.
    pub fn external_addr(&self) -> SocketAddr {
        self.external_addr
    }

    /// Best-effort cleanup of the temporary router mapping.
    pub async fn release(mut self) {
        if let Some(gateway) = self.gateway.take() {
            let port = self.external_addr.port();
            let _ = tokio::time::timeout(
                UPNP_OP_TIMEOUT,
                gateway.remove_port(PortMappingProtocol::UDP, port),
            )
            .await;
        }
    }
}

impl Drop for UpnpLease {
    fn drop(&mut self) {
        if let Some(gateway) = self.gateway.take() {
            let port = self.external_addr.port();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::time::timeout(
                        UPNP_OP_TIMEOUT,
                        gateway.remove_port(PortMappingProtocol::UDP, port),
                    )
                    .await;
                });
            }
        }
    }
}

/// Attempts to map `local_ip:local_port` (UDP) on the local UPnP IGD router.
///
/// Strictly best-effort: bounded to ~1.2 seconds total and returns `None` when
/// no UPnP gateway is present or UPnP is disabled on the router.
pub async fn try_map_udp(local_ip: Ipv4Addr, local_port: u16) -> Option<UpnpLease> {
    if local_port == 0 || local_ip.is_loopback() || local_ip.is_unspecified() {
        return None;
    }
    let mut opts = SearchOptions::default();
    opts.timeout = Some(UPNP_SEARCH_TIMEOUT);
    let gateway = tokio::time::timeout(UPNP_OP_TIMEOUT, igd_tokio::search_gateway(opts))
        .await
        .ok()?
        .ok()?;
    let external_ip = tokio::time::timeout(UPNP_OP_TIMEOUT, gateway.get_external_ip())
        .await
        .ok()?
        .ok()?;
    if external_ip.is_loopback() || external_ip.is_unspecified() {
        return None;
    }
    let local_addr = SocketAddr::V4(SocketAddrV4::new(local_ip, local_port));
    // Prefer matching external_port == local_port first (friendlier for cone NAT),
    // falling back to any free external port.
    let mapped_port = match tokio::time::timeout(
        UPNP_OP_TIMEOUT,
        gateway.add_port(
            PortMappingProtocol::UDP,
            local_port,
            local_addr,
            UPNP_LEASE_SECS,
            UPNP_DESC,
        ),
    )
    .await
    {
        Ok(Ok(())) => local_port,
        _ => tokio::time::timeout(
            UPNP_OP_TIMEOUT,
            gateway.add_any_port(
                PortMappingProtocol::UDP,
                local_addr,
                UPNP_LEASE_SECS,
                UPNP_DESC,
            ),
        )
        .await
        .ok()?
        .ok()?,
    };

    let external_addr = SocketAddr::new(external_ip, mapped_port);
    tracing::debug!(%local_addr, %external_addr, "UPnP UDP port mapped for Direct P2P");
    Some(UpnpLease {
        gateway: Some(gateway),
        external_addr,
    })
}

/// Picks the first non-loopback LAN IPv4 from `candidates` (if any) for UPnP.
pub(crate) fn first_lan_ipv4(candidates: &[String]) -> Option<Ipv4Addr> {
    for c in candidates {
        let Ok(addr) = c.parse::<SocketAddr>() else {
            continue;
        };
        if let IpAddr::V4(v4) = addr.ip()
            && v4.is_private()
        {
            return Some(v4);
        }
    }
    None
}
