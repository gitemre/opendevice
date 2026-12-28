//! Direct P2P transport for OpenDevice (STUN + authenticated UDP hole-punching
//! + certificate-pinned QUIC direct streams).
//!
//! Designed for Make-Before-Break seamless upgrade underneath an already-active
//! E2EE `farm-relay` session:
//! 1. Both Host and Guest call [`P2pSession::prepare`] after E2EE handshake.
//! 2. Both sides exchange `ControlMsg::P2pOffer { candidates, cert_sha256 }`
//!    inside the encrypted relay channel.
//! 3. Host calls [`P2pSession::upgrade_as_host`] and Guest calls
//!    [`P2pSession::upgrade_as_guest`] in background tasks.
//! 4. If hole-punching + pinned QUIC succeeds, media and control upgrade to
//!    [`P2pLink`] with zero relay hop. If NAT blocks UDP or P2P later drops,
//!    both sides stay on / fall back to the open E2EE relay WebSocket.

pub mod candidates;
pub mod dht;
pub mod punch;
pub mod stun;
pub mod transport;
pub mod upnp;

use std::time::Duration;

use tokio::net::UdpSocket;

pub use candidates::is_p2p_enabled;
pub use dht::{
    DhtNode, GuestAnswer, HostOffer, SERVERLESS_P2P_URL, derive_session_verification_code,
    derive_verification_code, is_serverless_p2p_url,
};
pub use stun::spawn_stun_server;
pub use transport::P2pLink;

const DEFAULT_PUNCH_TIMEOUT: Duration = Duration::from_secs(3);
/// Generous hole-punching window for zero-server WAN connections where DHT
/// answer pickup can lag slightly between peers.
pub const SERVERLESS_PUNCH_TIMEOUT: Duration = Duration::from_secs(12);
/// Maximum time the Host has to accept or reject the incoming request.
pub const SERVERLESS_APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Prepared local UDP socket + candidates + ephemeral mTLS cert waiting for
/// the peer's `ControlMsg::P2pOffer` (or serverless DHT exchange).
pub struct P2pSession {
    socket: UdpSocket,
    relay_url: Option<String>,
    candidates: Vec<String>,
    cert: transport::EphemeralCert,
    cert_sha256: String,
    is_host: bool,
    upnp_lease: Option<upnp::UpnpLease>,
}

