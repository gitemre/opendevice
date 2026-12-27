//! HTTP router and WebSocket handlers for agents and browser clients.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{
        ConnectInfo, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::IntoResponse,
    routing::get,
};
use device_farm_protocol::{
    Platform,
    wan::{MAX_WAN_CONTROL_BYTES, MAX_WAN_MESSAGE_BYTES, WanControl, decode_wan_control},
};
use device_farm_security::{
    RegistrationClaims, decode_hex_exact, device_id_from_public_key, hex_encode, random_bytes,
    registration_payload, verify_signature,
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};

use crate::{
    config::TrustedProxyHeader,
    state::{
        AGENT_ROUTE_TAG_BYTES, ClaimResult, EnqueueFailure, Outbound, OutboundSender, RelayState,
        Teardown, is_valid_device_id, now_millis, tag_agent_frame,
    },
};

const REGISTRATION_REJECTED: &str = "registration rejected";
const CLAIM_REJECTED: &str = "invalid device or code";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITER_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
/// A single socket write longer than this is evidence that one frame can
/// starve control traffic; the size and count feed the fragmentation decision.
const SLOW_WRITE_THRESHOLD: Duration = Duration::from_millis(50);
const MIN_REGISTRATION_NAME_BYTES: usize = 1;
const MAX_REGISTRATION_NAME_BYTES: usize = 128;
const MAX_REGISTRATION_OPTIONAL_BYTES: usize = 128;
const MAX_CAPABILITIES: usize = 32;
const MAX_CAPABILITY_BYTES: usize = 64;

/// Builds the relay HTTP router exposing `/health`, `/ws/agent`, and `/ws/client`.
pub fn router(state: Arc<RelayState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ws/agent", get(agent_ws))
        .route("/ws/client", get(client_ws))
        .with_state(state)
}

async fn health() -> &'static str {
    "ok"
}

async fn agent_ws(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let cfg = state.config();
    let peer = effective_peer(peer, &headers, cfg.trust_proxy, cfg.trust_proxy_header);
    ws.max_message_size(MAX_WAN_MESSAGE_BYTES + AGENT_ROUTE_TAG_BYTES)
        .max_frame_size(MAX_WAN_MESSAGE_BYTES + AGENT_ROUTE_TAG_BYTES)
        .on_upgrade(move |socket| handle_agent(socket, state, peer))
}

async fn client_ws(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let cfg = state.config();
    let peer = effective_peer(peer, &headers, cfg.trust_proxy, cfg.trust_proxy_header);
    ws.max_message_size(MAX_WAN_MESSAGE_BYTES)
        .max_frame_size(MAX_WAN_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_client(socket, state, peer))
}

/// Resolves the effective peer address used for per-IP rate limiting.
///
/// Proxy headers are honored ONLY when `trust_proxy` is enabled AND the direct
/// TCP peer is a local/private reverse-proxy address (loopback, RFC1918,
/// link-local, or IPv6 ULA). The operator selects which header to trust via
/// [`TrustedProxyHeader`] so `CF-Connecting-IP` cannot be spoofed behind
/// Caddy/nginx.
pub(crate) fn effective_peer(
    peer: SocketAddr,
    headers: &HeaderMap,
    trust_proxy: bool,
    header_mode: TrustedProxyHeader,
) -> SocketAddr {
    if !trust_proxy || !is_trusted_proxy_ip(peer.ip()) {
        return peer;
    }
    let forwarded = match header_mode {
        TrustedProxyHeader::XRealIp => parse_single_ip_header(headers, "x-real-ip")
            .or_else(|| parse_rightmost_xff(headers)),
        TrustedProxyHeader::CfConnectingIp => parse_single_ip_header(headers, "cf-connecting-ip"),
        TrustedProxyHeader::XForwardedFor => parse_rightmost_xff(headers),
    };
    match forwarded {
        Some(ip) => SocketAddr::new(ip, peer.port()),
        None => peer,
    }
}

fn is_trusted_proxy_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback() || v4.is_private() || v4.is_link_local();
            }
            let seg0 = v6.segments()[0];
            // RFC 4193 Unique Local (fc00::/7) or RFC 4291 Link-Local (fe80::/10)
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

fn parse_single_ip_header(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<IpAddr>()
        .ok()
}

