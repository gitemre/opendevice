//! Relay viewer role: pair with devices through `farm-relay` and decrypt their streams.
//!
//! Targets come from the wall's pairing form ([`RelayTarget::from_fields`]) or
//! from `FARM_WALL_RELAY`/`FARM_WALL_PAIR` ([`RelayTarget::from_env`]). Each
//! target mirrors the removed browser viewer's role while reusing
//! the Rust implementation in `device-farm-security`. Rune-free so it can be
//! tested headlessly.
//!
//! Unlike the LAN preview, a relay session is exclusive and a pairing code is
//! single use: after a close the tile stops and needs a new code. The code is
//! never logged (see the redacted [`std::fmt::Debug`]) and never persisted.
//!
//! A code issued with the `control` scope also carries input: the wall's
//! pointer/key/text frames are sealed with the same [`EncryptedChannel`] that
//! decrypts the device stream (see [`RelayScope`]). A `view` code keeps the
//! tile read-only and every queued input frame is dropped and counted.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use device_farm_p2p::{
    DhtNode, GuestAnswer, P2pLink, P2pSession, SERVERLESS_APPROVAL_TIMEOUT, SERVERLESS_P2P_URL,
    SERVERLESS_PUNCH_TIMEOUT,
    dht::{HostNotice, derive_punch_auth_key, random_nonce_hex},
    is_serverless_p2p_url,
};
use device_farm_protocol::frame::VideoNal;
use device_farm_protocol::wan::{
    SCOPE_CONTROL, WAN_PROTOCOL_VERSION, WanControl, decode_wan_control, encode_wan_control,
    is_valid_scope,
};
use device_farm_protocol::{ControlMsg, Frame, StreamInfo};
use device_farm_security::{
    EncryptedChannel, EphemeralSecret, HandshakeTranscript, canonicalize_pairing_code,
    canonicalize_short_pairing_code, decode_hex_exact, derive_session_keys,
    device_id_from_public_key, hex_encode, pairing_code_hash, random_bytes, short_code_hash,
    transcript_hash, verify_proof,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::metrics::{MediaMetrics, StatsWindow};

/// The relay closes an unpaired client socket after 10 s; the browser viewer
/// gives up after 15 s.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Frames buffered for the UI before new ones are dropped.
pub const EVENT_QUEUE: usize = 64;
/// No video for this long while active triggers a keyframe request.
const STALL_AFTER: Duration = Duration::from_secs(2);
/// Minimum spacing between keyframe recovery requests triggered by a drop.
const RECOVERY_REQ_COOLDOWN: Duration = Duration::from_millis(250);

/// Direct video sink that bypasses the UI `RelayEvent` queue so video NALs are
/// never randomly dropped under UI contention.
pub struct VideoSink {
    on_stream_info: Box<dyn Fn(&StreamInfo) + Send + Sync>,
    on_video_nal: Box<dyn Fn(&VideoNal) -> bool + Send + Sync>,
}

impl VideoSink {
    pub fn new(
        on_stream_info: impl Fn(&StreamInfo) + Send + Sync + 'static,
        on_video_nal: impl Fn(&VideoNal) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            on_stream_info: Box::new(on_stream_info),
            on_video_nal: Box::new(on_video_nal),
        }
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One relay target: relay URL, device id and a one-time pairing code.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayTarget {
    /// Relay base URL, e.g. `ws://127.0.0.1:8080`.
    pub relay_url: String,
    /// 16-character lowercase base32 device id.
    pub device_id: String,
    /// One-time pairing code (canonical or human formatted).
    pub code: String,
}

// The code must never reach a log line, so `Debug` redacts it.
impl std::fmt::Debug for RelayTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayTarget")
            .field("relay_url", &self.relay_url)
            .field("device_id", &self.device_id)
            .field("code", &"<redacted>")
            .finish()
    }
}

impl RelayTarget {
    /// `FARM_WALL_RELAY=ws://host:port` plus `FARM_WALL_PAIR=<9-digit-code>` or
    /// `FARM_WALL_PAIR=<device-id>:<code>`.
    pub fn from_env() -> Result<Option<Self>, String> {
        let relay = std::env::var("FARM_WALL_RELAY").ok();
        let pair = std::env::var("FARM_WALL_PAIR").ok();
        Self::parse(relay.as_deref(), pair.as_deref())
    }

    fn parse(relay: Option<&str>, pair: Option<&str>) -> Result<Option<Self>, String> {
        let Some(relay) = relay.filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let pair = pair
            .ok_or("FARM_WALL_RELAY is set but FARM_WALL_PAIR is missing")?
            .trim();
        if !pair.contains(':') && canonicalize_short_pairing_code(pair).is_some() {
            return Self::from_short_code(relay, pair).map(Some);
        }
        let (device_id, code) = pair
            .split_once(':')
            .ok_or("FARM_WALL_PAIR must be a 9-digit code or <device-id>:<code>")?;
        let device_id = normalize_device_id(device_id)?;
        let code = code.trim();
        if canonicalize_pairing_code(code).is_none() {
            return Err("pairing code must be 16 base32 characters".into());
        }
        Ok(Some(Self {
            relay_url: relay.trim().to_string(),
            device_id,
            code: code.to_string(),
        }))
    }

