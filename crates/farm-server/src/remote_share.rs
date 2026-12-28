//! On-demand end-to-end encrypted (E2EE) WAN remote-share bridge.
//!
//! Bridges any USB device already attached to the local `farm-server` `Hub`
//! out through a `farm-relay` server using `device-farm-security` (Ed25519
//! identity + X25519 ephemeral key exchange + AES-GCM encrypted envelopes).
//! The relay never sees plaintext video or touch frames, and the host can
//! keep viewing/using the phone locally at the same time.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use device_farm_p2p::{
    DhtNode, HostOffer, P2pLink, P2pSession, SERVERLESS_P2P_URL, SERVERLESS_PUNCH_TIMEOUT,
    derive_session_verification_code, derive_verification_code,
    dht::{HostNotice, derive_punch_auth_key, random_nonce_hex},
    is_serverless_p2p_url,
};
use device_farm_protocol::{
    ControlMsg, Frame,
    types::StreamInfo,
    wan::{
        DEFAULT_CODE_TTL_SECS, MAX_CODE_TTL_SECS, SCOPE_CONTROL, SCOPE_VIEW, WAN_PROTOCOL_VERSION,
        WanControl, decode_wan_control, encode_wan_control, format_invite_link,
    },
};
use device_farm_security::{
    DeviceKeypair, EncryptedChannel, EphemeralSecret, HandshakeTranscript, RegistrationClaims,
    SessionKeys, agent_proof, browser_proof, decode_hex_exact, derive_session_keys,
    format_short_pairing_code, generate_short_pairing_code, hex_encode, random_bytes,
    registration_payload, short_code_hash, transcript_hash, verify_proof,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

use crate::state::{Hub, ServerCmd};

const RELAY_OP_TIMEOUT: Duration = Duration::from_secs(8);
const SERVERLESS_READY_TIMEOUT: Duration = Duration::from_secs(20);
const DHT_POLL_INTERVAL: Duration = Duration::from_millis(1_000);
const DHT_REFRESH_INTERVAL: Duration = Duration::from_secs(90);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const APPROVAL_TIMEOUT: Duration = device_farm_p2p::SERVERLESS_APPROVAL_TIMEOUT;
const PING_INTERVAL: Duration = Duration::from_secs(15);

static CRYPTO_INIT: OnceLock<()> = OnceLock::new();

#[allow(deprecated)]
fn ensure_tls_provider() {
    CRYPTO_INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Request payload for `POST /api/devices/{id}/remote-share`.
#[derive(Clone, Deserialize)]
pub struct StartRemoteShareRequest {
    #[serde(default)]
    pub relay_url: String,
    #[serde(default)]
    pub enrollment_token: String,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: u64,
    /// When `true` (default), the Host must explicitly click Accept before
    /// any incoming remote guest can connect or receive video/control.
    #[serde(default = "default_require_approval")]
    pub require_approval: bool,
}

impl fmt::Debug for StartRemoteShareRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartRemoteShareRequest")
            .field("relay_url", &self.relay_url)
            .field("enrollment_token", &"<redacted>")
            .field("scope", &self.scope)
            .field("ttl_secs", &self.ttl_secs)
            .field("require_approval", &self.require_approval)
            .finish()
    }
}

fn default_scope() -> String {
    "control".to_string()
}

fn default_ttl_secs() -> u64 {
    MAX_CODE_TTL_SECS
}

fn default_require_approval() -> bool {
    true
}

fn default_transport() -> String {
    "relay".to_string()
}

/// Public JSON status for a device's remote-share bridge.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RemoteShareStatus {
    Idle,
    Connecting {
        relay_url: String,
    },
    Waiting {
        relay_url: String,
        relay_device_id: String,
        code: String,
        invite_link: String,
        scope: String,
        expires_at_ms: u64,
    },
    ConnectingPeer,
    PendingApproval {
        relay_url: String,
        relay_device_id: String,
        scope: String,
        /// Masked or summarized peer origin (e.g. Guest IP or "Relay Guest").
        guest_hint: String,
        /// 6-digit verification code (`XXX-XXX`) bound to both peers' keys.
        verify_code: String,
        expires_at_ms: u64,
    },
    Active {
        relay_url: String,
        relay_device_id: String,
        session_id: String,
        scope: String,
        started_at_ms: u64,
        /// Active data path: `"relay"` (E2EE WebSocket) or `"p2p"` (Direct QUIC).
        #[serde(default = "default_transport")]
        transport: String,
    },
    Error {
        message: String,
    },
}

impl fmt::Debug for RemoteShareStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::Connecting { relay_url } => f
                .debug_struct("Connecting")
                .field("relay_url", relay_url)
                .finish(),
            Self::Waiting {
                relay_url,
                relay_device_id,
                scope,
                expires_at_ms,
                ..
            } => f
                .debug_struct("Waiting")
                .field("relay_url", relay_url)
                .field("relay_device_id", relay_device_id)
                .field("code", &"<redacted>")
                .field("invite_link", &"<redacted>")
                .field("scope", scope)
                .field("expires_at_ms", expires_at_ms)
                .finish(),
            Self::ConnectingPeer => f.write_str("ConnectingPeer"),
            Self::PendingApproval {
                relay_url,
                relay_device_id,
                scope,
                guest_hint,
                verify_code,
                expires_at_ms,
            } => f
                .debug_struct("PendingApproval")
                .field("relay_url", relay_url)
                .field("relay_device_id", relay_device_id)
                .field("scope", scope)
                .field("guest_hint", guest_hint)
                .field("verify_code", verify_code)
                .field("expires_at_ms", expires_at_ms)
                .finish(),
            Self::Active {
                relay_url,
                relay_device_id,
                session_id,
                scope,
                started_at_ms,
                transport,
            } => f
                .debug_struct("Active")
                .field("relay_url", relay_url)
                .field("relay_device_id", relay_device_id)
                .field("session_id", session_id)
                .field("scope", scope)
                .field("started_at_ms", started_at_ms)
                .field("transport", transport)
                .finish(),
            Self::Error { message } => f.debug_struct("Error").field("message", message).finish(),
        }
    }
}

struct ShareHandle {
    generation: u64,
    status: RemoteShareStatus,
    stop: Option<oneshot::Sender<()>>,
    approval: Option<oneshot::Sender<bool>>,
    abort: tokio::task::AbortHandle,
}

/// Manages active per-device WAN remote-share bridges on a `Hub`.
#[derive(Default)]
pub struct RemoteShareManager {
    next_gen: Mutex<u64>,
    shares: Mutex<HashMap<String, ShareHandle>>,
}