fn parse_rightmost_xff(headers: &HeaderMap) -> Option<IpAddr> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .filter_map(|val| val.to_str().ok())
        .flat_map(|s| s.rsplit(','))
        .find_map(|part| part.trim().parse::<IpAddr>().ok())
}

/// Owns one connection's sink. `sink.send(...).await` backpressure stalls this
/// task, which fills the bounded outbound channel and makes the sender's
/// non-blocking `try_send` fail; the separate close watch cancels blocked
/// socket writes immediately on teardown.
async fn writer_task(
    mut rx: mpsc::Receiver<Outbound>,
    mut close_rx: watch::Receiver<bool>,
    close_tx: watch::Sender<bool>,
    mut sink: SplitSink<WebSocket, Message>,
) {
    let mut slow_writes: u64 = 0;
    'outer: loop {
        if *close_rx.borrow() {
            break;
        }
        let outbound = tokio::select! {
            biased;
            changed = close_rx.changed() => {
                let _ = changed;
                break;
            }
            message = rx.recv() => match message {
                Some(message) => message,
                None => break,
            },
        };
        let is_close = matches!(outbound, Outbound::Close);
        // Payload size before conversion: this is the number that decides
        // whether one frame can block control traffic on the shared socket.
        let size = match &outbound {
            Outbound::Text(text) => text.len(),
            Outbound::Binary(bytes) => bytes.len(),
            Outbound::Ping | Outbound::Pong(_) | Outbound::Close => 0,
        };
        let message = match outbound {
            Outbound::Text(text) => Message::Text(text.into()),
            Outbound::Binary(bytes) => Message::Binary(bytes.into()),
            Outbound::Ping => Message::Ping(Vec::new().into()),
            Outbound::Pong(payload) => Message::Pong(payload.into()),
            Outbound::Close => Message::Close(None),
        };
        let started = Instant::now();
        let send_result = tokio::select! {
            biased;
            changed = close_rx.changed() => {
                let _ = changed;
                break 'outer;
            }
            result = sink.send(message) => result,
        };
        let elapsed = started.elapsed();
        if elapsed >= SLOW_WRITE_THRESHOLD {
            slow_writes += 1;
            if slow_writes == 1 || slow_writes.is_multiple_of(100) {
                tracing::debug!(
                    bytes = size,
                    elapsed_ms = elapsed.as_millis() as u64,
                    slow_writes,
                    "relay write stalled; candidate for frame fragmentation"
                );
            }
        }
        if send_result.is_err() {
            break;
        }
        if is_close {
            break;
        }
    }
    // Keep the watch sender alive until the writer exits so `changed()` on
    // this receiver never reports a closed channel while queued frames drain.
    close_tx.send_replace(true);
    let _ = tokio::time::timeout(WRITER_CLOSE_TIMEOUT, sink.close()).await;
}

/// Waits for the next inbound frame while remaining responsive to a
/// force-close signal from the peer's queue/teardown path.
async fn next_inbound(
    inbound: &mut SplitStream<WebSocket>,
    close_rx: &mut watch::Receiver<bool>,
) -> Option<Result<Message, axum::Error>> {
    if *close_rx.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        changed = close_rx.changed() => {
            let _ = changed;
            None
        }
        message = inbound.next() => message,
    }
}

enum InboundEvent {
    Message(Result<Message, axum::Error>),
    PingTick,
    Closed,
}

fn ping_ticker(interval: Duration) -> tokio::time::Interval {
    let period = interval.max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker
}

/// Waits for the next inbound frame, a keepalive ping tick, or the idle
/// deadline. `Closed` covers peer close, force-close, read errors, and the
/// idle timeout expiring.
async fn next_inbound_keepalive(
    inbound: &mut SplitStream<WebSocket>,
    close_rx: &mut watch::Receiver<bool>,
    ping: &mut tokio::time::Interval,
    idle_deadline: tokio::time::Instant,
) -> InboundEvent {
    if *close_rx.borrow() {
        return InboundEvent::Closed;
    }
    tokio::select! {
        biased;
        changed = close_rx.changed() => {
            let _ = changed;
            InboundEvent::Closed
        }
        _ = tokio::time::sleep_until(idle_deadline) => InboundEvent::Closed,
        _ = ping.tick() => InboundEvent::PingTick,
        message = inbound.next() => match message {
            Some(message) => InboundEvent::Message(message),
            None => InboundEvent::Closed,
        },
    }
}