    /// Validates the pairing form's fields. `http(s)://` relay URLs are
    /// normalized to `ws(s)://`. Supports both:
    /// - AnyDesk-style 9-digit codes (`482 917 305`) with no Device ID required
    /// - Legacy 16-character base32 codes paired with a 16-character Device ID
    ///
    /// The code itself is never echoed in errors.
    pub fn from_fields(relay_url: &str, device_id: &str, code: &str) -> Result<Self, String> {
        let relay_url = normalize_relay_url(relay_url)?;
        let code = code.trim();
        if let Some(canonical_short) = canonicalize_short_pairing_code(code) {
            let hash = short_code_hash(&canonical_short)
                .ok_or_else(|| "invalid 9-digit code".to_string())?;
            let synthetic_id = format!("remote-{}", &hex_encode(&hash)[..8]);
            return Ok(Self {
                relay_url,
                device_id: synthetic_id,
                code: code.to_string(),
            });
        }
        let device_id = normalize_device_id(device_id)?;
        if canonicalize_pairing_code(code).is_none() {
            return Err("enter a 9-digit access code (or a 16-char pairing code)".into());
        }
        Ok(Self {
            relay_url,
            device_id,
            code: code.to_string(),
        })
    }

    /// Parses an AnyDesk-style 9-digit access code (`482 917 305`) against `relay_url`.
    pub fn from_short_code(relay_url: &str, code: &str) -> Result<Self, String> {
        Self::from_fields(relay_url, "", code)
    }

    /// Parses a copyable `ldf://pair?r=...&d=...&c=...` or `od://p2p/<9-digit>`
    /// invite link directly into a validated [`RelayTarget`].
    pub fn from_invite_link(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed
            .strip_prefix("od://p2p/")
            .or_else(|| trimmed.strip_prefix("OD://p2p/"))
        {
            return Self::from_short_code(SERVERLESS_P2P_URL, rest);
        }
        let parsed = device_farm_protocol::wan::parse_invite_link(trimmed).ok_or_else(|| {
            "invalid invite link (expected od://p2p/… or ldf://pair?…)".to_string()
        })?;
        Self::from_fields(&parsed.relay_url, &parsed.device_id, &parsed.code)
    }
}

/// Device ids are the 16-character lowercase base32 form derived from the
/// device public key; anything else can never match a relay offer.
fn normalize_device_id(input: &str) -> Result<String, String> {
    let device_id = input.trim().to_ascii_lowercase();
    if device_id.len() != 16
        || !device_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    {
        return Err("device id must be 16 base32 characters (a-z, 2-7)".into());
    }
    Ok(device_id)
}

/// Default remote-pairing transport when no Custom Relay URL is provided:
/// zero-server Direct P2P via BitTorrent Mainline DHT.
pub const DEFAULT_RELAY_URL: &str = SERVERLESS_P2P_URL;

/// Trims a relay URL and maps `http(s)` to `ws(s)`; a trailing slash is dropped
/// because the client appends `/ws/client` itself. An empty field (or
/// `p2p://dht`) selects zero-server Direct P2P ([`DEFAULT_RELAY_URL`]).
fn normalize_relay_url(input: &str) -> Result<String, String> {
    let url = input.trim().trim_end_matches('/');
    if is_serverless_p2p_url(url) {
        return Ok(DEFAULT_RELAY_URL.to_string());
    }
    let url = if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        url.to_string()
    };
    if !(url.starts_with("ws://") || url.starts_with("wss://")) {
        return Err("relay URL must start with ws:// or wss://".into());
    }
    Ok(url)
}

/// What a relay session was granted when its pairing code was claimed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayScope {
    /// Watch only: any input frame is dropped.
    View,
    /// The host issued a `control` code; input is sealed and forwarded.
    Control,
}

impl RelayScope {
    /// Maps `ClaimAccepted.permissions` onto the scope.
    pub fn from_permissions(permissions: u8) -> Self {
        if permissions == SCOPE_CONTROL {
            Self::Control
        } else {
            Self::View
        }
    }

    /// Whether this scope may send input frames.
    pub fn allows_input(self) -> bool {
        self == Self::Control
    }
}

/// Counters of one relay session, shared between the reader/writer tasks and
/// the wall so drops stay visible after a session ends.
#[derive(Clone, Debug, Default)]
pub struct RelayStats {
    dropped_input: Arc<AtomicU64>,
}

impl RelayStats {
    /// Input frames dropped: view scope, or a channel that failed to seal.
    pub fn dropped_input(&self) -> u64 {
        self.dropped_input.load(Ordering::Relaxed)
    }

    fn record_drop(&self) {
        self.dropped_input.fetch_add(1, Ordering::Relaxed);
    }
}

/// Session progress reported to the wall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayStatus {
    Connecting,
    Claimed(RelayScope),
    Handshaking,
    Active(RelayScope),
    Ended(String),
}

