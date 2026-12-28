//! Authenticated UDP hole-punching over a bound socket.
//!
//! Both Host and Guest derive the same 32-byte `auth_key` during the E2EE relay
//! handshake. Every probe/ack packet is authenticated with HMAC-SHA256 keyed by
//! `auth_key` and domain-separated by sender role (`Host` vs `Guest`) so
//! spoofing or packet reflection cannot hijack the punched path.

use std::{
    net::{SocketAddr, UdpSocket as StdUdpSocket},
    time::Duration,
};

use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::net::UdpSocket;

type HmacSha256 = Hmac<Sha256>;

const MAGIC: &[u8; 4] = b"ODP1";
const DOMAIN: &[u8] = b"opendevice-p2p-punch-v1";
const KIND_PROBE: u8 = 1;
const KIND_ACK: u8 = 2;
const ROLE_HOST: u8 = 1;
const ROLE_GUEST: u8 = 2;
const PACKET_LEN: usize = 4 + 1 + 12 + 32; // 49 bytes

const SEND_INTERVAL: Duration = Duration::from_millis(100);
const FINISH_FLUSH: Duration = Duration::from_millis(45);
pub const TIMEOUT_ERROR: &str = "UDP hole-punching timed out";

fn build_packet(auth_key: &[u8; 32], kind: u8, sender_is_host: bool) -> [u8; PACKET_LEN] {
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);

    let role = if sender_is_host {
        ROLE_HOST
    } else {
        ROLE_GUEST
    };
    let tag = compute_tag(auth_key, kind, &nonce, role);

    let mut pkt = [0u8; PACKET_LEN];
    pkt[0..4].copy_from_slice(MAGIC);
    pkt[4] = kind;
    pkt[5..17].copy_from_slice(&nonce);
    pkt[17..49].copy_from_slice(&tag);
    pkt
}

fn verify_packet(packet: &[u8], auth_key: &[u8; 32], expect_peer_is_host: bool) -> Option<u8> {
    if packet.len() != PACKET_LEN || &packet[0..4] != MAGIC {
        return None;
    }
    let kind = packet[4];
    if kind != KIND_PROBE && kind != KIND_ACK {
        return None;
    }
    let nonce = &packet[5..17];
    let received_tag = &packet[17..49];
    let expected_role = if expect_peer_is_host {
        ROLE_HOST
    } else {
        ROLE_GUEST
    };
    let expected_tag = compute_tag(auth_key, kind, nonce, expected_role);
    if expected_tag.ct_eq(received_tag).into() {
        Some(kind)
    } else {
        None
    }
}

fn compute_tag(auth_key: &[u8; 32], kind: u8, nonce: &[u8], role: u8) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts any key length");
    mac.update(DOMAIN);
    mac.update(&[kind, role]);
    mac.update(nonce);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