impl RemoteShareManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current remote-share status for `local_device_id`.
    pub fn status(&self, local_device_id: &str) -> RemoteShareStatus {
        let shares = self
            .shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        shares
            .get(local_device_id)
            .map(|h| h.status.clone())
            .unwrap_or(RemoteShareStatus::Idle)
    }

    /// Starts (or replaces) an E2EE remote-share bridge for `local_device_id`
    /// and waits until the one-time offer is registered (either via zero-server
    /// Mainline DHT + Direct P2P QUIC when `relay_url` is empty/`p2p://dht`, or
    /// through an operator's custom `farm-relay` server).
    pub async fn start(
        self: &Arc<Self>,
        hub: Arc<Hub>,
        local_device_id: String,
        req: StartRemoteShareRequest,
    ) -> Result<RemoteShareStatus, String> {
        ensure_tls_provider();

        let serverless = is_serverless_p2p_url(&req.relay_url);
        let (relay_base, token) = if serverless {
            (SERVERLESS_P2P_URL.to_string(), String::new())
        } else {
            let base = normalize_relay_base(&req.relay_url)?;
            let tok = req.enrollment_token.trim().to_string();
            if tok.is_empty() {
                return Err("enrollment token is required for custom relay servers".to_string());
            }
            (base, tok)
        };
        let permissions = parse_scope(&req.scope)?;
        let ttl_secs = if req.ttl_secs == 0 {
            DEFAULT_CODE_TTL_SECS
        } else {
            req.ttl_secs.clamp(30, MAX_CODE_TTL_SECS)
        };
        let Some(device) = hub.get_device(&local_device_id) else {
            return Err("unknown device".to_string());
        };
        if !matches!(
            device.status,
            device_farm_protocol::DeviceStatus::Idle | device_farm_protocol::DeviceStatus::Busy
        ) {
            return Err("device is offline".to_string());
        }

        // Stop any existing share on this device first.
        self.stop(&local_device_id);

        let generation = {
            let mut gen_lock = self
                .next_gen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *gen_lock += 1;
            *gen_lock
        };

        let (stop_tx, stop_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let manager = Arc::clone(self);
        let id_for_task = local_device_id.clone();
        let base_for_status = relay_base.clone();
        let device_name = device.name.clone();

        let require_approval = req.require_approval;
        let task = if serverless {
            tokio::spawn(async move {
                run_serverless_p2p_share(
                    manager,
                    hub,
                    id_for_task,
                    device_name,
                    generation,
                    permissions,
                    ttl_secs,
                    require_approval,
                    stop_rx,
                    ready_tx,
                )
                .await;
            })
        } else {
            tokio::spawn(async move {
                run_bridge(
                    manager,
                    hub,
                    id_for_task,
                    generation,
                    relay_base,
                    token,
                    permissions,
                    ttl_secs,
                    require_approval,
                    stop_rx,
                    ready_tx,
                )
                .await;
            })
        };

        {
            let mut shares = self
                .shares
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shares.insert(
                local_device_id.clone(),
                ShareHandle {
                    generation,
                    status: RemoteShareStatus::Connecting {
                        relay_url: base_for_status,
                    },
                    stop: Some(stop_tx),
                    approval: None,
                    abort: task.abort_handle(),
                },
            );
        }

        let wait_timeout = if serverless {
            SERVERLESS_READY_TIMEOUT
        } else {
            RELAY_OP_TIMEOUT + Duration::from_secs(2)
        };
        match tokio::time::timeout(wait_timeout, ready_rx).await {
            Ok(Ok(Ok(status))) => Ok(status),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err("remote share exited before registering code".to_string()),
            Err(_) => {
                self.stop(&local_device_id);
                if serverless {
                    Err("timed out publishing 9-digit P2P code to DHT (check UDP internet access)".to_string())
                } else {
                    Err("timed out connecting to relay server".to_string())
                }
            }
        }
    }

    /// Stops any active remote-share offer or E2EE session for `local_device_id`.
    pub fn stop(&self, local_device_id: &str) -> bool {
        let removed = {
            let mut shares = self
                .shares
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shares.remove(local_device_id)
        };
        let Some(mut handle) = removed else {
            return false;
        };
        if let Some(stop) = handle.stop.take()
            && stop.send(()).is_err()
        {
            handle.abort.abort();
        }
        true
    }

    /// Accepts (`approve = true`) or rejects (`approve = false`) an incoming
    /// remote guest waiting in [`RemoteShareStatus::PendingApproval`].
    pub fn decide(&self, local_device_id: &str, approve: bool) -> Result<(), String> {
        let mut shares = self.shares.lock().unwrap_or_else(|e| e.into_inner());
        let handle = shares
            .get_mut(local_device_id)
            .ok_or("no active remote share for this device")?;
        let tx = handle
            .approval
            .take()
            .ok_or("no incoming connection waiting for approval")?;
        // Publish the decision under the same lock as the single-use sender.
        // The worker can only advance to Active/Error after we release it.
        tx.send(approve)
            .map_err(|_| "incoming connection request already expired")?;
        handle.status = if approve {
            RemoteShareStatus::ConnectingPeer
        } else {
            RemoteShareStatus::Idle
        };
        Ok(())
    }

    fn set_pending_approval(
        &self,
        local_device_id: &str,
        generation: u64,
        status: RemoteShareStatus,
        approval_tx: oneshot::Sender<bool>,
    ) -> bool {
        let mut shares = self
            .shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = shares.get_mut(local_device_id)
            && handle.generation == generation
        {
            handle.status = status;
            handle.approval = Some(approval_tx);
            true
        } else {
            false
        }
    }

    fn set_status(&self, local_device_id: &str, generation: u64, status: RemoteShareStatus) {
        let mut shares = self
            .shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = shares.get_mut(local_device_id)
            && handle.generation == generation
        {
            if let RemoteShareStatus::Error { message } = &status {
                tracing::warn!(device_id = %local_device_id, %message, "remote share failed");
            }
            handle.status = status;
            handle.approval = None;
        }
    }

    fn clear_if_gen(&self, local_device_id: &str, generation: u64) {
        let mut shares = self
            .shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if shares
            .get(local_device_id)
            .is_some_and(|h| h.generation == generation)
        {
            shares.remove(local_device_id);
        }
    }
}

fn parse_scope(scope: &str) -> Result<u8, String> {
    match scope.trim().to_ascii_lowercase().as_str() {
        "control" => Ok(SCOPE_CONTROL),
        "view" => Ok(SCOPE_VIEW),
        other => Err(format!(
            "invalid scope {other:?} (expected control or view)"
        )),
    }
}

fn scope_name(permissions: u8) -> &'static str {
    if permissions == SCOPE_CONTROL {
        "control"
    } else {
        "view"
    }
}