/// Active transport path for a remote session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RelayTransport {
    /// End-to-end encrypted WebSocket through `farm-relay`.
    #[default]
    Relay,
    /// Direct hole-punched QUIC transport between Host and Guest.
    DirectP2p,
}

/// What the relay session hands to the wall.
pub enum RelayEvent {
    Status(RelayStatus),
    Transport(RelayTransport),
    /// Human-readable remote device name announced in a P2P/DHT offer.
    DeviceName(String),
    Frame(Frame),
}

/// Runs the session to completion, reporting every step through `events`.
/// Input frames arrive on `input`; they are sealed only when the claimed code
/// granted control and are dropped (and counted in `stats`) otherwise.
#[allow(dead_code)]
pub async fn run(
    target: RelayTarget,
    events: mpsc::Sender<RelayEvent>,
    input: mpsc::Receiver<Frame>,
    stats: RelayStats,
    metrics: MediaMetrics,
) {
    run_with_video_sink(target, events, input, stats, metrics, None).await;
}

/// Like [`run`], optionally routing `VideoNal` frames directly into
/// `video_sink` without hopping through `events`.
pub async fn run_with_video_sink(
    mut target: RelayTarget,
    events: mpsc::Sender<RelayEvent>,
    input: mpsc::Receiver<Frame>,
    stats: RelayStats,
    metrics: MediaMetrics,
    video_sink: Option<VideoSink>,
) {
    if is_serverless_p2p_url(&target.relay_url) {
        let code = std::mem::take(&mut target.code);
        let reason =
            match run_serverless_p2p(&code, &events, input, stats, metrics, video_sink.as_ref())
                .await
            {
                Ok(reason) => reason,
                Err(err) => err,
            };
        let _ = events
            .send(RelayEvent::Status(RelayStatus::Ended(reason)))
            .await;
        return;
    }

    let reason = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(&target, &events)).await {
        Err(_) => "handshake timed out".to_string(),
        Ok(Ok((ws, channel, scope, auth_key))) => {
            // The code is single use: no reconnect can ever use it again, so
            // drop it before the long-lived stream phase.
            target.code = String::new();
            match stream(
                ws,
                channel,
                &events,
                input,
                scope,
                stats,
                metrics,
                video_sink.as_ref(),
                target.relay_url,
                auth_key,
            )
            .await
            {
                Ok(reason) => reason,
                Err(err) => err,
            }
        }
        Ok(Err(err)) => err,
    };
    let _ = events
        .send(RelayEvent::Status(RelayStatus::Ended(reason)))
        .await;
}