fn send_outbound(sender: &OutboundSender, outbound: Outbound) -> bool {
    match sender.try_send(outbound) {
        Ok(()) => true,
        Err(failure) => {
            if failure == EnqueueFailure::Full {
                sender.force_close();
            }
            false
        }
    }
}

fn send_control(sender: &OutboundSender, message: &WanControl) -> bool {
    match sender.try_control(message) {
        Ok(()) => true,
        Err(failure) => {
            if failure == EnqueueFailure::Full {
                sender.force_close();
            }
            false
        }
    }
}

fn send_error(sender: &OutboundSender, reason: &str) -> bool {
    send_control(
        sender,
        &WanControl::Error {
            reason: reason.to_string(),
        },
    )
}

fn send_claim_rejected(sender: &OutboundSender) -> bool {
    send_control(
        sender,
        &WanControl::ClaimRejected {
            reason: CLAIM_REJECTED.to_string(),
        },
    )
}

/// Constant-time comparison of the operator enrollment token.
fn token_matches(expected: &str, presented: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let expected_hash = Sha256::digest(expected.as_bytes());
    let presented_hash = Sha256::digest(presented.as_bytes());
    bool::from(expected_hash.as_slice().ct_eq(presented_hash.as_slice()))
}

struct RegistrationRequest {
    enrollment_token: String,
    device_id: String,
    public_key: String,
    name: String,
    platform: Platform,
    model: Option<String>,
    os_version: Option<String>,
    capabilities: Vec<String>,
    signature: String,
}

enum RegistrationWait {
    Candidate(RegistrationRequest),
    Rejected,
    Closed,
}

async fn wait_for_registration(
    inbound: &mut SplitStream<WebSocket>,
    close_rx: &mut watch::Receiver<bool>,
) -> RegistrationWait {
    loop {
        match next_inbound(inbound, close_rx).await {
            Some(Ok(Message::Text(text))) => {
                let text = text.as_str();
                if text.len() > MAX_WAN_CONTROL_BYTES {
                    return RegistrationWait::Rejected;
                }
                match decode_wan_control(text.as_bytes()) {
                    Some(WanControl::AgentRegister {
                        enrollment_token,
                        device_id,
                        public_key,
                        name,
                        platform,
                        model,
                        os_version,
                        capabilities,
                        signature,
                    }) => {
                        return RegistrationWait::Candidate(RegistrationRequest {
                            enrollment_token,
                            device_id,
                            public_key,
                            name,
                            platform,
                            model,
                            os_version,
                            capabilities,
                            signature,
                        });
                    }
                    _ => return RegistrationWait::Rejected,
                }
            }
            Some(Ok(Message::Binary(_))) => return RegistrationWait::Rejected,
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return RegistrationWait::Closed,
        }
    }
}

fn validate_registration(
    state: &RelayState,
    challenge: &[u8; 32],
    request: RegistrationRequest,
) -> Option<(String, String)> {
    if !token_matches(&state.config().enrollment_token, &request.enrollment_token) {
        return None;
    }
    if !is_valid_device_id(&request.device_id) {
        return None;
    }
    let public_key = decode_hex_exact::<32>(&request.public_key)?;
    let signature = decode_hex_exact::<64>(&request.signature)?;
    if device_id_from_public_key(&public_key) != request.device_id {
        return None;
    }
    if !(MIN_REGISTRATION_NAME_BYTES..=MAX_REGISTRATION_NAME_BYTES).contains(&request.name.len()) {
        return None;
    }
    if request
        .model
        .as_ref()
        .is_some_and(|value| value.len() > MAX_REGISTRATION_OPTIONAL_BYTES)
    {
        return None;
    }
    if request
        .os_version
        .as_ref()
        .is_some_and(|value| value.len() > MAX_REGISTRATION_OPTIONAL_BYTES)
    {
        return None;
    }
    if request.capabilities.len() > MAX_CAPABILITIES
        || request
            .capabilities
            .iter()
            .any(|capability| capability.len() > MAX_CAPABILITY_BYTES)
    {
        return None;
    }
    let claims = RegistrationClaims {
        device_id: &request.device_id,
        public_key: &public_key,
        name: &request.name,
        platform: request.platform,
        model: request.model.as_deref(),
        os_version: request.os_version.as_deref(),
        capabilities: &request.capabilities,
    };
    let payload = registration_payload(challenge, &claims);
    if !verify_signature(&public_key, &payload, &signature) {
        return None;
    }
    Some((request.device_id, hex_encode(&public_key)))
}