fn normalize_relay_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("relay URL is required".to_string());
    }
    let lowered = trimmed.to_ascii_lowercase();
    let ws = if lowered.starts_with("https://") {
        format!("wss://{}", &trimmed[8..])
    } else if lowered.starts_with("http://") {
        format!("ws://{}", &trimmed[7..])
    } else if lowered.starts_with("wss://") || lowered.starts_with("ws://") {
        trimmed.to_string()
    } else {
        return Err("relay URL must start with wss://, ws://, https://, or http://".to_string());
    };
    let ws = ws
        .strip_suffix("/ws/agent")
        .or_else(|| ws.strip_suffix("/ws/client"))
        .unwrap_or(&ws)
        .trim_end_matches('/');
    Ok(ws.to_string())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send_control(ws: &mut Ws, msg: &WanControl) -> Result<(), String> {
    let payload = encode_wan_control(msg).map_err(|e| format!("encode control failed: {e}"))?;
    let text = String::from_utf8(payload).map_err(|e| format!("utf8 control failed: {e}"))?;
    tokio::time::timeout(RELAY_OP_TIMEOUT, ws.send(Message::Text(text)))
        .await
        .map_err(|_| "relay send timed out".to_string())?
        .map_err(|e| format!("relay send failed: {e}"))
}

