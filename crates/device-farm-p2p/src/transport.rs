//! Direct QUIC transport (`quinn`) over a hole-punched `std::net::UdpSocket`.
//!
//! Security (Mutual TLS 1.3):
//! - Both Host and Guest generate a fresh ephemeral TLS 1.3 certificate per
//!   session and exchange their SHA-256 fingerprints (`cert_sha256`) inside
//!   the authenticated E2EE relay channel (`ControlMsg::P2pOffer`) or
//!   encrypted DHT rendezvous (`HostOffer` / `GuestAnswer`).
//! - Guest pins the Host's exact SHA-256 fingerprint via a custom `rustls`
//!   `ServerCertVerifier`, and Host pins the Guest's exact SHA-256 fingerprint
//!   via a mandatory `ClientCertVerifier` (mTLS) — preventing both MITM and
//!   unauthorized third-party QUIC connections to an open/UPnP-mapped UDP port.
//!
//! Framing:
//! - Control bidirectional stream (Guest-initiated): low-latency touch, key,
//!   text, `KeyframeReq`, `DevSetting*`, `ViewerStats`, `EncoderHint`.
//! - Media unidirectional stream (Host-initiated): `StreamInfo`, `VideoNal`,
//!   `DeviceLog` — isolated from the control stream so large keyframes never
//!   head-of-line block user input.

use std::{
    net::{SocketAddr, UdpSocket as StdUdpSocket},
    sync::Arc,
    time::Duration,
};

use device_farm_protocol::Frame;
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, IdleTimeout, RecvStream, SendStream,
    ServerConfig, TokioRuntime, TransportConfig, VarInt,
};
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{sync::mpsc, task::JoinHandle};

use crate::upnp::UpnpLease;

const ALPN_PROTOCOL: &[u8] = b"opendevice-p2p-1";
const SERVER_NAME: &str = "opendevice.local";
const MEDIA_STREAM_MAGIC: &[u8; 4] = b"ODV1";
const CTRL_STREAM_MAGIC: &[u8; 4] = b"ODC1";
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(6);
const KEEP_ALIVE: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const INBOUND_QUEUE: usize = 128;

/// Ephemeral self-signed TLS 1.3 identity generated per peer per session.
pub struct EphemeralCert {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    sha256: [u8; 32],
}

impl EphemeralCert {
    pub fn generate() -> Result<Self, String> {
        let certified = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
            .map_err(|e| format!("generate ephemeral P2P cert: {e}"))?;
        let cert_der = certified.cert.der().to_vec();
        let key_der = certified.key_pair.serialize_der();
        let digest = Sha256::digest(&cert_der);
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&digest);
        Ok(Self {
            cert_der,
            key_der,
            sha256,
        })
    }

    /// 64-character lowercase hex SHA-256 fingerprint of the certificate DER.
    pub fn fingerprint_hex(&self) -> String {
        hex::encode(self.sha256)
    }
}

/// Active Direct P2P QUIC link (for either Host or Guest).
///
/// Inbound frames are decoded by background stream reader tasks and delivered
/// through a cancel-safe `mpsc::Receiver<Frame>`, so `recv()` can be used
/// directly inside `tokio::select!`.
pub struct P2pLink {
    endpoint: Endpoint,
    connection: Connection,
    peer_addr: SocketAddr,
    media_send: Option<SendStream>,
    ctrl_send: SendStream,
    inbound_rx: mpsc::Receiver<Frame>,
    readers: Vec<JoinHandle<()>>,
    upnp_lease: Option<UpnpLease>,
}

impl P2pLink {
    /// Verified remote UDP `ip:port` of this Direct P2P connection.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Sends a media frame (`StreamInfo`, `VideoNal`, `DeviceLog`) on the
    /// dedicated unidirectional video stream (Host → Guest). Falls back to the
    /// control stream if called on a Guest link.
    pub async fn send_media(&mut self, frame: &Frame) -> Result<(), String> {
        let stream = self.media_send.as_mut().unwrap_or(&mut self.ctrl_send);
        write_frame(stream, frame).await
    }