/// Zero-server Direct P2P Guest session: resolves the 9-digit code on the
/// distributed Mainline DHT, publishes Guest's encrypted answer, punches
/// directly to the Host over authenticated UDP, and streams over pinned QUIC.
async fn run_serverless_p2p(
    code: &str,
    events: &mpsc::Sender<RelayEvent>,
    mut input: mpsc::Receiver<Frame>,
    stats: RelayStats,
    metrics: MediaMetrics,
    video_sink: Option<&VideoSink>,
) -> Result<String, String> {
    let canonical = canonicalize_short_pairing_code(code)
        .ok_or_else(|| "enter a valid 9-digit access code".to_string())?;
    status(events, RelayStatus::Connecting).await;

    let dht = DhtNode::global()?;
    if !dht.ensure_bootstrapped().await {
        return Err("could not reach P2P DHT network (check UDP internet access)".to_string());
    }

    // Retry briefly in case the Host just published the code and DHT nodes are
    // still propagating the mutable record.
    let lookup_deadline = tokio::time::Instant::now() + Duration::from_secs(18);
    let offer = loop {
        match dht.fetch_host_offer(&canonical).await {
            Ok(Some(offer)) => break offer,
            Ok(None) => {}
            Err(err) => {
                if tokio::time::Instant::now() >= lookup_deadline {
                    return Err(err);
                }
            }
        }
        if tokio::time::Instant::now() >= lookup_deadline {
            return Err(
                "code not found or expired — ask the host to generate a new 9-digit code"
                    .to_string(),
            );
        }
        tokio::time::sleep(Duration::from_millis(1_000)).await;
    };

    let scope = if offer.s == "control" {
        RelayScope::Control
    } else {
        RelayScope::View
    };
    let clean_name = offer.d.trim();
    if !clean_name.is_empty() {
        let _ = events
            .send(RelayEvent::DeviceName(clean_name.to_string()))
            .await;
    }
    status(events, RelayStatus::Claimed(scope)).await;
    status(events, RelayStatus::Handshaking).await;

    let session = P2pSession::prepare_serverless(false).await?;
    if session.candidates().is_empty() {
        return Err("could not discover any UDP address for Direct P2P".to_string());
    }

    let guest_nonce = random_nonce_hex();
    let answer = GuestAnswer {
        v: 1,
        hn: offer.n.clone(),
        gn: guest_nonce.clone(),
        c: session.candidates().to_vec(),
        fp: session.cert_sha256().to_string(),
        exp: offer.exp,
        tb: offer.tb,
    };
    dht.publish_guest_answer(&canonical, &answer).await?;

    let auth_key = derive_punch_auth_key(&canonical, &offer.n, &guest_nonce)?;
    // Our clock starts before DHT pickup and the Host's approval window.
    let punch_timeout =
        SERVERLESS_APPROVAL_TIMEOUT + SERVERLESS_PUNCH_TIMEOUT + Duration::from_secs(15);
    let notices = dht.notices(&canonical, &answer)?;
    let mut link = tokio::select! {
        _ = notices.wait_for_silence(), if offer.heartbeats => {
            return Err("Lost contact with the host. Check both internet connections and ask for a new code.".into());
        }
        result = session.upgrade_as_guest_with_timeout(&offer.c, &offer.fp, auth_key, punch_timeout) => {
            result.map_err(|err| format!(
                "Direct P2P failed or was declined ({err}). Check VPN/WARP and UDP on both networks. Ask for a new code or use a Custom Relay Server."
            ))?
        }
        notice = notices.wait() => {
            return Err(match notice {
                HostNotice::Declined => "The host declined your connection request.",
                HostNotice::Cancelled => "The host cancelled the connection.",
                HostNotice::ApprovalExpired => "The host did not respond in time. Ask for a new code.",
                HostNotice::UdpTimeout => "UDP hole-punching timed out on the host. Check VPN/WARP and UDP on both networks. Ask for a new code or use a Custom Relay Server.",
                HostNotice::ConnectionFailed => "The host could not establish Direct P2P. Ask for a new code or use a Custom Relay Server.",
            }.to_string());
        }
    };

    status(events, RelayStatus::Active(scope)).await;
    let _ = events.try_send(RelayEvent::Transport(RelayTransport::DirectP2p));

    let mut input_open = true;
    let mut last_video = tokio::time::Instant::now();
    let mut next_request = last_video + STALL_AFTER;
    let mut last_recovery_req: Option<Instant> = None;
    let mut stats_tick = tokio::time::interval(Duration::from_millis(500));
    let mut stats_window = StatsWindow::new(Instant::now());
    let mut event_drops: u64 = 0;

    loop {
        tokio::select! {
            incoming = link.recv() => {
                match incoming {
                    Some(frame) => {
                        let need_recovery = dispatch_inbound_frame(
                            frame,
                            video_sink,
                            events,
                            &mut last_video,
                            &mut next_request,
                            &mut last_recovery_req,
                            &mut event_drops,
                        );
                        if need_recovery && link.send_control(&Frame::KeyframeReq).await.is_err() {
                            link.close();
                            return Ok("Direct P2P session closed".to_string());
                        }
                    }
                    None => {
                        link.close();
                        return Ok("Direct P2P session closed".to_string());
                    }
                }
            }
            frame = input.recv(), if input_open => {
                let Some(frame) = frame else {
                    input_open = false;
                    continue;
                };
                if !scope.allows_input() {
                    stats.record_drop();
                    continue;
                }
                if link.send_control(&frame).await.is_err() {
                    link.close();
                    return Ok("Direct P2P session closed".to_string());
                }
            }
            _ = tokio::time::sleep_until(next_request) => {
                if last_video.elapsed() >= STALL_AFTER {
                    let _ = link.send_control(&Frame::KeyframeReq).await;
                }
                next_request = tokio::time::Instant::now() + STALL_AFTER;
            }
            _ = stats_tick.tick() => {
                let vs = stats_window.sample(&metrics, 0, event_drops, Instant::now());
                let _ = link.send_control(&Frame::control(ControlMsg::ViewerStats(vs))).await;
            }
        }
    }
}

