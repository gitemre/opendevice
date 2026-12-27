//! Minimal pure-Rust RFC 5389 STUN Binding client and UDP responder.
//!
//! Used by both Host and Guest to discover their NAT-mapped reflexive UDP
//! `ip:port` on the exact socket they will punch, and by `farm-relay` when
//! run with `--stun-bind` so self-hosted deployments have zero external STUN
//! dependencies.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use rand::RngCore;
use tokio::{net::UdpSocket, task::JoinHandle};

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const HEADER_LEN: usize = 20;

/// Encodes a 20-byte RFC 5389 STUN Binding Request with the given 12-byte
/// transaction ID.
pub fn encode_binding_request(tx_id: &[u8; 12]) -> [u8; HEADER_LEN] {
    let mut buf = [0u8; HEADER_LEN];
    buf[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    buf[2..4].copy_from_slice(&0u16.to_be_bytes());
    buf[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    buf[8..20].copy_from_slice(tx_id);
    buf
}

/// Validates an incoming RFC 5389 STUN Binding Request and returns its 12-byte
/// transaction ID.
pub fn decode_binding_request(packet: &[u8]) -> Option<[u8; 12]> {
    if packet.len() < HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_REQUEST || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&packet[8..20]);
    Some(tx_id)
}

/// Encodes an RFC 5389 STUN Binding Success Response with `XOR-MAPPED-ADDRESS`.
pub fn encode_binding_response(tx_id: &[u8; 12], peer: SocketAddr) -> Vec<u8> {
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let xport = peer.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);

    let mut attr_val = Vec::with_capacity(20);
    attr_val.push(0); // reserved
    match peer.ip() {
        IpAddr::V4(v4) => {
            attr_val.push(0x01); // IPv4 family
            attr_val.extend_from_slice(&xport.to_be_bytes());
            let octets = v4.octets();
            for i in 0..4 {
                attr_val.push(octets[i] ^ cookie_bytes[i]);
            }
        }
        IpAddr::V6(v6) => {
            attr_val.push(0x02); // IPv6 family
            attr_val.extend_from_slice(&xport.to_be_bytes());
            let octets = v6.octets();
            let mut mask = [0u8; 16];
            mask[0..4].copy_from_slice(&cookie_bytes);
            mask[4..16].copy_from_slice(tx_id);
            for i in 0..16 {
                attr_val.push(octets[i] ^ mask[i]);
            }
        }
    }

    let attr_len = attr_val.len() as u16;
    let body_len = 4u16 + attr_len;
    let mut out = Vec::with_capacity(HEADER_LEN + body_len as usize);
    out.extend_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
    out.extend_from_slice(&body_len.to_be_bytes());
    out.extend_from_slice(&cookie_bytes);
    out.extend_from_slice(tx_id);
    out.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    out.extend_from_slice(&attr_len.to_be_bytes());
    out.extend_from_slice(&attr_val);
    out
}

/// Decodes a STUN Binding Success Response matching `expected_tx_id`, preferring
/// `XOR-MAPPED-ADDRESS` and falling back to `MAPPED-ADDRESS`.
pub fn decode_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if packet.len() < HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let body_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_RESPONSE
        || cookie != STUN_MAGIC_COOKIE
        || &packet[8..20] != expected_tx_id
        || packet.len() < HEADER_LEN + body_len
    {
        return None;
    }

    let mut offset = HEADER_LEN;
    let end = HEADER_LEN + body_len;
    let mut fallback_mapped = None;
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        offset += 4;
        if offset + attr_len > end {
            break;
        }
        let val = &packet[offset..offset + attr_len];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS {
            if let Some(addr) = parse_addr_attr(val, Some((&cookie_bytes, expected_tx_id))) {
                return Some(addr);
            }
        } else if attr_type == ATTR_MAPPED_ADDRESS && fallback_mapped.is_none() {
            fallback_mapped = parse_addr_attr(val, None);
        }
        // RFC 5389 attributes are padded to 4-byte boundaries.
        let padded = (attr_len + 3) & !3;
        offset = offset.saturating_add(padded);
    }

    fallback_mapped
}