    /// Sends a low-latency control/input frame (`InputEvent`, `KeyEvent`,
    /// `TextInput`, `KeyframeReq`, `ControlFrame`) on the bidirectional control
    /// stream so large video frames never delay touch or keyboard input.
    pub async fn send_control(&mut self, frame: &Frame) -> Result<(), String> {
        write_frame(&mut self.ctrl_send, frame).await
    }

    /// Cancel-safe receive of the next decoded frame from the peer. Returns
    /// `None` as soon as the Direct P2P QUIC connection closes or drops.
    pub async fn recv(&mut self) -> Option<Frame> {
        self.inbound_rx.recv().await
    }

    /// Gracefully closes the QUIC connection, aborts reader tasks, and
    /// releases any router UPnP port mapping held for this session.
    pub fn close(mut self) {
        self.connection.close(VarInt::from_u32(0), b"closed");
        for reader in &self.readers {
            reader.abort();
        }
        self.endpoint.close(VarInt::from_u32(0), b"closed");
        drop(self.upnp_lease.take());
    }
}

impl Drop for P2pLink {
    fn drop(&mut self) {
        self.connection.close(VarInt::from_u32(0), b"dropped");
        for reader in &self.readers {
            reader.abort();
        }
        drop(self.upnp_lease.take());
    }
}

/// Starts a QUIC server over the already-punched `socket` and accepts the
/// Guest's Direct P2P connection, enforcing mutual TLS pinning against
/// `expected_guest_cert_sha256_hex`.
pub async fn accept_host(
    socket: StdUdpSocket,
    expected_peer: SocketAddr,
    cert: EphemeralCert,
    expected_guest_cert_sha256_hex: &str,
    upnp_lease: Option<UpnpLease>,
) -> Result<P2pLink, String> {
    let expected_guest_sha256 = parse_sha256_hex(expected_guest_cert_sha256_hex)?;
    let server_config = build_server_config(&cert, expected_guest_sha256)?;
    let endpoint = Endpoint::new(
        EndpointConfig::default(),
        Some(server_config),
        socket,
        Arc::new(TokioRuntime),
    )
    .map_err(|e| format!("create QUIC server endpoint: {e}"))?;

    let incoming = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.accept())
        .await
        .map_err(|_| "QUIC accept timed out".to_string())?
        .ok_or_else(|| "QUIC endpoint closed".to_string())?;

    let connection = tokio::time::timeout(CONNECT_TIMEOUT, incoming)
        .await
        .map_err(|_| "QUIC server handshake timed out".to_string())?
        .map_err(|e| format!("QUIC server handshake failed: {e}"))?;

    let peer_addr = connection.remote_address();
    if peer_addr.ip() != expected_peer.ip() {
        connection.close(VarInt::from_u32(1), b"unexpected peer IP");
        return Err(format!(
            "QUIC peer IP {peer_addr} does not match punched peer {expected_peer}"
        ));
    }
    if peer_addr != expected_peer {
        tracing::debug!(
            %peer_addr,
            %expected_peer,
            "QUIC peer migrated to alternate NAT port on verified IP"
        );
    }

    // Open Host→Guest media uni-stream and send its 4-byte magic so QUIC
    // materializes the stream immediately for Guest's `accept_uni()`.
    let mut media_send = tokio::time::timeout(CONNECT_TIMEOUT, connection.open_uni())
        .await
        .map_err(|_| "open QUIC media stream timed out".to_string())?
        .map_err(|e| format!("open QUIC media stream failed: {e}"))?;
    tokio::time::timeout(CONNECT_TIMEOUT, media_send.write_all(MEDIA_STREAM_MAGIC))
        .await
        .map_err(|_| "write QUIC media header timed out".to_string())?
        .map_err(|e| format!("write QUIC media header failed: {e}"))?;

    let (ctrl_send, mut ctrl_recv) = tokio::time::timeout(CONNECT_TIMEOUT, connection.accept_bi())
        .await
        .map_err(|_| "accept QUIC control stream timed out".to_string())?
        .map_err(|e| format!("accept QUIC control stream failed: {e}"))?;
    let mut magic = [0u8; 4];
    tokio::time::timeout(CONNECT_TIMEOUT, ctrl_recv.read_exact(&mut magic))
        .await
        .map_err(|_| "read QUIC control header timed out".to_string())?
        .map_err(|e| format!("read QUIC control header failed: {e}"))?;
    if &magic != CTRL_STREAM_MAGIC {
        return Err("unexpected QUIC control stream header".to_string());
    }

    let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
    let ctrl_reader = tokio::spawn(read_stream_loop(ctrl_recv, inbound_tx));

    Ok(P2pLink {
        endpoint,
        connection,
        peer_addr,
        media_send: Some(media_send),
        ctrl_send,
        inbound_rx,
        readers: vec![ctrl_reader],
        upnp_lease,
    })
}