fn teardown_agent(state: &RelayState, conn_id: u64) {
    let teardown = state.unregister_agent(conn_id);
    notify_browsers(&teardown, "agent disconnected");
}

/// Sends one `SessionEnd` per browser in a teardown and closes it.
fn notify_browsers(teardown: &Teardown, reason: &str) {
    for notice in &teardown.browser_notices {
        let _ = send_control(
            &notice.sender,
            &WanControl::SessionEnd {
                session_id: notice.session_id.clone(),
                reason: reason.to_string(),
            },
        );
        notice.sender.request_close();
    }
}

/// Sends one `SessionEnd` per session in a teardown back to the agent so its
/// per-session state machine drops the matching channel.
fn notify_agent(teardown: &Teardown, reason: &str) {
    for notice in &teardown.agent_notices {
        if !send_control(
            &notice.sender,
            &WanControl::SessionEnd {
                session_id: notice.session_id.clone(),
                reason: reason.to_string(),
            },
        ) {
            notice.sender.force_close();
        }
    }
}

/// Tears down one session after forwarding from the agent toward the browser
/// failed (browser queue full or writer closed). The agent remains connected.
fn fail_browser_forward(
    state: &RelayState,
    sender: &OutboundSender,
    conn_id: u64,
    session_id: &str,
) -> bool {
    let teardown = state.teardown_session_for_agent(conn_id, session_id);
    if teardown.is_empty() {
        return true;
    }
    let mut agent_alive = true;
    for notice in &teardown.agent_notices {
        if !send_control(
            sender,
            &WanControl::SessionEnd {
                session_id: notice.session_id.clone(),
                reason: "browser disconnected".to_string(),
            },
        ) {
            agent_alive = false;
        }
    }
    notify_browsers(&teardown, "browser disconnected");
    agent_alive
}

/// Tears down the device registration and every session after forwarding from
/// the browser toward the agent failed (agent queue full or writer closed).
fn fail_agent_forward(
    state: &RelayState,
    sender: &OutboundSender,
    conn_id: u64,
    agent_tx: &OutboundSender,
) {
    agent_tx.force_close();
    let teardown = state.teardown_agent_for_client(conn_id);
    notify_browsers(&teardown, "agent disconnected");
    sender.request_close();
}