impl P2pSession {
    /// Binds an ephemeral local UDP socket, discovers STUN + local candidates,
    /// and generates a fresh ephemeral TLS 1.3 certificate for mutual TLS.
    pub async fn prepare(relay_url: Option<&str>, is_host: bool) -> Result<Self, String> {
        let socket = UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| format!("bind P2P UDP socket: {e}"))?;
        let candidates = candidates::gather_candidates(&socket, relay_url).await;
        let cert = transport::EphemeralCert::generate()?;
        let cert_sha256 = cert.fingerprint_hex();
        Ok(Self {
            socket,
            relay_url: relay_url.map(ToOwned::to_owned),
            candidates,
            cert,
            cert_sha256,
            is_host,
            upnp_lease: None,
        })
    }

    /// Prepares a zero-server P2P session with STUN + local LAN discovery plus
    /// best-effort UPnP IGD port forwarding on the Host side only (disabled via
    /// `LDF_UPNP=0`), so even Guests behind strict Symmetric NAT can reach the
    /// Host directly without unnecessarily exposing a Guest port.
    pub async fn prepare_serverless(is_host: bool) -> Result<Self, String> {
        let mut session = Self::prepare(None, is_host).await?;
        if is_host
            && !candidates::stun_only()
            && upnp::is_upnp_enabled()
            && let Ok(local_addr) = session.socket.local_addr()
            && let Some(lan_ip) = upnp::first_lan_ipv4(&session.candidates)
            && let Some(lease) = upnp::try_map_udp(lan_ip, local_addr.port()).await
        {
            let ext = lease.external_addr().to_string();
            if !session.candidates.iter().any(|c| c == &ext) {
                session.candidates.insert(0, ext);
            }
            session.upnp_lease = Some(lease);
        }
        Ok(session)
    }

    /// Refresh the STUN mapping on the offer socket until approval or cancellation.
    /// This future runs only before punching, never alongside QUIC.
    pub async fn keep_mapping_alive(&self) -> ! {
        let servers = candidates::stun_servers_for(self.relay_url.as_deref());
        loop {
            tokio::time::sleep(Duration::from_secs(12)).await;
            if let Some(mapped) =
                stun::query_first_stun(&self.socket, &servers, Duration::from_millis(1100)).await
                && !self.candidates.contains(&mapped.to_string())
            {
                tracing::warn!(%mapped, "UDP mapping changed since publishing the offer");
            }
        }
    }

    /// UDP `ip:port` candidates to advertise in `ControlMsg::P2pOffer` or DHT.
    pub fn candidates(&self) -> &[String] {
        &self.candidates
    }

    /// This peer's 64-hex-char SHA-256 ephemeral TLS 1.3 cert fingerprint.
    pub fn cert_sha256(&self) -> &str {
        &self.cert_sha256
    }

    /// Runs authenticated UDP hole-punching and accepts the Guest's QUIC
    /// connection on the punched UDP socket, pinning `guest_cert_sha256` (mTLS).
    pub async fn upgrade_as_host(
        self,
        peer_candidates: &[String],
        guest_cert_sha256: &str,
        auth_key: [u8; 32],
    ) -> Result<P2pLink, String> {
        self.upgrade_as_host_with_timeout(
            peer_candidates,
            guest_cert_sha256,
            auth_key,
            DEFAULT_PUNCH_TIMEOUT,
        )
        .await
    }

    /// Like [`Self::upgrade_as_host`] with an explicit hole-punching timeout.
    pub async fn upgrade_as_host_with_timeout(
        self,
        peer_candidates: &[String],
        guest_cert_sha256: &str,
        auth_key: [u8; 32],
        timeout: Duration,
    ) -> Result<P2pLink, String> {
        if !self.is_host {
            return Err("P2pSession was not prepared as host".to_string());
        }
        let allow_loopback = candidates::peer_loopback_allowed(self.relay_url.as_deref());
        let addrs = candidates::parse_peer_candidates(peer_candidates, allow_loopback);
        let (std_sock, peer_addr) =
            punch::punch(self.socket, &addrs, &auth_key, true, timeout).await
                .inspect_err(|error| tracing::warn!(host = true, local = ?self.candidates, attempted = ?addrs,
                    upnp = self.upnp_lease.is_some(), ?timeout, %error, "Direct P2P UDP negotiation failed"))?;
        transport::accept_host(
            std_sock,
            peer_addr,
            self.cert,
            guest_cert_sha256,
            self.upnp_lease,
        )
        .await.inspect_err(|error| tracing::warn!(host = true, %peer_addr, attempted = ?addrs, %error, "Direct P2P QUIC connection failed"))
    }

    /// Runs authenticated UDP hole-punching and dials the Host's QUIC server on
    /// the punched UDP socket, pinning `host_cert_sha256` and authenticating
    /// with this Guest's ephemeral mTLS certificate.
    pub async fn upgrade_as_guest(
        self,
        peer_candidates: &[String],
        host_cert_sha256: &str,
        auth_key: [u8; 32],
    ) -> Result<P2pLink, String> {
        self.upgrade_as_guest_with_timeout(
            peer_candidates,
            host_cert_sha256,
            auth_key,
            DEFAULT_PUNCH_TIMEOUT,
        )
        .await
    }

    /// Like [`Self::upgrade_as_guest`] with an explicit hole-punching timeout.
    pub async fn upgrade_as_guest_with_timeout(
        self,
        peer_candidates: &[String],
        host_cert_sha256: &str,
        auth_key: [u8; 32],
        timeout: Duration,
    ) -> Result<P2pLink, String> {
        let allow_loopback = candidates::peer_loopback_allowed(self.relay_url.as_deref());
        let addrs = candidates::parse_peer_candidates(peer_candidates, allow_loopback);
        let (std_sock, peer_addr) =
            punch::punch(self.socket, &addrs, &auth_key, false, timeout).await
                .inspect_err(|error| tracing::warn!(host = false, local = ?self.candidates, attempted = ?addrs,
                    upnp = self.upnp_lease.is_some(), ?timeout, %error, "Direct P2P UDP negotiation failed"))?;
        transport::connect_guest(
            std_sock,
            peer_addr,
            &self.cert,
            host_cert_sha256,
            self.upnp_lease,
        )
        .await.inspect_err(|error| tracing::warn!(host = false, %peer_addr, attempted = ?addrs, %error, "Direct P2P QUIC connection failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::{Frame, InputKind, frame::VideoNal};

    #[tokio::test]
    async fn full_loopback_p2p_upgrade_transfers_video_and_input() {
        let auth_key = [0xABu8; 32];
        let relay = Some("ws://127.0.0.1:8080");

        let host_session = P2pSession::prepare(relay, true)
            .await
            .expect("prepare host");
        let guest_session = P2pSession::prepare(relay, false)
            .await
            .expect("prepare guest");

        let host_candidates = host_session.candidates().to_vec();
        let host_cert_sha256 = host_session.cert_sha256().to_string();
        let guest_candidates = guest_session.candidates().to_vec();
        let guest_cert_sha256 = guest_session.cert_sha256().to_string();

        assert!(!host_candidates.is_empty());
        assert!(!guest_candidates.is_empty());
        assert_eq!(host_cert_sha256.len(), 64);
        assert_eq!(guest_cert_sha256.len(), 64);
        assert_ne!(host_cert_sha256, guest_cert_sha256);

        let (host_res, guest_res) = tokio::join!(
            host_session.upgrade_as_host(&guest_candidates, &guest_cert_sha256, auth_key),
            guest_session.upgrade_as_guest(&host_candidates, &host_cert_sha256, auth_key),
        );

        let mut host_link = host_res.expect("host P2P upgrade");
        let mut guest_link = guest_res.expect("guest P2P upgrade");

        // Host sends a keyframe VideoNal over the dedicated media stream.
        let video = Frame::VideoNal(VideoNal {
            pts_us: 42_000,
            is_keyframe: true,
            data: vec![0, 0, 0, 1, 0x65, 9, 8, 7, 6],
        });
        host_link.send_media(&video).await.expect("host send video");

        let got_video = tokio::time::timeout(Duration::from_secs(2), guest_link.recv())
            .await
            .expect("video timeout")
            .expect("video frame");
        assert_eq!(got_video.encode(), video.encode());

        // Guest sends a touch tap over the dedicated control stream.
        let tap = Frame::input(0.25, 0.75, InputKind::Tap);
        guest_link.send_control(&tap).await.expect("guest send tap");

        let got_tap = tokio::time::timeout(Duration::from_secs(2), host_link.recv())
            .await
            .expect("host recv timeout")
            .expect("host frame");
        assert!(matches!(got_tap, Frame::InputEvent(ev) if ev.kind == InputKind::Tap));

        host_link.close();
        guest_link.close();
    }

    #[tokio::test]
    async fn pinned_cert_mismatch_is_rejected() {
        let auth_key = [0xCDu8; 32];
        let relay = Some("ws://127.0.0.1:8080");

        let host_session = P2pSession::prepare(relay, true)
            .await
            .expect("prepare host");
        let guest_session = P2pSession::prepare(relay, false)
            .await
            .expect("prepare guest");

        let host_candidates = host_session.candidates().to_vec();
        let guest_candidates = guest_session.candidates().to_vec();
        let guest_cert_sha256 = guest_session.cert_sha256().to_string();
        let forged_fingerprint = "0".repeat(64);

        let (host_res, guest_res) = tokio::join!(
            host_session.upgrade_as_host(&guest_candidates, &guest_cert_sha256, auth_key),
            guest_session.upgrade_as_guest(&host_candidates, &forged_fingerprint, auth_key),
        );

        assert!(
            guest_res.is_err(),
            "Guest MUST reject mismatched Host TLS certificate fingerprint"
        );
        let _ = host_res;
    }

    #[tokio::test]
    async fn pinned_guest_cert_mismatch_is_rejected_by_host_mtls() {
        let auth_key = [0xEFu8; 32];
        let relay = Some("ws://127.0.0.1:8080");

        let host_session = P2pSession::prepare(relay, true)
            .await
            .expect("prepare host");
        let guest_session = P2pSession::prepare(relay, false)
            .await
            .expect("prepare guest");

        let host_candidates = host_session.candidates().to_vec();
        let host_cert_sha256 = host_session.cert_sha256().to_string();
        let guest_candidates = guest_session.candidates().to_vec();
        let forged_guest_fp = "f".repeat(64);

        let (host_res, guest_res) = tokio::join!(
            host_session.upgrade_as_host(&guest_candidates, &forged_guest_fp, auth_key),
            guest_session.upgrade_as_guest(&host_candidates, &host_cert_sha256, auth_key),
        );

        assert!(
            host_res.is_err(),
            "Host MUST reject Guest with mismatched client mTLS certificate fingerprint"
        );
        let _ = guest_res;
    }
}