/// Connects a QUIC client over the already-punched `socket` to `peer_addr`,
/// presenting `guest_cert` for mTLS and pinning the Host's
/// `expected_cert_sha256_hex` fingerprint.
pub async fn connect_guest(
    socket: StdUdpSocket,
    peer_addr: SocketAddr,
    guest_cert: &EphemeralCert,
    expected_cert_sha256_hex: &str,
    upnp_lease: Option<UpnpLease>,
) -> Result<P2pLink, String> {
    let expected_sha256 = parse_sha256_hex(expected_cert_sha256_hex)?;
    let client_config = build_client_config(guest_cert, expected_sha256)?;

    let mut endpoint = Endpoint::new(
        EndpointConfig::default(),
        None,
        socket,
        Arc::new(TokioRuntime),
    )
    .map_err(|e| format!("create QUIC client endpoint: {e}"))?;
    endpoint.set_default_client_config(client_config);

    let connecting = endpoint
        .connect(peer_addr, SERVER_NAME)
        .map_err(|e| format!("start QUIC connect: {e}"))?;
    let connection = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| "QUIC client handshake timed out".to_string())?
        .map_err(|e| format!("QUIC client handshake failed: {e}"))?;

    // Open control bi-stream and immediately write its 4-byte magic so the
    // Host's `accept_bi()` wakes up right away (QUIC materializes streams on
    // the first byte).
    let (mut ctrl_send, ctrl_recv) = tokio::time::timeout(CONNECT_TIMEOUT, connection.open_bi())
        .await
        .map_err(|_| "open QUIC control stream timed out".to_string())?
        .map_err(|e| format!("open QUIC control stream failed: {e}"))?;
    tokio::time::timeout(CONNECT_TIMEOUT, ctrl_send.write_all(CTRL_STREAM_MAGIC))
        .await
        .map_err(|_| "write QUIC control header timed out".to_string())?
        .map_err(|e| format!("write QUIC control header failed: {e}"))?;

    let mut media_recv = tokio::time::timeout(CONNECT_TIMEOUT, connection.accept_uni())
        .await
        .map_err(|_| "accept QUIC media stream timed out".to_string())?
        .map_err(|e| format!("accept QUIC media stream failed: {e}"))?;
    let mut magic = [0u8; 4];
    tokio::time::timeout(CONNECT_TIMEOUT, media_recv.read_exact(&mut magic))
        .await
        .map_err(|_| "read QUIC media header timed out".to_string())?
        .map_err(|e| format!("read QUIC media header failed: {e}"))?;
    if &magic != MEDIA_STREAM_MAGIC {
        return Err("unexpected QUIC media stream header".to_string());
    }

    let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
    let media_reader = tokio::spawn(read_stream_loop(media_recv, inbound_tx.clone()));
    let ctrl_reader = tokio::spawn(read_stream_loop(ctrl_recv, inbound_tx));

    Ok(P2pLink {
        endpoint,
        connection,
        peer_addr,
        media_send: None,
        ctrl_send,
        inbound_rx,
        readers: vec![media_reader, ctrl_reader],
        upnp_lease,
    })
}

async fn write_frame(stream: &mut SendStream, frame: &Frame) -> Result<(), String> {
    let encoded = frame.encode();
    if encoded.len() > MAX_FRAME_BYTES {
        return Err("P2P frame exceeds max size".to_string());
    }
    let len_buf = (encoded.len() as u32).to_be_bytes();
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(&len_buf).await?;
        stream.write_all(&encoded).await?;
        Ok::<(), quinn::WriteError>(())
    })
    .await
    .map_err(|_| "P2P write timed out".to_string())?
    .map_err(|e| format!("P2P write failed: {e}"))
}