async fn handle_agent(socket: WebSocket, state: Arc<RelayState>, peer: SocketAddr) {
    let conn_id = state.next_conn_id();
    let (sink, mut inbound) = socket.split();
    let (sender, rx, mut close_rx) = OutboundSender::channel();
    tokio::spawn(writer_task(
        rx,
        close_rx.clone(),
        sender.close_sender(),
        sink,
    ));

    // Hold one per-IP connection slot for the whole handler; the guard frees it
    // on every exit path. Over the cap, reply generically and close.
    let Some(_connection) = state.try_acquire_connection(peer.ip()) else {
        let _ = send_error(&sender, REGISTRATION_REJECTED);
        sender.request_close();
        return;
    };

    let challenge = random_bytes::<32>();
    if !send_control(
        &sender,
        &WanControl::RelayChallenge {
            challenge: hex_encode(&challenge),
        },
    ) {
        return;
    }

    let request = match tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        wait_for_registration(&mut inbound, &mut close_rx),
    )
    .await
    {
        Ok(RegistrationWait::Candidate(request)) => {
            // Fixed-window per-IP registration limiter, bounded by the same
            // entry cap as the claim windows. Over the limit gets the existing
            // generic rejection.
            if !state.allow_registration_at(peer.ip(), Instant::now()) {
                let _ = send_error(&sender, REGISTRATION_REJECTED);
                sender.request_close();
                return;
            }
            request
        }
        Ok(RegistrationWait::Rejected) | Err(_) => {
            let _ = send_error(&sender, REGISTRATION_REJECTED);
            sender.request_close();
            return;
        }
        Ok(RegistrationWait::Closed) => return,
    };

    let Some((device_id, public_key)) = validate_registration(&state, &challenge, request) else {
        let _ = send_error(&sender, REGISTRATION_REJECTED);
        sender.request_close();
        return;
    };

    if let Some(replaced) =
        state.register_device(conn_id, device_id.clone(), public_key, sender.clone())
    {
        replaced.old_agent_tx.request_close();
        for notice in replaced.old_browsers {
            let _ = send_control(
                &notice.sender,
                &WanControl::SessionEnd {
                    session_id: notice.session_id,
                    reason: "agent disconnected".to_string(),
                },
            );
            notice.sender.request_close();
        }
    }
    if !send_control(
        &sender,
        &WanControl::AgentRegistered {
            device_id: device_id.clone(),
        },
    ) {
        teardown_agent(&state, conn_id);
        return;
    }

    let ping_interval = state.config().ping_interval;
    let idle_timeout = state.config().idle_timeout;
    let mut ping = ping_ticker(ping_interval);
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;

    loop {
        let message =
            match next_inbound_keepalive(&mut inbound, &mut close_rx, &mut ping, idle_deadline)
                .await
            {
                InboundEvent::Closed => break,
                InboundEvent::PingTick => {
                    if !send_outbound(&sender, Outbound::Ping) {
                        break;
                    }
                    continue;
                }
                InboundEvent::Message(Err(_)) => break,
                InboundEvent::Message(Ok(message)) => {
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    message
                }
            };
        match message {
            Message::Text(text) => {
                let text_str = text.as_str();
                if text_str.len() > MAX_WAN_CONTROL_BYTES {
                    let _ = send_error(&sender, "invalid message");
                    sender.request_close();
                    break;
                }
                match decode_wan_control(text_str.as_bytes()) {
                    Some(WanControl::OfferRegister {
                        device_id: offer_device_id,
                        code_hash,
                        permissions,
                        expires_at_ms,
                    }) => {
                        if offer_device_id == device_id
                            && state.register_offer(
                                conn_id,
                                &offer_device_id,
                                &code_hash,
                                permissions,
                                expires_at_ms,
                                now_millis(),
                            )
                        {
                            let reply = WanControl::OfferRegistered {
                                device_id: offer_device_id,
                                code_hash,
                            };
                            if !send_control(&sender, &reply) {
                                break;
                            }
                        } else if !send_error(&sender, "offer rejected") {
                            break;
                        }
                    }
                    Some(WanControl::OfferRevoke {
                        device_id: revoke_device_id,
                        code_hash,
                    }) => {
                        if revoke_device_id == device_id
                            && state.revoke_offer(conn_id, &revoke_device_id, &code_hash)
                        {
                            let reply = WanControl::OfferRevoked {
                                device_id: revoke_device_id,
                                code_hash,
                            };
                            if !send_control(&sender, &reply) {
                                break;
                            }
                        } else if !send_error(&sender, "offer rejected") {
                            break;
                        }
                    }
                    Some(WanControl::SessionActive { session_id }) => {
                        if !state.accept_session_active(conn_id, &session_id)
                            && !send_error(&sender, "invalid session")
                        {
                            break;
                        }
                    }
                    Some(WanControl::SessionEnd { session_id, reason }) => {
                        tracing::debug!(session_id, reason, "relay: agent ended the session");
                        let teardown = state.end_session_by_agent(conn_id, &session_id);
                        if teardown.is_empty() {
                            if !send_error(&sender, "invalid session") {
                                break;
                            }
                        } else {
                            notify_browsers(&teardown, &reason);
                            notify_agent(&teardown, &reason);
                        }
                    }
                    Some(WanControl::BrowserHello { session_id, .. })
                    | Some(WanControl::AgentHello { session_id, .. })
                    | Some(WanControl::BrowserFinish { session_id, .. }) => {
                        if let Some(browser_tx) =
                            state.client_tx_for_agent_session(conn_id, &session_id)
                            && !send_outbound(&browser_tx, Outbound::Text(text_str.to_string()))
                            && !fail_browser_forward(&state, &sender, conn_id, &session_id)
                        {
                            break;
                        }
                    }
                    Some(_) => {}
                    None => {
                        if !send_error(&sender, "invalid message") {
                            break;
                        }
                    }
                }
            }
            Message::Binary(bytes) => {
                if bytes.len() > MAX_WAN_MESSAGE_BYTES + AGENT_ROUTE_TAG_BYTES {
                    sender.request_close();
                    break;
                }
                if let Some((route, payload)) = state.route_agent_binary(conn_id, &bytes)
                    && !send_outbound(&route.client_tx, Outbound::Binary(payload.to_vec()))
                    && !fail_browser_forward(&state, &sender, conn_id, &route.session_id)
                {
                    break;
                }
            }
            Message::Ping(payload) => {
                if !send_outbound(&sender, Outbound::Pong(payload.to_vec())) {
                    break;
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    tracing::debug!(conn_id, "relay: agent loop ended");
    teardown_agent(&state, conn_id);
    sender.request_close();
}

async fn handle_client(socket: WebSocket, state: Arc<RelayState>, peer: SocketAddr) {
    let conn_id = state.next_conn_id();
    let (sink, mut inbound) = socket.split();
    let (sender, rx, mut close_rx) = OutboundSender::channel();
    tokio::spawn(writer_task(
        rx,
        close_rx.clone(),
        sender.close_sender(),
        sink,
    ));

    // Hold one per-IP connection slot for the whole handler; the guard frees it
    // on every exit path. Over the cap, reply generically and close.
    let Some(_connection) = state.try_acquire_connection(peer.ip()) else {
        let _ = send_claim_rejected(&sender);
        sender.request_close();
        return;
    };

    let ping_interval = state.config().ping_interval;
    let idle_timeout = state.config().idle_timeout;
    let mut ping = ping_ticker(ping_interval);
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let handshake_deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let mut paired = false;

    loop {
        let message = if paired {
            match next_inbound_keepalive(&mut inbound, &mut close_rx, &mut ping, idle_deadline)
                .await
            {
                InboundEvent::Message(Ok(message)) => {
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    message
                }
                InboundEvent::Message(Err(_)) | InboundEvent::Closed => break,
                InboundEvent::PingTick => {
                    if !send_outbound(&sender, Outbound::Ping) {
                        break;
                    }
                    continue;
                }
            }
        } else {
            let remaining =
                handshake_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                sender.request_close();
                break;
            }
            tokio::select! {
                biased;
                event = next_inbound_keepalive(&mut inbound, &mut close_rx, &mut ping, idle_deadline) => match event {
                    InboundEvent::Message(Ok(message)) => {
                        idle_deadline = tokio::time::Instant::now() + idle_timeout;
                        message
                    }
                    InboundEvent::Message(Err(_)) | InboundEvent::Closed => break,
                    InboundEvent::PingTick => {
                        if !send_outbound(&sender, Outbound::Ping) {
                            break;
                        }
                        continue;
                    }
                },
                _ = tokio::time::sleep(remaining) => {
                    sender.request_close();
                    break;
                }
            }
        };

        match message {
            Message::Text(text) => {
                let text_str = text.as_str();
                if text_str.len() > MAX_WAN_CONTROL_BYTES {
                    if !paired {
                        let _ = send_claim_rejected(&sender);
                    }
                    sender.request_close();
                    break;
                }
                if !paired {
                    match decode_wan_control(text_str.as_bytes()) {
                        Some(WanControl::Claim {
                            device_id,
                            code_hash,
                        }) => {
                            if !state.allow_claim_at(peer.ip(), &device_id, Instant::now()) {
                                if !send_claim_rejected(&sender) {
                                    break;
                                }
                                continue;
                            }
                            match state.claim(
                                conn_id,
                                &device_id,
                                &code_hash,
                                &sender,
                                now_millis(),
                            ) {
                                ClaimResult::Accepted => paired = true,
                                ClaimResult::Rejected => {
                                    if !send_claim_rejected(&sender) {
                                        break;
                                    }
                                }
                            }
                        }
                        _ => {
                            if !send_claim_rejected(&sender) {
                                break;
                            }
                        }
                    }
                } else {
                    match decode_wan_control(text_str.as_bytes()) {
                        // Only handshake messages for the browser's own
                        // session may reach the agent: with two sessions on a
                        // device, a monitor must not be able to disturb the
                        // primary's handshake by naming its session id.
                        Some(WanControl::BrowserHello { session_id, .. })
                        | Some(WanControl::BrowserFinish { session_id, .. }) => {
                            let Some(route) = state.route_for_client(conn_id) else {
                                sender.request_close();
                                break;
                            };
                            if session_id != route.session_id {
                                continue;
                            }
                            if !send_outbound(&route.agent_tx, Outbound::Text(text_str.to_string()))
                            {
                                fail_agent_forward(&state, &sender, conn_id, &route.agent_tx);
                                break;
                            }
                        }
                        Some(_) => {}
                        None => {
                            sender.request_close();
                            break;
                        }
                    }
                }
            }
            Message::Binary(bytes) => {
                if !paired {
                    let _ = send_claim_rejected(&sender);
                    sender.request_close();
                    break;
                }
                if bytes.len() > MAX_WAN_MESSAGE_BYTES {
                    sender.request_close();
                    break;
                }
                let Some(route) = state.route_for_client(conn_id) else {
                    sender.request_close();
                    break;
                };
                let payload = if route.tag_binary {
                    match tag_agent_frame(&route.session_id, &bytes) {
                        Some(tagged) => tagged,
                        None => {
                            sender.request_close();
                            break;
                        }
                    }
                } else {
                    bytes.to_vec()
                };
                if !send_outbound(&route.agent_tx, Outbound::Binary(payload)) {
                    fail_agent_forward(&state, &sender, conn_id, &route.agent_tx);
                    break;
                }
            }
            Message::Ping(payload) => {
                if !send_outbound(&sender, Outbound::Pong(payload.to_vec())) {
                    break;
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    tracing::debug!(conn_id, "relay: client loop ended");
    let teardown = state.browser_disconnected(conn_id);
    notify_agent(&teardown, "browser disconnected");
    notify_browsers(&teardown, "browser disconnected");
    sender.request_close();

    // Closing a socket that still has unread inbound data can send RST on some
    // platforms (notably Windows), discarding the final SessionEnd frame
    // before the peer reads it. Drain briefly so the close is graceful.
    let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    loop {
        match tokio::time::timeout_at(drain_deadline, inbound.next()).await {
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Err(_) => break,
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn effective_peer_ignores_proxy_headers_unless_trusted() {
        let direct: SocketAddr = "127.0.0.1:42000".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.7"));
        assert_eq!(
            effective_peer(direct, &headers, false, TrustedProxyHeader::XRealIp),
            direct
        );
    }

    #[test]
    fn effective_peer_enforces_header_mode_and_private_proxy_source() {
        let proxy: SocketAddr = "127.0.0.1:42000".parse().unwrap();
        let public_client: SocketAddr = "203.0.113.55:42000".parse().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 203.0.113.42"),
        );

        // Spoofed leading XFF entry must NOT override the rightmost proxy hop.
        assert_eq!(
            effective_peer(proxy, &headers, true, TrustedProxyHeader::XRealIp).ip(),
            "203.0.113.42".parse::<IpAddr>().unwrap()
        );

        // X-Real-IP takes priority over X-Forwarded-For in default XRealIp mode.
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.8"));
        assert_eq!(
            effective_peer(proxy, &headers, true, TrustedProxyHeader::XRealIp).ip(),
            "198.51.100.8".parse::<IpAddr>().unwrap()
        );

        // Spoofed CF-Connecting-IP MUST be ignored in default XRealIp mode (e.g. behind Caddy)!
        headers.insert("cf-connecting-ip", HeaderValue::from_static("2001:db8::1"));
        assert_eq!(
            effective_peer(proxy, &headers, true, TrustedProxyHeader::XRealIp).ip(),
            "198.51.100.8".parse::<IpAddr>().unwrap()
        );

        // Explicit CfConnectingIp mode honors CF-Connecting-IP from a private proxy.
        assert_eq!(
            effective_peer(proxy, &headers, true, TrustedProxyHeader::CfConnectingIp).ip(),
            "2001:db8::1".parse::<IpAddr>().unwrap()
        );

        // Direct public TCP peer MUST NOT be able to spoof ANY proxy header.
        assert_eq!(
            effective_peer(public_client, &headers, true, TrustedProxyHeader::XRealIp),
            public_client
        );
        assert_eq!(
            effective_peer(
                public_client,
                &headers,
                true,
                TrustedProxyHeader::CfConnectingIp
            ),
            public_client
        );
    }
}