async fn handshake(
    target: &RelayTarget,
    events: &mpsc::Sender<RelayEvent>,
) -> Result<(Ws, EncryptedChannel, RelayScope, [u8; 32]), String> {
    let (canonical, claim_device_id, code_hash, expected_device_id) = if let Some(canonical_short) =
        canonicalize_short_pairing_code(&target.code)
    {
        let hash = short_code_hash(&canonical_short).ok_or("invalid pairing code")?;
        (canonical_short, String::new(), hash, None)
    } else {
        let canonical = canonicalize_pairing_code(&target.code).ok_or("invalid pairing code")?;
        let hash =
            pairing_code_hash(&target.device_id, &canonical).ok_or("invalid pairing code")?;
        (
            canonical,
            target.device_id.clone(),
            hash,
            Some(target.device_id.clone()),
        )
    };

    status(events, RelayStatus::Connecting).await;
    let url = format!("{}/ws/client", target.relay_url.trim_end_matches('/'));
    let (mut ws, _) = tokio_tungstenite::connect_async_with_config(&url, None, true)
        .await
        .map_err(|err| format!("relay unreachable: {err}"))?;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: claim_device_id,
            code_hash: hex_encode(&code_hash),
        },
    )
    .await?;

    let (session_id_hex, peer_device_id, permissions, device_public_key) = loop {
        match next_control(&mut ws).await? {
            WanControl::ClaimAccepted {
                session_id,
                device_id,
                permissions,
                device_public_key,
            } => {
                let id_ok = expected_device_id
                    .as_deref()
                    .is_none_or(|expected| expected == device_id);
                if !id_ok || !is_valid_scope(permissions) {
                    return Err("pairing failed".into());
                }
                break (session_id, device_id, permissions, device_public_key);
            }
            WanControl::ClaimRejected { .. } | WanControl::Error { .. } => {
                return Err("pairing rejected".into());
            }
            _ => {}
        }
    };
    let scope = RelayScope::from_permissions(permissions);
    status(events, RelayStatus::Claimed(scope)).await;

    let session_id = decode_hex_exact::<16>(&session_id_hex).ok_or("pairing failed")?;
    let device_key = decode_hex_exact::<32>(&device_public_key).ok_or("pairing failed")?;
    if device_id_from_public_key(&device_key) != peer_device_id {
        return Err("device identity mismatch".into());
    }

    let ephemeral = EphemeralSecret::generate();
    let browser_nonce: [u8; 32] = random_bytes();
    let browser_public_key = ephemeral.public_key_bytes();
    send_control(
        &mut ws,
        &WanControl::BrowserHello {
            session_id: session_id_hex.clone(),
            ephemeral_public_key: hex_encode(&browser_public_key),
            nonce: hex_encode(&browser_nonce),
        },
    )
    .await?;
    status(events, RelayStatus::Handshaking).await;

    let (agent_public_key, agent_nonce, received_proof) = loop {
        match next_control(&mut ws).await? {
            WanControl::AgentHello {
                session_id,
                ephemeral_public_key,
                nonce,
                proof,
            } => {
                if session_id != session_id_hex {
                    return Err("handshake failed".into());
                }
                break (
                    decode_hex_exact::<65>(&ephemeral_public_key).ok_or("handshake failed")?,
                    decode_hex_exact::<32>(&nonce).ok_or("handshake failed")?,
                    decode_hex_exact::<32>(&proof).ok_or("handshake failed")?,
                );
            }
            WanControl::SessionEnd { .. } | WanControl::Error { .. } => {
                return Err("handshake failed".into());
            }
            _ => {}
        }
    };

    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id,
        device_id: peer_device_id,
        permissions,
        device_public_key: device_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let shared = ephemeral
        .shared_secret(&agent_public_key)
        .map_err(|err| format!("handshake failed: {err}"))?;
    let keys = derive_session_keys(&shared, &canonical, &transcript)
        .map_err(|err| format!("handshake failed: {err}"))?;
    let hash = transcript_hash(&transcript);
    if !verify_proof(&keys.agent_proof(&hash), &received_proof) {
        return Err("agent proof mismatch".into());
    }
    send_control(
        &mut ws,
        &WanControl::BrowserFinish {
            session_id: session_id_hex,
            proof: hex_encode(&keys.browser_proof(&hash)),
        },
    )
    .await?;

    let auth_key = keys.auth;
    let channel = EncryptedChannel::new_browser(&keys);
    Ok((ws, channel, scope, auth_key))
}

/// Locks the shared channel; a poisoned lock still yields the channel because
/// the sequence counters stay consistent even after a peer task panicked.
fn lock_channel(channel: &Mutex<EncryptedChannel>) -> std::sync::MutexGuard<'_, EncryptedChannel> {
    channel
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Seals outbound input frames in order, or drops (and counts) them when the
/// session did not grant control.
struct InputSealer {
    channel: Arc<Mutex<EncryptedChannel>>,
    scope: RelayScope,
    stats: RelayStats,
}

impl InputSealer {
    fn new(channel: Arc<Mutex<EncryptedChannel>>, scope: RelayScope, stats: RelayStats) -> Self {
        Self {
            channel,
            scope,
            stats,
        }
    }

    /// One envelope for the next send sequence, or `None` when the frame was
    /// dropped (view scope, or a seal failure that also ends the channel).
    fn seal(&self, frame: &Frame) -> Option<Vec<u8>> {
        if !self.scope.allows_input() {
            self.stats.record_drop();
            return None;
        }
        match lock_channel(&self.channel).seal(&frame.encode()) {
            Ok(envelope) => Some(envelope),
            Err(_) => {
                self.stats.record_drop();
                None
            }
        }
    }
}