/// Runs authenticated bidirectional UDP hole-punching on `socket` against
/// `peer_candidates`.
///
/// On success returns the underlying `std::net::UdpSocket` (ready to be passed
/// straight into `quinn::Endpoint::new`) and the verified peer `SocketAddr`.
pub async fn punch(
    socket: UdpSocket,
    peer_candidates: &[SocketAddr],
    auth_key: &[u8; 32],
    is_host: bool,
    timeout: Duration,
) -> Result<(StdUdpSocket, SocketAddr), String> {
    if peer_candidates.is_empty() {
        return Err("no peer UDP candidates to punch".to_string());
    }

    let expect_peer_is_host = !is_host;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut tick = tokio::time::interval(SEND_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut verified_peer: Option<SocketAddr> = None;
    let mut sent = 0u64;
    let mut received = 0u64;
    let mut last_send_error = None;
    let mut recv_buf = [0u8; 256];

    let peer_addr = loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!(is_host, ?timeout, sent, received, ?verified_peer, ?last_send_error,
                    "UDP hole-punching timed out");
                return Err(TIMEOUT_ERROR.to_string());
            }
            _ = tick.tick() => {
                let kind = if verified_peer.is_some() { KIND_ACK } else { KIND_PROBE };
                let pkt = build_packet(auth_key, kind, is_host);
                for &addr in peer_candidates {
                    match socket.send_to(&pkt, addr).await {
                        Ok(_) => sent += 1,
                        Err(err) => last_send_error = Some(err.kind()),
                    }
                }
                if let Some(peer) = verified_peer
                    && !peer_candidates.contains(&peer)
                {
                    let _ = socket.send_to(&pkt, peer).await;
                }
            }
            recv = socket.recv_from(&mut recv_buf) => {
                let Ok((n, src)) = recv else {
                    continue;
                };
                received += 1;
                let Some(kind) = verify_packet(&recv_buf[..n], auth_key, expect_peer_is_host) else {
                    continue;
                };
                verified_peer = Some(src);
                // Immediately send an authenticated Ack back to the peer's
                // observed NAT-mapped source address.
                let ack = build_packet(auth_key, KIND_ACK, is_host);
                let _ = socket.send_to(&ack, src).await;
                if kind == KIND_ACK {
                    break src;
                }
            }
        }
    };

    // Brief grace window: send two redundant Acks so the peer finishes cleanly
    // even if a single UDP packet was dropped, and answer any late Probe.
    let flush_deadline = tokio::time::Instant::now() + FINISH_FLUSH;
    for _ in 0..2 {
        let ack = build_packet(auth_key, KIND_ACK, is_host);
        let _ = socket.send_to(&ack, peer_addr).await;
        let step_end =
            (tokio::time::Instant::now() + Duration::from_millis(15)).min(flush_deadline);
        while let Ok(Ok((n, src))) =
            tokio::time::timeout_at(step_end, socket.recv_from(&mut recv_buf)).await
        {
            // Both peers are flushing at the same time. Answering ACKs here
            // creates a tight ACK echo loop until the grace period expires.
            if verify_packet(&recv_buf[..n], auth_key, expect_peer_is_host) == Some(KIND_PROBE) {
                let ack = build_packet(auth_key, KIND_ACK, is_host);
                let _ = socket.send_to(&ack, src).await;
            }
        }
    }

    let std_sock = socket
        .into_std()
        .map_err(|e| format!("convert UDP socket: {e}"))?;
    std_sock
        .set_nonblocking(true)
        .map_err(|e| format!("set UDP nonblocking: {e}"))?;
    Ok((std_sock, peer_addr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_wrong_key_and_reflected_role() {
        let key = [0x42u8; 32];
        let wrong_key = [0x99u8; 32];
        let host_probe = build_packet(&key, KIND_PROBE, true);

        assert_eq!(verify_packet(&host_probe, &key, true), Some(KIND_PROBE));
        // Reflected back to Host (expecting Guest) must fail.
        assert_eq!(verify_packet(&host_probe, &key, false), None);
        // Wrong key must fail.
        assert_eq!(verify_packet(&host_probe, &wrong_key, true), None);
    }

    #[tokio::test]
    async fn loopback_authenticated_punch_succeeds_bidirectionally() {
        let auth_key = [0x5Au8; 32];
        let host_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let guest_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host_addr = host_sock.local_addr().unwrap();
        let guest_addr = guest_sock.local_addr().unwrap();

        let host_addrs = [host_addr];
        let guest_addrs = [guest_addr];

        let (host_res, guest_res) = tokio::join!(
            punch(
                host_sock,
                &guest_addrs,
                &auth_key,
                true,
                Duration::from_secs(2)
            ),
            punch(
                guest_sock,
                &host_addrs,
                &auth_key,
                false,
                Duration::from_secs(2)
            ),
        );

        let (_, seen_guest) = host_res.expect("host punch");
        let (_, seen_host) = guest_res.expect("guest punch");
        assert_eq!(seen_guest, guest_addr);
        assert_eq!(seen_host, host_addr);
    }

    #[tokio::test]
    async fn mismatched_keys_fail_punch_cleanly() {
        let host_key = [0x11u8; 32];
        let guest_key = [0x22u8; 32];
        let host_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let guest_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host_addr = host_sock.local_addr().unwrap();
        let guest_addr = guest_sock.local_addr().unwrap();

        let host_addrs = [host_addr];
        let guest_addrs = [guest_addr];

        let (host_res, guest_res) = tokio::join!(
            punch(
                host_sock,
                &guest_addrs,
                &host_key,
                true,
                Duration::from_millis(350)
            ),
            punch(
                guest_sock,
                &host_addrs,
                &guest_key,
                false,
                Duration::from_millis(350)
            ),
        );

        assert!(host_res.is_err());
        assert!(guest_res.is_err());
    }
}