async fn read_stream_loop(mut recv: RecvStream, tx: mpsc::Sender<Frame>) {
    let mut len_buf = [0u8; 4];
    loop {
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_FRAME_BYTES {
            break;
        }
        let mut payload = vec![0u8; len];
        if recv.read_exact(&mut payload).await.is_err() {
            break;
        }
        if let Some(frame) = Frame::decode(&payload)
            && tx.send(frame).await.is_err()
        {
            break;
        }
    }
}

fn shared_transport_config() -> Result<Arc<TransportConfig>, String> {
    let mut cfg = TransportConfig::default();
    let idle = IdleTimeout::try_from(IDLE_TIMEOUT)
        .map_err(|e| format!("invalid QUIC idle timeout: {e}"))?;
    cfg.max_idle_timeout(Some(idle));
    cfg.keep_alive_interval(Some(KEEP_ALIVE));
    cfg.stream_receive_window(VarInt::from_u32(8 * 1024 * 1024));
    cfg.receive_window(VarInt::from_u32(16 * 1024 * 1024));
    cfg.send_window(8 * 1024 * 1024);
    Ok(Arc::new(cfg))
}

#[allow(deprecated)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn build_server_config(
    cert: &EphemeralCert,
    expected_guest_sha256: [u8; 32],
) -> Result<ServerConfig, String> {
    let provider = ring_provider();
    let client_verifier = Arc::new(PinnedClientCertVerifier {
        expected_sha256: expected_guest_sha256,
        provider: Arc::clone(&provider),
    });
    let cert_chain = vec![CertificateDer::from(cert.cert_der.clone())];
    let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_der.clone()));

    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS server protocol version: {e}"))?
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(cert_chain, private_key)
        .map_err(|e| format!("TLS server cert: {e}"))?;
    tls.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
    tls.max_early_data_size = 0;

    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|e| format!("QUIC server TLS config: {e}"))?;
    let mut server = ServerConfig::with_crypto(Arc::new(quic_tls));
    server.transport_config(shared_transport_config()?);
    Ok(server)
}

fn build_client_config(
    guest_cert: &EphemeralCert,
    expected_host_sha256: [u8; 32],
) -> Result<ClientConfig, String> {
    let provider = ring_provider();
    let verifier = Arc::new(PinnedCertVerifier {
        expected_sha256: expected_host_sha256,
        provider: Arc::clone(&provider),
    });
    let cert_chain = vec![CertificateDer::from(guest_cert.cert_der.clone())];
    let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(guest_cert.key_der.clone()));

    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS client protocol version: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(cert_chain, private_key)
        .map_err(|e| format!("TLS client auth cert: {e}"))?;
    tls.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|e| format!("QUIC client TLS config: {e}"))?;
    let mut client = ClientConfig::new(Arc::new(quic_tls));
    client.transport_config(shared_transport_config()?);
    Ok(client)
}

fn parse_sha256_hex(input: &str) -> Result<[u8; 32], String> {
    let bytes =
        hex::decode(input.trim()).map_err(|_| "invalid P2P cert fingerprint".to_string())?;
    if bytes.len() != 32 {
        return Err("P2P cert fingerprint must be 32 bytes".to_string());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Custom `rustls` server certificate verifier that accepts ONLY the Host's
/// exact ephemeral certificate SHA-256 fingerprint.
#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = Sha256::digest(end_entity.as_ref());
        let matches: bool = actual.as_slice().ct_eq(&self.expected_sha256).into();
        if matches {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(
                rustls::CertificateError::BadSignature,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Custom `rustls` client certificate verifier (mTLS) that requires the Guest
/// to present the exact ephemeral certificate SHA-256 fingerprint exchanged in
/// `GuestAnswer` / `ControlMsg::P2pOffer`.
#[derive(Debug)]
struct PinnedClientCertVerifier {
    expected_sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for PinnedClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let actual = Sha256::digest(end_entity.as_ref());
        let matches: bool = actual.as_slice().ct_eq(&self.expected_sha256).into();
        if matches {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(
                rustls::CertificateError::BadSignature,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