async fn next_control(ws: &mut Ws, timeout: Duration) -> Result<WanControl, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let item = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| "relay response timed out".to_string())?;
        match item {
            Some(Ok(Message::Text(text))) => {
                if let Some(msg) = decode_wan_control(text.as_bytes()) {
                    return Ok(msg);
                }
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) | None => return Err("relay closed connection".to_string()),
            Some(Err(err)) => return Err(format!("relay read failed: {err}")),
            Some(Ok(_)) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_bridge(
    manager: Arc<RemoteShareManager>,
    hub: Arc<Hub>,
    local_device_id: String,
    generation: u64,
    relay_base: String,
    enrollment_token: String,
    permissions: u8,
    ttl_secs: u64,
    require_approval: bool,
    mut stop_rx: oneshot::Receiver<()>,
    ready_tx: oneshot::Sender<Result<RemoteShareStatus, String>>,
) {
    let mut ready_tx = Some(ready_tx);
    let fail = |ready: &mut Option<oneshot::Sender<Result<RemoteShareStatus, String>>>,
                mgr: &RemoteShareManager,
                msg: String| {
        if let Some(tx) = ready.take() {
            let _ = tx.send(Err(msg.clone()));
        }
        mgr.set_status(
            &local_device_id,
            generation,
            RemoteShareStatus::Error { message: msg },
        );
    };

    let Some(device) = hub.get_device(&local_device_id) else {
        fail(&mut ready_tx, &manager, "device disconnected".to_string());
        return;
    };

    let endpoint = format!("{relay_base}/ws/agent");
    let connect = tokio::time::timeout(
        RELAY_OP_TIMEOUT,
        connect_async_with_config(endpoint.as_str(), None, true),
    )
    .await;
    let mut ws = match connect {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(err)) => {
            fail(
                &mut ready_tx,
                &manager,
                format!("relay connect failed: {err}"),
            );
            return;
        }
        Err(_) => {
            fail(
                &mut ready_tx,
                &manager,
                "relay connect timed out".to_string(),
            );
            return;
        }
    };

    // 1. RelayChallenge -> AgentRegister -> AgentRegistered
    let challenge_hex = match next_control(&mut ws, RELAY_OP_TIMEOUT).await {
        Ok(WanControl::RelayChallenge { challenge }) => challenge,
        Ok(WanControl::Error { reason }) => {
            fail(&mut ready_tx, &manager, reason);
            return;
        }
        Ok(_) => {
            fail(
                &mut ready_tx,
                &manager,
                "expected relay challenge".to_string(),
            );
            return;
        }
        Err(err) => {
            fail(&mut ready_tx, &manager, err);
            return;
        }
    };
    let Some(challenge) = decode_hex_exact::<32>(&challenge_hex) else {
        fail(
            &mut ready_tx,
            &manager,
            "invalid relay challenge".to_string(),
        );
        return;
    };

    let keypair = DeviceKeypair::generate();
    let relay_device_id = keypair.device_id();
    let public_key = keypair.public_key();
    let capabilities = if permissions == SCOPE_CONTROL {
        vec!["view".to_string(), "control".to_string()]
    } else {
        vec!["view".to_string()]
    };
    let claims = RegistrationClaims {
        device_id: &relay_device_id,
        public_key: &public_key,
        name: &device.name,
        platform: device.platform,
        model: device.model.as_deref(),
        os_version: device.os_version.as_deref(),
        capabilities: &capabilities,
    };
    let payload = registration_payload(&challenge, &claims);
    let signature = keypair.sign(&payload);
    let register = WanControl::AgentRegister {
        enrollment_token,
        device_id: relay_device_id.clone(),
        public_key: hex_encode(&public_key),
        name: device.name.clone(),
        platform: device.platform,
        model: device.model.clone(),
        os_version: device.os_version.clone(),
        capabilities,
        signature: hex_encode(&signature),
    };
    if let Err(err) = send_control(&mut ws, &register).await {
        fail(&mut ready_tx, &manager, err);
        return;
    }
    match next_control(&mut ws, RELAY_OP_TIMEOUT).await {
        Ok(WanControl::AgentRegistered { device_id }) if device_id == relay_device_id => {}
        Ok(WanControl::Error { reason }) => {
            fail(
                &mut ready_tx,
                &manager,
                format!("relay rejected registration: {reason}"),
            );
            return;
        }
        Ok(_) => {
            fail(
                &mut ready_tx,
                &manager,
                "unexpected registration response".to_string(),
            );
            return;
        }
        Err(err) => {
            fail(&mut ready_tx, &manager, err);
            return;
        }
    }

    // 2. Register one-time 9-digit AnyDesk-style pairing offer
    let canonical_code = generate_short_pairing_code();
    let Some(display_code) = format_short_pairing_code(&canonical_code) else {
        fail(
            &mut ready_tx,
            &manager,
            "failed to format pairing code".to_string(),
        );
        return;
    };
    let Some(code_hash_bytes) = short_code_hash(&canonical_code) else {
        fail(
            &mut ready_tx,
            &manager,
            "failed to hash pairing code".to_string(),
        );
        return;
    };
    let code_hash = hex_encode(&code_hash_bytes);
    let expires_at_ms = now_millis().saturating_add(ttl_secs.saturating_mul(1_000));
    if let Err(err) = send_control(
        &mut ws,
        &WanControl::OfferRegister {
            device_id: relay_device_id.clone(),
            code_hash: code_hash.clone(),
            permissions,
            expires_at_ms,
        },
    )
    .await
    {
        fail(&mut ready_tx, &manager, err);
        return;
    }
    match next_control(&mut ws, RELAY_OP_TIMEOUT).await {
        Ok(WanControl::OfferRegistered { .. }) => {}
        Ok(WanControl::Error { reason }) => {
            fail(
                &mut ready_tx,
                &manager,
                format!("relay rejected offer: {reason}"),
            );
            return;
        }
        Ok(_) => {
            fail(
                &mut ready_tx,
                &manager,
                "unexpected offer response".to_string(),
            );
            return;
        }
        Err(err) => {
            fail(&mut ready_tx, &manager, err);
            return;
        }
    }

    let invite_link = format_invite_link(&relay_base, &relay_device_id, &display_code);
    let waiting_status = RemoteShareStatus::Waiting {
        relay_url: relay_base.clone(),
        relay_device_id: relay_device_id.clone(),
        code: display_code,
        invite_link,
        scope: scope_name(permissions).to_string(),
        expires_at_ms,
    };
    manager.set_status(&local_device_id, generation, waiting_status.clone());
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(waiting_status));
    }

    // 3. Wait for SessionInvite (or expiry / local stop)
    let offer_deadline = tokio::time::Instant::now() + Duration::from_secs(ttl_secs);
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;

    let session_id = loop {
        tokio::select! {
            _ = &mut stop_rx => {
                let _ = send_control(&mut ws, &WanControl::OfferRevoke {
                    device_id: relay_device_id.clone(),
                    code_hash: code_hash.clone(),
                }).await;
                let _ = ws.send(Message::Close(None)).await;
                manager.clear_if_gen(&local_device_id, generation);
                return;
            }
            _ = tokio::time::sleep_until(offer_deadline) => {
                let _ = send_control(&mut ws, &WanControl::OfferRevoke {
                    device_id: relay_device_id.clone(),
                    code_hash: code_hash.clone(),
                }).await;
                let _ = ws.send(Message::Close(None)).await;
                manager.clear_if_gen(&local_device_id, generation);
                return;
            }
            _ = ping.tick() => {
                if ws.send(Message::Ping(Vec::new())).await.is_err() {
                    manager.clear_if_gen(&local_device_id, generation);
                    return;
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(WanControl::SessionInvite { session_id, permissions: invite_perm }) = decode_wan_control(text.as_bytes()) {
                            if invite_perm == permissions {
                                break session_id;
                            }
                            let _ = send_control(&mut ws, &WanControl::SessionEnd {
                                session_id,
                                reason: "scope mismatch".to_string(),
                            }).await;
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = ws.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        manager.clear_if_gen(&local_device_id, generation);
                        return;
                    }
                    _ => {}
                }
            }
        }
    };

    // 4. E2EE handshake: BrowserHello -> AgentHello -> BrowserFinish -> SessionActive
    let Some((mut channel, auth_key)) = complete_handshake(
        &mut ws,
        &relay_device_id,
        &public_key,
        &session_id,
        permissions,
        &canonical_code,
        &mut stop_rx,
    )
    .await
    else {
        let _ = send_control(
            &mut ws,
            &WanControl::SessionEnd {
                session_id,
                reason: "handshake failed".to_string(),
            },
        )
        .await;
        let _ = ws.send(Message::Close(None)).await;
        manager.clear_if_gen(&local_device_id, generation);
        return;
    };

    // 4b. Host explicit Accept / Reject confirmation before streaming video or
    // accepting remote touch input.
    if require_approval {
        let verify_code = derive_session_verification_code(&auth_key);
        let (approval_tx, mut approval_rx) = oneshot::channel();
        let expires_at_ms = now_millis().saturating_add(APPROVAL_TIMEOUT.as_millis() as u64);
        if !manager.set_pending_approval(
            &local_device_id,
            generation,
            RemoteShareStatus::PendingApproval {
                relay_url: relay_base.clone(),
                relay_device_id: relay_device_id.clone(),
                scope: scope_name(permissions).to_string(),
                guest_hint: "Relay Guest".to_string(),
                verify_code,
                expires_at_ms,
            },
            approval_tx,
        ) {
            let _ = ws.send(Message::Close(None)).await;
            return;
        }
        let approval_deadline = tokio::time::Instant::now() + APPROVAL_TIMEOUT;
        let approved = loop {
            tokio::select! {
                _ = &mut stop_rx => break false,
                _ = tokio::time::sleep_until(approval_deadline) => {
                    let _ = send_control(&mut ws, &WanControl::SessionEnd {
                        session_id: session_id.clone(),
                        reason: "host approval timed out".to_string(),
                    }).await;
                    let _ = ws.send(Message::Close(None)).await;
                    manager.set_status(
                        &local_device_id,
                        generation,
                        RemoteShareStatus::Error {
                            message: "Incoming connection request timed out (no response from host)".to_string(),
                        },
                    );
                    return;
                }
                decision = &mut approval_rx => {
                    break matches!(decision, Ok(true));
                }
                _ = ping.tick() => {
                    if ws.send(Message::Ping(Vec::new())).await.is_err() {
                        break false;
                    }
                }
                incoming = ws.next() => {
                    match incoming {
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Binary(envelope))) => {
                            // Keep the AEAD inbound sequence counter in sync if the
                            // guest already started sending benign frames (e.g.
                            // ViewerStats), while strictly discarding the plaintext
                            // until the Host explicitly clicks Accept.
                            if channel.open(&envelope).is_err() {
                                break false;
                            }
                        }
                        Some(Ok(Message::Text(text))) => {
                            if matches!(
                                decode_wan_control(text.as_bytes()),
                                Some(WanControl::SessionEnd { .. } | WanControl::Error { .. })
                            ) {
                                break false;
                            }
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break false,
                        _ => {}
                    }
                }
            }
        };
        if !approved {
            let _ = send_control(
                &mut ws,
                &WanControl::SessionEnd {
                    session_id,
                    reason: "host rejected connection".to_string(),
                },
            )
            .await;
            let _ = ws.send(Message::Close(None)).await;
            manager.clear_if_gen(&local_device_id, generation);
            return;
        }
    }

    if send_control(
        &mut ws,
        &WanControl::SessionActive {
            session_id: session_id.clone(),
        },
    )
    .await
    .is_err()
    {
        manager.clear_if_gen(&local_device_id, generation);
        return;
    }

    let Some(mut lease) = hub.bridge_lease(&local_device_id) else {
        let _ = send_control(
            &mut ws,
            &WanControl::SessionEnd {
                session_id,
                reason: "device offline".to_string(),
            },
        )
        .await;
        manager.clear_if_gen(&local_device_id, generation);
        return;
    };

    let started_at_ms = now_millis();
    let set_transport = |mgr: &RemoteShareManager, transport: &str| {
        mgr.set_status(
            &local_device_id,
            generation,
            RemoteShareStatus::Active {
                relay_url: relay_base.clone(),
                relay_device_id: relay_device_id.clone(),
                session_id: session_id.clone(),
                scope: scope_name(permissions).to_string(),
                started_at_ms,
                transport: transport.to_string(),
            },
        );
    };
    set_transport(&manager, "relay");

    // Send initial StreamInfo + cached GOP + request fresh keyframe so video
    // starts instantaneously on the remote viewer over the relay WebSocket.
    let stream_info = Frame::StreamInfo(StreamInfo {
        device_id: relay_device_id.clone(),
        session_id: session_id.clone(),
        screen_width: lease.device.screen_width,
        screen_height: lease.device.screen_height,
        codec: lease.codec.clone(),
    });
    if seal_and_send(&mut ws, &mut channel, &stream_info)
        .await
        .is_err()
    {
        manager.clear_if_gen(&local_device_id, generation);
        return;
    }
    for cached in &lease.cached_video {
        if seal_and_send(&mut ws, &mut channel, cached).await.is_err() {
            manager.clear_if_gen(&local_device_id, generation);
            return;
        }
    }
    let _ = lease
        .control_tx
        .try_send(ServerCmd::Raw(Frame::KeyframeReq));

    // Kick off Make-Before-Break Direct P2P preparation in the background so
    // initial Relay video is never delayed by STUN or UDP hole-punching.
    let mut p2p_prep_rx: Option<oneshot::Receiver<Result<P2pSession, String>>> =
        if device_farm_p2p::is_p2p_enabled() {
            let (tx, rx) = oneshot::channel();
            let relay_for_p2p = relay_base.clone();
            tokio::spawn(async move {
                let _ = tx.send(P2pSession::prepare(Some(&relay_for_p2p), true).await);
            });
            Some(rx)
        } else {
            None
        };
    let mut p2p_session: Option<P2pSession> = None;
    let mut peer_p2p_offer: Option<(Vec<String>, String)> = None;
    let mut p2p_upgrade_rx: Option<oneshot::Receiver<Result<P2pLink, String>>> = None;
    let mut p2p_link: Option<P2pLink> = None;

    // 5. Pump encrypted bidirectional frames until stopped, closed, or device disconnects.
    loop {
        tokio::select! {
            _ = &mut stop_rx => {
                let _ = send_control(&mut ws, &WanControl::SessionEnd {
                    session_id: session_id.clone(),
                    reason: "host stopped sharing".to_string(),
                }).await;
                break;
            }
            _ = ping.tick() => {
                if ws.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
            prep = async {
                match p2p_prep_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            }, if p2p_prep_rx.is_some() => {
                p2p_prep_rx = None;
                if let Ok(Ok(session)) = prep {
                    let offer = Frame::control(ControlMsg::P2pOffer {
                        candidates: session.candidates().to_vec(),
                        cert_sha256: session.cert_sha256().to_string(),
                    });
                    if seal_and_send(&mut ws, &mut channel, &offer).await.is_err() {
                        break;
                    }
                    if let Some((peer_cands, peer_cert_sha256)) = peer_p2p_offer.take() {
                        p2p_upgrade_rx = Some(spawn_host_p2p_upgrade(
                            session,
                            peer_cands,
                            peer_cert_sha256,
                            auth_key,
                        ));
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
                match upgraded {
                    Ok(Ok(mut link)) => {
                        let peer = link.peer_addr();
                        if link.send_media(&stream_info).await.is_ok() {
                            let switch = Frame::control(ControlMsg::P2pSwitch { active: true });
                            if seal_and_send(&mut ws, &mut channel, &switch).await.is_err() {
                                break;
                            }
                            let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                            tracing::info!(
                                device_id = %local_device_id,
                                %peer,
                                "remote share upgraded to Direct P2P (QUIC)"
                            );
                            p2p_link = Some(link);
                            set_transport(&manager, "p2p");
                        } else {
                            link.close();
                        }
                    }
                    Ok(Err(reason)) => {
                        tracing::debug!(
                            device_id = %local_device_id,
                            %reason,
                            "Direct P2P unavailable; continuing over E2EE relay"
                        );
                    }
                    Err(_) => {}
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
                        forward_guest_frame(&lease.control_tx, permissions, frame);
                    }
                    None => {
                        tracing::info!(
                            device_id = %local_device_id,
                            "Direct P2P link dropped; falling back seamlessly to E2EE relay"
                        );
                        p2p_link = None;
                        set_transport(&manager, "relay");
                        let fallback = Frame::control(ControlMsg::P2pSwitch { active: false });
                        if seal_and_send(&mut ws, &mut channel, &fallback).await.is_err() {
                            break;
                        }
                        let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                    }
                }
            }
            video = lease.video_rx.recv() => {
                match video {
                    Ok(frame) => {
                        let mut fell_back = false;
                        if let Some(link) = p2p_link.as_mut()
                            && link.send_media(&frame).await.is_err()
                        {
                            p2p_link = None;
                            fell_back = true;
                        }
                        if fell_back {
                            tracing::info!(
                                device_id = %local_device_id,
                                "Direct P2P video send failed; falling back seamlessly to E2EE relay"
                            );
                            set_transport(&manager, "relay");
                            let fallback = Frame::control(ControlMsg::P2pSwitch { active: false });
                            if seal_and_send(&mut ws, &mut channel, &fallback).await.is_err() {
                                break;
                            }
                            let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                        }
                        if p2p_link.is_none()
                            && seal_and_send(&mut ws, &mut channel, &frame).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _ = send_control(&mut ws, &WanControl::SessionEnd {
                            session_id: session_id.clone(),
                            reason: "device disconnected".to_string(),
                        }).await;
                        break;
                    }
                }
            }
            log_line = lease.log_rx.recv() => {
                if let Ok(line) = log_line {
                    let frame = Frame::DeviceLog(line);
                    if let Some(link) = p2p_link.as_mut()
                        && link.send_media(&frame).await.is_err()
                    {
                        p2p_link = None;
                        set_transport(&manager, "relay");
                        let fallback = Frame::control(ControlMsg::P2pSwitch { active: false });
                        if seal_and_send(&mut ws, &mut channel, &fallback).await.is_err() {
                            break;
                        }
                        let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                    }
                    if p2p_link.is_none()
                        && seal_and_send(&mut ws, &mut channel, &frame).await.is_err()
                    {
                        break;
                    }
                }
            }
            dev_msg = lease.dev_rx.recv() => {
                if let Ok(msg) = dev_msg {
                    let frame = Frame::control(msg);
                    if let Some(link) = p2p_link.as_mut()
                        && link.send_control(&frame).await.is_err()
                    {
                        p2p_link = None;
                        set_transport(&manager, "relay");
                        let fallback = Frame::control(ControlMsg::P2pSwitch { active: false });
                        if seal_and_send(&mut ws, &mut channel, &fallback).await.is_err() {
                            break;
                        }
                        let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                    }
                    if p2p_link.is_none()
                        && seal_and_send(&mut ws, &mut channel, &frame).await.is_err()
                    {
                        break;
                    }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Binary(envelope))) => {
                        let Ok(plaintext) = channel.open(&envelope) else {
                            let _ = send_control(&mut ws, &WanControl::SessionEnd {
                                session_id: session_id.clone(),
                                reason: "decrypt failed".to_string(),
                            }).await;
                            break;
                        };
                        let Some(frame) = Frame::decode(&plaintext) else {
                            continue;
                        };
                        if let Frame::ControlFrame(ref payload) = frame
                            && let Ok(ControlMsg::P2pOffer {
                                candidates,
                                cert_sha256,
                            }) = serde_json::from_slice::<ControlMsg>(&payload.json)
                        {
                            if p2p_link.is_none()
                                && p2p_upgrade_rx.is_none()
                                && cert_sha256.len() == 64
                                && cert_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                            {
                                if let Some(session) = p2p_session.take() {
                                    p2p_upgrade_rx = Some(spawn_host_p2p_upgrade(
                                        session,
                                        candidates,
                                        cert_sha256,
                                        auth_key,
                                    ));
                                } else {
                                    peer_p2p_offer = Some((candidates, cert_sha256));
                                }
                            }
                            continue;
                        }
                        forward_guest_frame(&lease.control_tx, permissions, frame);
                    }
                    Some(Ok(Message::Text(text))) => {
                        if matches!(
                            decode_wan_control(text.as_bytes()),
                            Some(WanControl::SessionEnd { .. } | WanControl::Error { .. })
                        ) {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = ws.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }

    if let Some(link) = p2p_link {
        link.close();
    }
    let _ = ws.send(Message::Close(None)).await;
    manager.clear_if_gen(&local_device_id, generation);
}

/// Zero-server Direct P2P remote share using BitTorrent Mainline DHT (BEP-44)
/// for encrypted 9-digit rendezvous + UPnP/STUN + mutually certificate-pinned
/// (mTLS) QUIC with explicit Host Accept/Reject confirmation.
#[allow(clippy::too_many_arguments)]
async fn run_serverless_p2p_share(
    manager: Arc<RemoteShareManager>,
    hub: Arc<Hub>,
    local_device_id: String,
    device_name: String,
    generation: u64,
    permissions: u8,
    ttl_secs: u64,
    require_approval: bool,
    mut stop_rx: oneshot::Receiver<()>,
    ready_tx: oneshot::Sender<Result<RemoteShareStatus, String>>,
) {
    let mut ready_tx = Some(ready_tx);
    let fail = |mgr: &RemoteShareManager,
                tx: &mut Option<oneshot::Sender<Result<RemoteShareStatus, String>>>,
                msg: String| {
        mgr.set_status(
            &local_device_id,
            generation,
            RemoteShareStatus::Error {
                message: msg.clone(),
            },
        );
        if let Some(ch) = tx.take() {
            let _ = ch.send(Err(msg));
        }
    };

    // 1. Prepare local UDP socket, Host-only UPnP port mapping, STUN reflexive
    //    address, and ephemeral TLS 1.3 QUIC certificate.
    let p2p_session = match P2pSession::prepare_serverless(true).await {
        Ok(session) => session,
        Err(err) => {
            fail(&manager, &mut ready_tx, format!("P2P setup failed: {err}"));
            return;
        }
    };
    if p2p_session.candidates().is_empty() {
        fail(
            &manager,
            &mut ready_tx,
            "could not discover any local or public UDP address for P2P".to_string(),
        );
        return;
    }

    // 2. Join the distributed Mainline DHT and publish the encrypted HostOffer.
    let dht = match DhtNode::global() {
        Ok(node) => node,
        Err(err) => {
            fail(&manager, &mut ready_tx, err);
            return;
        }
    };
    if !dht.ensure_bootstrapped().await {
        fail(
            &manager,
            &mut ready_tx,
            "could not reach P2P DHT network (check UDP internet access)".to_string(),
        );
        return;
    }

    let raw_code = generate_short_pairing_code();
    let display_code =
        format_short_pairing_code(&raw_code).unwrap_or_else(|| raw_code.clone());
    let host_nonce = random_nonce_hex();
    let relay_device_id = format!("p2p-{}", &host_nonce[..8.min(host_nonce.len())]);
    let expires_at_ms = now_millis().saturating_add(ttl_secs * 1000);
    let mut offer = HostOffer {
        v: 1,
        n: host_nonce.clone(),
        c: p2p_session.candidates().to_vec(),
        fp: p2p_session.cert_sha256().to_string(),
        s: scope_name(permissions).to_string(),
        d: device_name.clone(),
        heartbeats: true,
        exp: expires_at_ms,
        tb: 0,
    };

    let bucket = match dht.publish_host_offer(&raw_code, &offer).await {
        Ok(bucket) => bucket,
        Err(err) => {
            fail(&manager, &mut ready_tx, err);
            return;
        }
    };
    offer.tb = bucket;

    let waiting = RemoteShareStatus::Waiting {
        relay_url: SERVERLESS_P2P_URL.to_string(),
        relay_device_id: relay_device_id.clone(),
        code: display_code,
        invite_link: format!("od://p2p/{raw_code}"),
        scope: scope_name(permissions).to_string(),
        expires_at_ms,
    };
    manager.set_status(&local_device_id, generation, waiting.clone());
    if let Some(ch) = ready_tx.take() {
        let _ = ch.send(Ok(waiting));
    }

    tracing::info!(
        device_id = %local_device_id,
        candidate_count = p2p_session.candidates().len(),
        "serverless Direct P2P 9-digit offer published to Mainline DHT"
    );
    tracing::debug!(
        device_id = %local_device_id,
        candidates = ?p2p_session.candidates(),
        "serverless Direct P2P local candidates"
    );

    // Keep the advertised UDP mapping open while the user shares the code
    // and reviews the request. Drop this future before QUIC owns the socket.
    let mut keepalive = Box::pin(p2p_session.keep_mapping_alive());
    // 3. Poll DHT for the Guest's encrypted answer until matched, stopped, or expired.
    let mut poll_tick = tokio::time::interval(DHT_POLL_INTERVAL);
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut refresh_tick = tokio::time::interval(DHT_REFRESH_INTERVAL);
    refresh_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    refresh_tick.tick().await; // consume immediate first tick

    let deadline = tokio::time::Instant::now() + Duration::from_secs(ttl_secs);
    let guest_answer = loop {
        tokio::select! {
            _ = &mut keepalive => unreachable!(),
            _ = &mut stop_rx => {
                manager.clear_if_gen(&local_device_id, generation);
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                manager.set_status(
                    &local_device_id,
                    generation,
                    RemoteShareStatus::Error {
                        message: "9-digit P2P code expired".to_string(),
                    },
                );
                return;
            }
            _ = refresh_tick.tick() => {
                let _ = dht.publish_host_offer(&raw_code, &offer).await;
            }
            _ = poll_tick.tick() => {
                if let Ok(Some(answer)) = dht.fetch_guest_answer(&raw_code, &host_nonce, Some(bucket)).await {
                    break answer;
                }
            }
        }
    };

    let notices = match dht.notices(&raw_code, &guest_answer) {
        Ok(channel) => channel,
        Err(err) => {
            fail(&manager, &mut ready_tx, err);
            return;
        }
    };
    notices.prepare_publish();
    let mut heartbeats = Box::pin(notices.clone().send_heartbeats());

    // 3b. Host explicit Accept / Reject confirmation before hole-punching or
    // accepting the Guest's mTLS QUIC connection.
    if require_approval {
        let verify_code = derive_verification_code(
            &raw_code,
            &host_nonce,
            &guest_answer.gn,
            p2p_session.cert_sha256(),
            &guest_answer.fp,
        )
        .unwrap_or_else(|_| "000-000".to_string());
        let guest_hint = summarize_guest_hint(&guest_answer.c);
        let (approval_tx, approval_rx) = oneshot::channel();
        let approval_expires = now_millis().saturating_add(APPROVAL_TIMEOUT.as_millis() as u64);
        if !manager.set_pending_approval(
            &local_device_id,
            generation,
            RemoteShareStatus::PendingApproval {
                relay_url: SERVERLESS_P2P_URL.to_string(),
                relay_device_id: relay_device_id.clone(),
                scope: scope_name(permissions).to_string(),
                guest_hint,
                verify_code,
                expires_at_ms: approval_expires,
            },
            approval_tx,
        ) {
            notices.notify(HostNotice::Cancelled);
            return;
        }
        let approved = tokio::select! {
            _ = &mut heartbeats => unreachable!(),
            _ = &mut keepalive => unreachable!(),
            _ = &mut stop_rx => {
                notices.notify(HostNotice::Cancelled);
                manager.clear_if_gen(&local_device_id, generation);
                return;
            }
            _ = tokio::time::sleep(APPROVAL_TIMEOUT) => {
                notices.notify(HostNotice::ApprovalExpired);
                manager.set_status(
                    &local_device_id,
                    generation,
                    RemoteShareStatus::Error {
                        message: "Incoming connection request timed out (no response from host)".to_string(),
                    },
                );
                return;
            }
            decision = approval_rx => decision,
        };
        if !matches!(approved, Ok(true)) {
            notices.notify(if approved.is_err() {
                HostNotice::Cancelled
            } else {
                HostNotice::Declined
            });
            tracing::info!(
                device_id = %local_device_id,
                "host rejected incoming serverless P2P connection"
            );
            manager.clear_if_gen(&local_device_id, generation);
            return;
        }
    }

    drop(keepalive);

    // 4. Derive session-unique hole-punch auth key and establish Direct mTLS QUIC link.
    let auth_key = match derive_punch_auth_key(&raw_code, &host_nonce, &guest_answer.gn) {
        Ok(k) => k,
        Err(err) => {
            notices.notify(HostNotice::ConnectionFailed);
            manager.set_status(
                &local_device_id,
                generation,
                RemoteShareStatus::Error { message: err },
            );
            return;
        }
    };

    let mut link = match tokio::select! {
        _ = &mut heartbeats => unreachable!(),
        _ = &mut stop_rx => {
            notices.notify(HostNotice::Cancelled);
            manager.clear_if_gen(&local_device_id, generation);
            return;
        }
        res = p2p_session.upgrade_as_host_with_timeout(
            &guest_answer.c,
            &guest_answer.fp,
            auth_key,
            SERVERLESS_PUNCH_TIMEOUT,
        ) => res,
    } {
        Ok(link) => link,
        Err(err) => {
            notices.notify(if err == device_farm_p2p::punch::TIMEOUT_ERROR {
                HostNotice::UdpTimeout
            } else {
                HostNotice::ConnectionFailed
            });
            manager.set_status(
                &local_device_id,
                generation,
                RemoteShareStatus::Error {
                    message: format!(
                        "Direct P2P failed ({err}). Check VPN/WARP and UDP on both networks. Retry with a new code or use a Custom Relay Server."
                    ),
                },
            );
            return;
        }
    };

    drop(heartbeats);
    // 5. Acquire concurrent device lease and stream directly over pinned QUIC.
    let Some(mut lease) = hub.bridge_lease(&local_device_id) else {
        link.close();
        manager.clear_if_gen(&local_device_id, generation);
        return;
    };

    let session_id = format!("p2p-{}", &guest_answer.gn[..8.min(guest_answer.gn.len())]);
    let started_at_ms = now_millis();
    manager.set_status(
        &local_device_id,
        generation,
        RemoteShareStatus::Active {
            relay_url: SERVERLESS_P2P_URL.to_string(),
            relay_device_id: relay_device_id.clone(),
            session_id: session_id.clone(),
            scope: scope_name(permissions).to_string(),
            started_at_ms,
            transport: "p2p".to_string(),
        },
    );

    let peer = link.peer_addr();
    tracing::info!(
        device_id = %local_device_id,
        %peer,
        "serverless Direct P2P QUIC session active"
    );

    let stream_info = Frame::StreamInfo(StreamInfo {
        device_id: relay_device_id.clone(),
        session_id: session_id.clone(),
        screen_width: lease.device.screen_width,
        screen_height: lease.device.screen_height,
        codec: lease.codec.clone(),
    });
    if link.send_media(&stream_info).await.is_err() {
        link.close();
        manager.clear_if_gen(&local_device_id, generation);
        return;
    }
    for cached in &lease.cached_video {
        if link.send_media(cached).await.is_err() {
            link.close();
            manager.clear_if_gen(&local_device_id, generation);
            return;
        }
    }
    let _ = lease
        .control_tx
        .try_send(ServerCmd::Raw(Frame::KeyframeReq));

    loop {
        tokio::select! {
            _ = &mut stop_rx => break,
            incoming = link.recv() => {
                match incoming {
                    Some(frame) => forward_guest_frame(&lease.control_tx, permissions, frame),
                    None => break,
                }
            }
            video = lease.video_rx.recv() => {
                match video {
                    Ok(frame) => {
                        if link.send_media(&frame).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = lease.control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            log_line = lease.log_rx.recv() => {
                if let Ok(line) = log_line
                    && link.send_media(&Frame::DeviceLog(line)).await.is_err()
                {
                    break;
                }
            }
            dev_msg = lease.dev_rx.recv() => {
                if let Ok(msg) = dev_msg
                    && link.send_control(&Frame::control(msg)).await.is_err()
                {
                    break;
                }
            }
        }
    }

    link.close();
    manager.clear_if_gen(&local_device_id, generation);
}

fn summarize_guest_hint(candidates: &[String]) -> String {
    for raw in candidates {
        if let Ok(addr) = raw.parse::<std::net::SocketAddr>() {
            let ip = addr.ip();
            if !ip.is_loopback() && !ip.is_unspecified() {
                return ip.to_string();
            }
        }
    }
    "Remote peer".to_string()
}

fn spawn_host_p2p_upgrade(
    session: P2pSession,
    peer_candidates: Vec<String>,
    guest_cert_sha256: String,
    auth_key: [u8; 32],
) -> oneshot::Receiver<Result<P2pLink, String>> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(
            session
                .upgrade_as_host(&peer_candidates, &guest_cert_sha256, auth_key)
                .await,
        );
    });
    rx
}

fn forward_guest_frame(
    control_tx: &tokio::sync::mpsc::Sender<ServerCmd>,
    permissions: u8,
    frame: Frame,
) {
    match &frame {
        Frame::KeyframeReq => {
            let _ = control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
        }
        Frame::ControlFrame(_) => match frame.decode_control() {
            Some(ControlMsg::ViewerStats { .. }) => {
                let _ = control_tx.try_send(ServerCmd::Raw(frame));
            }
            Some(ControlMsg::DevSettingRequest { .. }) if permissions == SCOPE_CONTROL => {
                let _ = control_tx.try_send(ServerCmd::Raw(frame));
            }
            _ => {
                // Strictly drop InstallAppRequest, Acquire, Release, Register,
                // and any other privileged control messages from WAN guests.
            }
        },
        Frame::InputEvent(_)
        | Frame::KeyEvent(_)
        | Frame::TextInput(_)
        | Frame::AppCommand { .. }
            if permissions == SCOPE_CONTROL =>
        {
            let _ = control_tx.try_send(ServerCmd::Raw(frame));
        }
        _ => {}
    }
}

async fn seal_and_send(
    ws: &mut Ws,
    channel: &mut EncryptedChannel,
    frame: &Frame,
) -> Result<(), ()> {
    let plaintext = frame.encode();
    let envelope = channel.seal(&plaintext).map_err(|_| ())?;
    tokio::time::timeout(RELAY_OP_TIMEOUT, ws.send(Message::Binary(envelope)))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn complete_handshake(
    ws: &mut Ws,
    relay_device_id: &str,
    device_public_key: &[u8; 32],
    session_id: &str,
    permissions: u8,
    canonical_code: &str,
    stop_rx: &mut oneshot::Receiver<()>,
) -> Option<(EncryptedChannel, [u8; 32])> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let (browser_pub_hex, browser_nonce_hex) = loop {
        tokio::select! {
            _ = &mut *stop_rx => return None,
            msg = next_control(ws, deadline.saturating_duration_since(tokio::time::Instant::now())) => {
                match msg {
                    Ok(WanControl::BrowserHello { session_id: sid, ephemeral_public_key, nonce })
                        if sid == session_id => break (ephemeral_public_key, nonce),
                    Ok(WanControl::SessionEnd { .. } | WanControl::Error { .. }) | Err(_) => return None,
                    Ok(_) => {}
                }
            }
        }
    };

    let (hello, keys, hash) = prepare_agent_hello(
        relay_device_id,
        device_public_key,
        session_id,
        permissions,
        canonical_code,
        &browser_pub_hex,
        &browser_nonce_hex,
    )
    .ok()?;
    send_control(ws, &hello).await.ok()?;

    let proof_hex = loop {
        tokio::select! {
            _ = &mut *stop_rx => return None,
            msg = next_control(ws, deadline.saturating_duration_since(tokio::time::Instant::now())) => {
                match msg {
                    Ok(WanControl::BrowserFinish { session_id: sid, proof })
                        if sid == session_id => break proof,
                    Ok(WanControl::SessionEnd { .. } | WanControl::Error { .. }) | Err(_) => return None,
                    Ok(_) => {}
                }
            }
        }
    };

    let expected = browser_proof(&keys.auth, &hash);
    let actual = decode_hex_exact::<32>(&proof_hex)?;
    if !verify_proof(&expected, &actual) {
        return None;
    }
    Some((EncryptedChannel::new_agent(&keys), keys.auth))
}

fn prepare_agent_hello(
    device_id: &str,
    device_public_key: &[u8; 32],
    session_id: &str,
    permissions: u8,
    canonical_code: &str,
    browser_public_key_hex: &str,
    browser_nonce_hex: &str,
) -> Result<(WanControl, SessionKeys, [u8; 32]), ()> {
    let session_id_bytes = decode_hex_exact::<16>(session_id).ok_or(())?;
    let browser_public_key = decode_hex_exact::<65>(browser_public_key_hex).ok_or(())?;
    let browser_nonce = decode_hex_exact::<32>(browser_nonce_hex).ok_or(())?;

    let ephemeral = EphemeralSecret::generate();
    let agent_public_key = ephemeral.public_key_bytes();
    let agent_nonce = random_bytes::<32>();
    let shared_secret = ephemeral
        .shared_secret(&browser_public_key)
        .map_err(|_| ())?;
    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id: session_id_bytes,
        device_id: device_id.to_string(),
        permissions,
        device_public_key: *device_public_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let keys = derive_session_keys(&shared_secret, canonical_code, &transcript).map_err(|_| ())?;
    let hash = transcript_hash(&transcript);
    let proof = agent_proof(&keys.auth, &hash);
    let hello = WanControl::AgentHello {
        session_id: session_id.to_string(),
        ephemeral_public_key: hex_encode(&agent_public_key),
        nonce: hex_encode(&agent_nonce),
        proof: hex_encode(&proof),
    };
    Ok((hello, keys, hash))
}