fn parse_addr_attr(val: &[u8], xor: Option<(&[u8; 4], &[u8; 12])>) -> Option<SocketAddr> {
    if val.len() < 4 {
        return None;
    }
    let family = val[1];
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let port = match xor {
        Some(_) => raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16),
        None => raw_port,
    };
    match family {
        0x01 if val.len() >= 8 => {
            let mut octets = [val[4], val[5], val[6], val[7]];
            if let Some((cookie, _)) = xor {
                for i in 0..4 {
                    octets[i] ^= cookie[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
        }
        0x02 if val.len() >= 20 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&val[4..20]);
            if let Some((cookie, tx_id)) = xor {
                for i in 0..4 {
                    octets[i] ^= cookie[i];
                }
                for i in 0..12 {
                    octets[4 + i] ^= tx_id[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

/// Sends a STUN Binding Request on `socket` (preserving the NAT port mapping of
/// `socket`) and returns the server-observed reflexive `SocketAddr`.
pub async fn query_stun_on_socket(
    socket: &UdpSocket,
    server: SocketAddr,
    timeout: Duration,
) -> Option<SocketAddr> {
    let mut tx_id = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut tx_id);
    let req = encode_binding_request(&tx_id);

    let deadline = tokio::time::Instant::now() + timeout;
    let mut recv_buf = [0u8; 512];
    for attempt in 0..2 {
        if socket.send_to(&req, server).await.is_err() {
            return None;
        }
        let step_deadline = if attempt == 0 {
            (tokio::time::Instant::now() + timeout / 2).min(deadline)
        } else {
            deadline
        };
        while let Ok(Ok((n, _from))) =
            tokio::time::timeout_at(step_deadline, socket.recv_from(&mut recv_buf)).await
        {
            if let Some(mapped) = decode_binding_response(&recv_buf[..n], &tx_id) {
                return Some(mapped);
            }
        }
    }
    None
}

/// Queries the given `host:port` STUN servers in order on `socket` and returns
/// the first reflexive address learned within `total_timeout`.
pub async fn query_first_stun(
    socket: &UdpSocket,
    servers: &[String],
    total_timeout: Duration,
) -> Option<SocketAddr> {
    let deadline = tokio::time::Instant::now() + total_timeout;
    let is_v4_socket = socket.local_addr().ok().is_some_and(|a| a.is_ipv4());

    for entry in servers {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining < Duration::from_millis(80) {
            break;
        }
        let Ok(Ok(addrs)) = tokio::time::timeout(
            remaining.min(Duration::from_millis(400)),
            tokio::net::lookup_host(entry.as_str()),
        )
        .await
        else {
            continue;
        };
        let Some(server_addr) = addrs.into_iter().find(|a| a.is_ipv4() == is_v4_socket) else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining < Duration::from_millis(80) {
            break;
        }
        if let Some(mapped) = query_stun_on_socket(
            socket,
            server_addr,
            remaining.min(Duration::from_millis(600)),
        )
        .await
        {
            return Some(mapped);
        }
    }
    None
}

/// Spawns a lightweight, stateless RFC 5389 STUN Binding UDP responder.
///
/// Designed to run alongside `farm-relay` (`--stun-bind 0.0.0.0:3478`). Every
/// response is a fixed 32-byte (IPv4) or 44-byte (IPv6) packet, so it cannot
/// be abused for UDP amplification.
pub async fn spawn_stun_server(bind: SocketAddr) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
    let socket = UdpSocket::bind(bind).await?;
    let local = socket.local_addr()?;
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, peer)) = socket.recv_from(&mut buf).await else {
                continue;
            };
            if let Some(tx_id) = decode_binding_request(&buf[..n]) {
                let resp = encode_binding_response(&tx_id, peer);
                let _ = socket.send_to(&resp, peer).await;
            }
        }
    });
    Ok((local, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_roundtrip_ipv4_and_ipv6() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = encode_binding_request(&tx_id);
        assert_eq!(decode_binding_request(&req), Some(tx_id));

        let v4: SocketAddr = "203.0.113.42:51820".parse().unwrap();
        let resp_v4 = encode_binding_response(&tx_id, v4);
        assert_eq!(decode_binding_response(&resp_v4, &tx_id), Some(v4));

        // Mismatched transaction ID must be rejected.
        let bad_tx = [9u8; 12];
        assert_eq!(decode_binding_response(&resp_v4, &bad_tx), None);

        let v6: SocketAddr = "[2001:db8::42]:4433".parse().unwrap();
        let resp_v6 = encode_binding_response(&tx_id, v6);
        assert_eq!(decode_binding_response(&resp_v6, &tx_id), Some(v6));
    }

    #[tokio::test]
    async fn loopback_stun_server_returns_client_socket_addr() {
        let (stun_addr, task) = spawn_stun_server("127.0.0.1:0".parse().unwrap())
            .await
            .expect("spawn stun");
        let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        let expected = client.local_addr().expect("client local addr");

        let observed = query_stun_on_socket(&client, stun_addr, Duration::from_secs(2))
            .await
            .expect("stun response");
        assert_eq!(observed, expected);

        task.abort();
    }
}