/// Reads encrypted envelopes and seals queued input until the session ends;
/// returns the end reason. Both halves of the socket (and the channel) live in
/// this one future, so aborting the session closes the connection instead of
/// leaving a writer task behind.
///
/// When the Host advertises `ControlMsg::P2pOffer`, upgrades seamlessly to a
/// Direct P2P QUIC link (Make-Before-Break) and falls back cleanly to the
/// still-open E2EE relay WebSocket if Direct P2P fails or drops.
#[allow(clippy::too_many_arguments)]
async fn stream(
    ws: Ws,
    channel: EncryptedChannel,
    events: &mpsc::Sender<RelayEvent>,
    mut input: mpsc::Receiver<Frame>,
    scope: RelayScope,
    stats: RelayStats,
    metrics: MediaMetrics,
    video_sink: Option<&VideoSink>,
    relay_url: String,
    auth_key: [u8; 32],
) -> Result<String, String> {
    let (mut sink, mut stream) = ws.split();
    let channel = Arc::new(Mutex::new(channel));
    let sealer = InputSealer::new(Arc::clone(&channel), scope, stats);
    // BrowserFinish authenticates the guest before the host approves. The
    // relay consumes SessionActive itself, so wait for the first authenticated
    // frame from the host before enabling control in the viewer.
    let mut active = false;
    // Once the wall drops its sender the branch is disabled; a closed channel
    // would otherwise be ready forever and spin the loop.
    let mut input_open = true;
    // The agent re-encodes with bounded queues that drop to the next keyframe
    // under congestion, so a static screen can freeze for a long time. Ask the
    // device for a keyframe when no video has arrived for a while; the agent
    // allows KeyframeReq even in view scope.
    let mut last_video = tokio::time::Instant::now();
    let mut next_request = last_video + STALL_AFTER;
    let mut last_recovery_req: Option<Instant> = None;
    let mut stats_tick = tokio::time::interval(Duration::from_millis(500));
    let mut stats_window = StatsWindow::new(Instant::now());
    let mut stats_open = true;
    let mut event_drops: u64 = 0;

    // Prepare local UDP socket + STUN candidates in parallel with initial Relay
    // streaming, but only transmit Guest's `P2pOffer` once Host initiates.
    let mut p2p_prep_rx: Option<oneshot::Receiver<Result<P2pSession, String>>> =
        if device_farm_p2p::is_p2p_enabled() {
            let (tx, rx) = oneshot::channel();
            tokio::spawn(async move {
                let _ = tx.send(P2pSession::prepare(Some(&relay_url), false).await);
            });
            Some(rx)
        } else {
            None
        };
    let mut p2p_session: Option<P2pSession> = None;
    let mut host_p2p_offer: Option<(Vec<String>, String)> = None;
    let mut p2p_upgrade_rx: Option<oneshot::Receiver<Result<P2pLink, String>>> = None;
    let mut p2p_link: Option<P2pLink> = None;

    loop {
        tokio::select! {
            prep = async {
                match p2p_prep_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            }, if p2p_prep_rx.is_some() => {
                p2p_prep_rx = None;
                if let Ok(Ok(session)) = prep {
                    if let Some((host_cands, host_cert)) = host_p2p_offer.take() {
                        let reply = Frame::control(ControlMsg::P2pOffer {
                            candidates: session.candidates().to_vec(),
                            cert_sha256: session.cert_sha256().to_string(),
                        });
                        let sealed = lock_channel(&channel).seal(&reply.encode());
                        if let Ok(envelope) = sealed
                            && sink.send(Message::Binary(envelope)).await.is_ok()
                        {
                            p2p_upgrade_rx = Some(spawn_guest_p2p_upgrade(
                                session,
                                host_cands,
                                host_cert,
                                auth_key,
                            ));
                        }
                    } else {
                        p2p_session = Some(session);
                    }
                }
            }
            upgraded = async {
                match p2p_upgrade_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            }, if p2p_upgrade_rx.is_some() => {
                p2p_upgrade_rx = None;
                if let Ok(Ok(link)) = upgraded {
                    p2p_link = Some(link);
                    let _ = events.try_send(RelayEvent::Transport(RelayTransport::DirectP2p));
                }
            }
            p2p_in = async {
                match p2p_link.as_mut() {
                    Some(link) => link.recv().await,
                    None => std::future::pending().await,
                }
            }, if p2p_link.is_some() => {
                match p2p_in {
                    Some(frame) => {
                        let need_recovery = dispatch_inbound_frame(
                            frame,
                            video_sink,
                            events,
                            &mut last_video,
                            &mut next_request,
                            &mut last_recovery_req,
                            &mut event_drops,
                        );
                        if need_recovery {
                            let mut fell_back = false;
                            if let Some(link) = p2p_link.as_mut()
                                && link.send_control(&Frame::KeyframeReq).await.is_err()
                            {
                                p2p_link = None;
                                fell_back = true;
                            }
                            if fell_back {
                                let _ = events.try_send(RelayEvent::Transport(RelayTransport::Relay));
                                let sealed = lock_channel(&channel).seal(&Frame::KeyframeReq.encode());
                                if let Ok(envelope) = sealed {
                                    let _ = sink.send(Message::Binary(envelope)).await;
                                }
                            }
                        }
                    }
                    None => {
                        // Direct P2P link dropped; seamlessly fall back to Relay.
                        p2p_link = None;
                        let _ = events.try_send(RelayEvent::Transport(RelayTransport::Relay));
                        let sealed = lock_channel(&channel).seal(&Frame::KeyframeReq.encode());
                        if let Ok(envelope) = sealed {
                            let _ = sink.send(Message::Binary(envelope)).await;
                        }
                    }
                }
            }
            message = stream.next() => match message {
                Some(Ok(Message::Binary(envelope))) => {
                    let plaintext = lock_channel(&channel)
                        .open(&envelope)
                        .map_err(|err| format!("channel: {err}"))?;
                    if let Some(frame) = Frame::decode(&plaintext) {
                        if !active {
                            active = true;
                            status(events, RelayStatus::Active(scope)).await;
                        }
                        if let Frame::ControlFrame(ref payload) = frame {
                            match serde_json::from_slice::<ControlMsg>(&payload.json) {
                                Ok(ControlMsg::P2pOffer { candidates, cert_sha256 }) => {
                                    if device_farm_p2p::is_p2p_enabled()
                                        && p2p_link.is_none()
                                        && p2p_upgrade_rx.is_none()
                                        && !cert_sha256.is_empty()
                                    {
                                        if let Some(session) = p2p_session.take() {
                                            let reply = Frame::control(ControlMsg::P2pOffer {
                                                candidates: session.candidates().to_vec(),
                                                cert_sha256: session.cert_sha256().to_string(),
                                            });
                                            let sealed = lock_channel(&channel).seal(&reply.encode());
                                            if let Ok(env) = sealed
                                                && sink.send(Message::Binary(env)).await.is_ok()
                                            {
                                                p2p_upgrade_rx = Some(spawn_guest_p2p_upgrade(
                                                    session,
                                                    candidates,
                                                    cert_sha256,
                                                    auth_key,
                                                ));
                                            }
                                        } else {
                                            host_p2p_offer = Some((candidates, cert_sha256));
                                        }
                                    }
                                    continue;
                                }
                                Ok(ControlMsg::P2pSwitch { active }) => {
                                    if !active && p2p_link.is_some() {
                                        p2p_link = None;
                                        let _ = events.try_send(RelayEvent::Transport(RelayTransport::Relay));
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        let need_recovery = dispatch_inbound_frame(
                            frame,
                            video_sink,
                            events,
                            &mut last_video,
                            &mut next_request,
                            &mut last_recovery_req,
                            &mut event_drops,
                        );
                        if need_recovery {
                            let sealed =
                                lock_channel(&channel).seal(&Frame::KeyframeReq.encode());
                            if let Ok(envelope) = sealed {
                                let _ = sink.send(Message::Binary(envelope)).await;
                            }
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Some(message) = decode_wan_control(text.as_bytes()) {
                        match message {
                            WanControl::SessionEnd { reason, .. } => {
                                if let Some(link) = p2p_link.take() {
                                    link.close();
                                }
                                return Ok(reason);
                            }
                            WanControl::Error { reason } => {
                                if let Some(link) = p2p_link.take() {
                                    link.close();
                                }
                                return Err(reason);
                            }
                            _ => {}
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    if let Some(link) = p2p_link.take() {
                        link.close();
                    }
                    return Ok("session closed".into());
                }
                Some(Err(err)) => {
                    if let Some(link) = p2p_link.take() {
                        link.close();
                    }
                    return Err(format!("relay socket: {err}"));
                }
                Some(Ok(_)) => {}
            },
            frame = input.recv(), if input_open => {
                let Some(frame) = frame else {
                    input_open = false;
                    continue;
                };
                if !active || !sealer.scope.allows_input() {
                    sealer.stats.record_drop();
                    continue;
                }
                if let Some(link) = p2p_link.as_mut() {
                    if link.send_control(&frame).await.is_ok() {
                        continue;
                    }
                    // P2P write failed: fall back seamlessly to Relay and resend
                    // this exact input frame over the relay channel.
                    p2p_link = None;
                    let _ = events.try_send(RelayEvent::Transport(RelayTransport::Relay));
                }
                let Some(envelope) = sealer.seal(&frame) else {
                    if sealer.scope.allows_input() {
                        // A seal failure breaks the send sequence: nothing more
                        // can go out, but inbound frames still matter.
                        input_open = false;
                    }
                    continue;
                };
                if sink.send(Message::Binary(envelope)).await.is_err() {
                    return Err("relay socket closed".into());
                }
            }
            _ = stats_tick.tick(), if stats_open => {
                // Backlog the decoder could not take plus frames stuck in the
                // UI event channel: both are real viewer-side queueing.
                let queue_extra =
                    u64::try_from(EVENT_QUEUE.saturating_sub(events.capacity())).unwrap_or(0);
                let sample = stats_window.sample(
                    &metrics,
                    queue_extra,
                    event_drops,
                    Instant::now(),
                );
                let stats_frame = Frame::control(ControlMsg::ViewerStats(sample));
                if let Some(link) = p2p_link.as_mut() {
                    if link.send_control(&stats_frame).await.is_ok() {
                        continue;
                    }
                    p2p_link = None;
                    let _ = events.try_send(RelayEvent::Transport(RelayTransport::Relay));
                }
                let sealed = lock_channel(&channel).seal(&stats_frame.encode());
                match sealed {
                    Ok(envelope) => {
                        if sink.send(Message::Binary(envelope)).await.is_err() {
                            return Err("relay socket closed".into());
                        }
                    }
                    // Stats are diagnostic: a broken seal disables them but
                    // must not end a session that is otherwise healthy.
                    Err(_) => stats_open = false,
                }
            }
            _ = tokio::time::sleep_until(next_request) => {
                if last_video.elapsed() >= STALL_AFTER {
                    let mut sent_p2p = false;
                    if let Some(link) = p2p_link.as_mut() {
                        if link.send_control(&Frame::KeyframeReq).await.is_ok() {
                            sent_p2p = true;
                        } else {
                            p2p_link = None;
                            let _ = events.try_send(RelayEvent::Transport(RelayTransport::Relay));
                        }
                    }
                    if !sent_p2p {
                        // Seal under the lock, send after it: the guard must not
                        // live across the await (the future has to stay Send).
                        let sealed = lock_channel(&channel).seal(&Frame::KeyframeReq.encode());
                        if let Ok(envelope) = sealed {
                            let _ = sink.send(Message::Binary(envelope)).await;
                        }
                    }
                    next_request = tokio::time::Instant::now() + STALL_AFTER;
                } else {
                    next_request = last_video + STALL_AFTER;
                }
            }
        }
    }
}

fn spawn_guest_p2p_upgrade(
    session: P2pSession,
    host_candidates: Vec<String>,
    host_cert_sha256: String,
    auth_key: [u8; 32],
) -> oneshot::Receiver<Result<P2pLink, String>> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(
            session
                .upgrade_as_guest(&host_candidates, &host_cert_sha256, auth_key)
                .await,
        );
    });
    rx
}

/// Dispatches a decoded inbound frame (whether from Relay or Direct P2P) into
/// `video_sink` and `events`. Returns `true` when the decoder dropped a NAL and
/// the caller should send a `KeyframeReq` (rate-limited by `RECOVERY_REQ_COOLDOWN`).
fn dispatch_inbound_frame(
    frame: Frame,
    video_sink: Option<&VideoSink>,
    events: &mpsc::Sender<RelayEvent>,
    last_video: &mut tokio::time::Instant,
    next_request: &mut tokio::time::Instant,
    last_recovery_req: &mut Option<Instant>,
    event_drops: &mut u64,
) -> bool {
    // While capture is unavailable the agent schedules retries. Avoid
    // overriding its backoff with automatic two-second keyframe requests.
    if matches!(frame, Frame::ControlFrame(_))
        && matches!(
            frame.decode_control(),
            Some(ControlMsg::PreparingDisplay | ControlMsg::CaptureUnavailable { .. })
        )
    {
        *next_request = tokio::time::Instant::now() + Duration::from_secs(30);
    }
    if let Some(video_sink) = video_sink {
        match &frame {
            Frame::StreamInfo(info) => {
                (video_sink.on_stream_info)(info);
                if events.try_send(RelayEvent::Frame(frame)).is_err() {
                    *event_drops = event_drops.saturating_add(1);
                }
            }
            Frame::VideoNal(nal) => {
                *last_video = tokio::time::Instant::now();
                *next_request = *last_video + STALL_AFTER;
                if !(video_sink.on_video_nal)(nal)
                    && last_recovery_req.is_none_or(|prev| prev.elapsed() >= RECOVERY_REQ_COOLDOWN)
                {
                    *last_recovery_req = Some(Instant::now());
                    return true;
                }
            }
            _ => {
                if events.try_send(RelayEvent::Frame(frame)).is_err() {
                    *event_drops = event_drops.saturating_add(1);
                }
            }
        }
    } else {
        if matches!(frame, Frame::VideoNal(_)) {
            *last_video = tokio::time::Instant::now();
            *next_request = *last_video + STALL_AFTER;
        }
        if events.try_send(RelayEvent::Frame(frame)).is_err() {
            *event_drops = event_drops.saturating_add(1);
        }
    }
    false
}

async fn status(events: &mpsc::Sender<RelayEvent>, status: RelayStatus) {
    let _ = events.send(RelayEvent::Status(status)).await;
}

async fn send_control(ws: &mut Ws, message: &WanControl) -> Result<(), String> {
    let bytes = encode_wan_control(message).map_err(|err| format!("encode control: {err}"))?;
    let text = String::from_utf8(bytes).map_err(|_| "control message is not UTF-8")?;
    ws.send(Message::Text(text))
        .await
        .map_err(|err| format!("send control: {err}"))
}

/// Next JSON control message, skipping binary payloads and keepalives.
async fn next_control(ws: &mut Ws) -> Result<WanControl, String> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Some(message) = decode_wan_control(text.as_bytes()) {
                    return Ok(message);
                }
            }
            Some(Ok(Message::Close(frame))) => return Err(format!("relay closed: {frame:?}")),
            Some(Ok(
                Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_),
            )) => {}
            Some(Err(err)) => return Err(format!("relay socket: {err}")),
            None => return Err("relay connection closed".into()),
        }
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
