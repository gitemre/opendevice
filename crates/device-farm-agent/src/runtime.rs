//! Host agent runtime: per-device relay connections, pairing offers, and
//! end-to-end encrypted browser sessions.

use crate::{
    AgentConfig, AgentError, DeviceBackend, DeviceDescriptor, android::validate_apk_path,
    keystore::load_or_create_keypair_with,
};
use device_farm_protocol::{
    Frame, Platform,
    wan::{
        DEFAULT_CODE_TTL_SECS, MAX_CODE_TTL_SECS, SCOPE_VIEW, WAN_PROTOCOL_VERSION, WanControl,
        decode_wan_control, encode_wan_control, is_valid_scope,
    },
};
use device_farm_security::{
    DeviceKeypair, EncryptedChannel, EphemeralSecret, HandshakeTranscript, RegistrationClaims,
    SessionKeys, agent_proof, browser_proof, decode_hex_exact, derive_session_keys,
    format_pairing_code, generate_canonical_pairing_code, hex_encode, pairing_code_hash,
    random_bytes, registration_payload, transcript_hash, verify_proof,
};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config, tungstenite::Message,
};

type AgentWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Relay socket wrapper that bounds every outbound send with the configured
/// send timeout. A timed-out send means the caller must drop the connection
/// and reconnect.
struct WanSocket {
    ws: AgentWs,
    send_timeout: Duration,
}

impl WanSocket {
    fn new(ws: AgentWs, send_timeout: Duration) -> Self {
        Self { ws, send_timeout }
    }

    async fn send(&mut self, message: Message) -> Result<(), ()> {
        match tokio::time::timeout(self.send_timeout, self.ws.send(message)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(()),
        }
    }

    async fn next(&mut self) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
        self.ws.next().await
    }
}

/// Sleeps until `deadline`, or forever when there is no deadline.
async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

const COMMAND_CHANNEL_CAPACITY: usize = 16;
const INBOUND_QUEUE_CAPACITY: usize = 64;
const RELAY_TIMEOUT: Duration = Duration::from_secs(5);

/// Serialized local admin status for all attached devices.
#[derive(Debug, Clone, Serialize)]
pub struct AgentSnapshot {
    pub relay_url: String,
    pub devices: Vec<DeviceStatusView>,
}

/// Serialized local admin status for one device.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceStatusView {
    pub device_id: String,
    pub name: String,
    pub platform: Platform,
    pub relay_connected: bool,
    pub pending_offer_expires_at_ms: Option<u64>,
    /// First (primary) established session.
    pub active_session: Option<ActiveSessionView>,
    /// Second, read-only monitor established alongside the primary.
    pub monitor_session: Option<ActiveSessionView>,
}

/// Serialized active-session summary. `scope` is `"view"` or `"control"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveSessionView {
    pub session_id: String,
    pub scope: String,
}

/// A newly issued one-time pairing code. `code` is the grouped display form.
#[derive(Clone, Serialize)]
pub struct IssuedCode {
    pub device_id: String,
    pub code: String,
    pub scope: String,
    pub expires_at_ms: u64,
}

impl fmt::Debug for IssuedCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedCode")
            .field("device_id", &self.device_id)
            .field("code", &"<redacted>")
            .field("scope", &self.scope)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

#[derive(Clone)]
struct PendingOffer {
    code_hash: String,
    canonical_code: String,
    permissions: u8,
    expires_at_ms: u64,
}

#[derive(Clone)]
struct ActiveSessionInfo {
    session_id: String,
    permissions: u8,
}

struct DeviceState {
    relay_connected: bool,
    connection_generation: u64,
    pending_offer: Option<PendingOffer>,
    /// Established sessions in start order: the primary first, then at most
    /// one monitor. The relay enforces the count.
    active_sessions: Vec<ActiveSessionInfo>,
}

struct DeviceShared {
    state: Mutex<DeviceState>,
}

impl DeviceShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(DeviceState {
                relay_connected: false,
                connection_generation: 0,
                pending_offer: None,
                active_sessions: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, DeviceState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn connected_generation(&self) -> Option<u64> {
        let state = self.lock();
        state.relay_connected.then_some(state.connection_generation)
    }

    fn mark_connected(&self) -> u64 {
        let mut state = self.lock();
        state.connection_generation = state.connection_generation.wrapping_add(1);
        state.relay_connected = true;
        state.pending_offer = None;
        state.active_sessions.clear();
        state.connection_generation
    }

    fn clear_local_state(&self) {
        let mut state = self.lock();
        state.pending_offer = None;
        state.active_sessions.clear();
    }

    fn mark_disconnected(&self) {
        let mut state = self.lock();
        state.relay_connected = false;
        state.pending_offer = None;
        state.active_sessions.clear();
    }

    fn pending_offer(&self) -> Option<PendingOffer> {
        self.lock().pending_offer.clone()
    }

    fn set_pending_offer(&self, offer: PendingOffer) {
        self.lock().pending_offer = Some(offer);
    }

    fn take_pending_offer(&self) -> Option<PendingOffer> {
        self.lock().pending_offer.take()
    }

    fn clear_pending_offer(&self) {
        self.lock().pending_offer = None;
    }

    fn add_active_session(&self, info: ActiveSessionInfo) {
        self.lock().active_sessions.push(info);
    }

    fn remove_active_session(&self, session_id: &str) {
        self.lock()
            .active_sessions
            .retain(|session| session.session_id != session_id);
    }

    fn clear_active_sessions(&self) {
        self.lock().active_sessions.clear();
    }

    fn status_view(&self, device_id: &str, name: &str, platform: Platform) -> DeviceStatusView {
        let now = now_millis();
        let mut state = self.lock();
        if state
            .pending_offer
            .as_ref()
            .is_some_and(|offer| offer.expires_at_ms <= now)
        {
            state.pending_offer = None;
        }
        let session_view = |active: &ActiveSessionInfo| ActiveSessionView {
            session_id: active.session_id.clone(),
            scope: scope_name(active.permissions).to_string(),
        };
        DeviceStatusView {
            device_id: device_id.to_string(),
            name: name.to_string(),
            platform,
            relay_connected: state.relay_connected,
            pending_offer_expires_at_ms: state.pending_offer.as_ref().map(|o| o.expires_at_ms),
            active_session: state.active_sessions.first().map(session_view),
            monitor_session: state.active_sessions.get(1).map(session_view),
        }
    }
}

enum DeviceCommand {
    CreateCode {
        expected_generation: u64,
        permissions: u8,
        ttl_secs: u64,
        reply: oneshot::Sender<Result<IssuedCode, AgentError>>,
    },
    Revoke {
        reply: oneshot::Sender<()>,
    },
    Shutdown,
}

struct DeviceHandle {
    stable_key: String,
    device_id: String,
    name: String,
    platform: Platform,
    shared: Arc<DeviceShared>,
    backend: Arc<dyn DeviceBackend>,
    commands: mpsc::Sender<DeviceCommand>,
    abort: tokio::task::AbortHandle,
    op_lock: tokio::sync::Mutex<()>,
    /// Serializes APK installs per device so concurrent requests queue
    /// instead of interleaving adb installs on the same device. The guard is
    /// owned by the blocking install task, so a cancelled admin request does
    /// not release the lock while adb is still running.
    install_lock: Arc<tokio::sync::Mutex<()>>,
}

/// Live host-agent runtime with one reconnecting relay task per device.
pub struct AgentRuntime {
    config: AgentConfig,
    endpoint: String,
    relay_url: String,
    devices: RwLock<Vec<Arc<DeviceHandle>>>,
}

impl AgentRuntime {
    /// Loads device keys and starts one reconnecting outbound WSS task per
    /// backend device.
    pub fn start(
        config: AgentConfig,
        backends: Vec<Arc<dyn DeviceBackend>>,
    ) -> Result<Self, AgentError> {
        crate::tls::ensure_crypto_provider();
        let relay_url = config.relay_url.clone();
        let endpoint = format!("{}/ws/agent", config.relay_url.trim_end_matches('/'));
        let mut seen_device_ids = HashSet::new();
        let mut prepared = Vec::with_capacity(backends.len());

        for backend in backends {
            let descriptor = backend.descriptor();
            let keypair = load_or_create_keypair_with(
                config.secret_store.as_ref(),
                &config.data_dir,
                &descriptor.stable_key,
            )?;
            let device_id = keypair.device_id();
            if !seen_device_ids.insert(device_id.clone()) {
                return Err(AgentError::Internal(
                    "duplicate device id in agent configuration".to_string(),
                ));
            }
            let stable_key = descriptor.stable_key.clone();
            let name = descriptor.name.clone();
            let platform = descriptor.platform;
            let shared = Arc::new(DeviceShared::new());
            let (commands, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
            let context = DeviceContext {
                device_id: device_id.clone(),
                keypair,
                descriptor,
                backend: backend.clone(),
                shared: shared.clone(),
            };
            prepared.push((
                stable_key, device_id, name, platform, shared, backend, commands, context,
                command_rx,
            ));
        }

        let mut devices = Vec::with_capacity(prepared.len());
        for (
            stable_key,
            device_id,
            name,
            platform,
            shared,
            backend,
            commands,
            context,
            command_rx,
        ) in prepared
        {
            let task = tokio::spawn(run_device_loop(
                config.clone(),
                endpoint.clone(),
                context,
                command_rx,
            ));
            devices.push(Arc::new(DeviceHandle {
                stable_key,
                device_id,
                name,
                platform,
                shared,
                backend,
                commands,
                abort: task.abort_handle(),
                op_lock: tokio::sync::Mutex::new(()),
                install_lock: Arc::new(tokio::sync::Mutex::new(())),
            }));
        }

        Ok(Self {
            config,
            endpoint,
            relay_url,
            devices: RwLock::new(devices),
        })
    }

    /// Dynamically attaches a newly discovered device (idempotent by `stable_key`).
    pub fn attach_device(&self, backend: Arc<dyn DeviceBackend>) -> Result<String, AgentError> {
        let descriptor = backend.descriptor();
        {
            let guard = self
                .devices
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = guard
                .iter()
                .find(|device| device.stable_key == descriptor.stable_key)
            {
                return Ok(existing.device_id.clone());
            }
        }
        let keypair = load_or_create_keypair_with(
            self.config.secret_store.as_ref(),
            &self.config.data_dir,
            &descriptor.stable_key,
        )?;
        let device_id = keypair.device_id();
        let mut guard = self
            .devices
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard
            .iter()
            .find(|device| device.stable_key == descriptor.stable_key)
        {
            return Ok(existing.device_id.clone());
        }
        if guard.iter().any(|device| device.device_id == device_id) {
            return Err(AgentError::Internal(
                "duplicate device id in agent configuration".to_string(),
            ));
        }
        let stable_key = descriptor.stable_key.clone();
        let name = descriptor.name.clone();
        let platform = descriptor.platform;
        let shared = Arc::new(DeviceShared::new());
        let (commands, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let context = DeviceContext {
            device_id: device_id.clone(),
            keypair,
            descriptor,
            backend: backend.clone(),
            shared: shared.clone(),
        };
        let task = tokio::spawn(run_device_loop(
            self.config.clone(),
            self.endpoint.clone(),
            context,
            command_rx,
        ));
        guard.push(Arc::new(DeviceHandle {
            stable_key,
            device_id: device_id.clone(),
            name,
            platform,
            shared,
            backend,
            commands,
            abort: task.abort_handle(),
            op_lock: tokio::sync::Mutex::new(()),
            install_lock: Arc::new(tokio::sync::Mutex::new(())),
        }));
        Ok(device_id)
    }

    /// Detaches an unplugged device by `stable_key`, ending its active sessions
    /// and stopping its reconnect loop.
    pub fn detach_device_by_stable_key(&self, stable_key: &str) -> bool {
        let removed = {
            let mut guard = self
                .devices
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .iter()
                .position(|d| d.stable_key == stable_key)
                .map(|idx| guard.swap_remove(idx))
        };
        let Some(handle) = removed else {
            return false;
        };
        if handle.commands.try_send(DeviceCommand::Shutdown).is_err() {
            handle.abort.abort();
        }
        true
    }

    /// Lists `(stable_key, platform)` pairs for all currently attached devices.
    pub fn attached_devices(&self) -> Vec<(String, Platform)> {
        let guard = self
            .devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .map(|device| (device.stable_key.clone(), device.platform))
            .collect()
    }

    fn find_device(&self, device_id: &str) -> Result<Arc<DeviceHandle>, AgentError> {
        let guard = self
            .devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .find(|device| device.device_id == device_id)
            .cloned()
            .ok_or(AgentError::UnknownDevice)
    }

    /// Returns a local status snapshot of the runtime.
    pub fn snapshot(&self) -> AgentSnapshot {
        let guard = self
            .devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        AgentSnapshot {
            relay_url: self.relay_url.clone(),
            devices: guard
                .iter()
                .map(|device| {
                    device
                        .shared
                        .status_view(&device.device_id, &device.name, device.platform)
                })
                .collect(),
        }
    }

    /// Issues a one-time pairing code for a device and registers its hash with
    /// the relay.
    pub async fn create_code(
        &self,
        device_id: &str,
        scope: u8,
        ttl_secs: Option<u64>,
    ) -> Result<IssuedCode, AgentError> {
        let device = self.find_device(device_id)?;
        if !is_valid_scope(scope) {
            return Err(AgentError::InvalidScope);
        }
        let ttl_secs = ttl_secs.unwrap_or(DEFAULT_CODE_TTL_SECS);
        if ttl_secs == 0 || ttl_secs > MAX_CODE_TTL_SECS {
            return Err(AgentError::InvalidTtl);
        }

        let _operation = device.op_lock.lock().await;
        let generation = device
            .shared
            .connected_generation()
            .ok_or(AgentError::RelayUnavailable)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        device
            .commands
            .send(DeviceCommand::CreateCode {
                expected_generation: generation,
                permissions: scope,
                ttl_secs,
                reply: reply_tx,
            })
            .await
            .map_err(|_| AgentError::RelayUnavailable)?;
        reply_rx.await.map_err(|_| AgentError::RelayUnavailable)?
    }

    /// Revokes any pending offer and ends any pending or active session for a
    /// device.
    pub async fn revoke(&self, device_id: &str) -> Result<(), AgentError> {
        let device = self.find_device(device_id)?;

        let _operation = device.op_lock.lock().await;
        if device.shared.connected_generation().is_none() {
            device.shared.clear_local_state();
            return Ok(());
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if device
            .commands
            .send(DeviceCommand::Revoke { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        } else {
            device.shared.clear_local_state();
        }
        Ok(())
    }

    /// Installs a host-local APK on one device.
    ///
    /// The path is validated up front (so an invalid request fails fast) and
    /// installs are serialized per device: concurrent requests queue on that
    /// device instead of interleaving adb installs. The adb call itself runs
    /// on the blocking pool so it never stalls the admin server.
    pub async fn install_apk(&self, device_id: &str, path: &Path) -> Result<(), AgentError> {
        let device = self.find_device(device_id)?;
        validate_apk_path(path)?;

        // The owned permit moves into the blocking task: if this future is
        // dropped (client disconnect), adb keeps running and the next install
        // still waits for it instead of overlapping on the same device.
        let install_permit = device.install_lock.clone().lock_owned().await;
        let backend = device.backend.clone();
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let _install_permit = install_permit;
            backend.install_apk(&path)
        })
        .await
        .map_err(|error| AgentError::Internal(format!("install task failed: {error}")))?
    }
}

struct DeviceContext {
    device_id: String,
    keypair: DeviceKeypair,
    descriptor: DeviceDescriptor,
    backend: Arc<dyn DeviceBackend>,
    shared: Arc<DeviceShared>,
}

/// One in-flight viewer handshake, keyed by session id in `run_connection`.
enum Phase {
    AwaitingHello {
        permissions: u8,
        /// The pairing code secret for this session, matched from the pending
        /// offer when the relay sends `SessionInvite`. It is kept here (not in
        /// the shared offer slot) so a second code can be issued while the
        /// first handshake is still running.
        canonical_code: String,
    },
    AwaitingFinish {
        permissions: u8,
        keys: SessionKeys,
        transcript_hash: [u8; 32],
    },
}

/// One established viewer channel. The agent seals every device frame once per
/// channel, so each viewer only ever sees ciphertext for its own keys.
struct ActiveSession {
    channel: EncryptedChannel,
    permissions: u8,
}

/// One `CreateCode` waiting for the relay's `OfferRegistered` ack.
struct PendingRegistration {
    offer: PendingOffer,
    issued: IssuedCode,
    reply: oneshot::Sender<Result<IssuedCode, AgentError>>,
}

enum ControlReadError {
    Timeout,
    Closed,
    Invalid,
}

/// Session routing tag for binary frames on the agent socket.
///
/// Mirrors `farm-relay`'s `AGENT_ROUTE_TAG`: `[0x02][32 ASCII hex session id]
/// [encrypted envelope]`. The relay adds the tag on the way to the agent and
/// strips it on the way to the viewer, so the viewer and the envelope format
/// are untouched. `0x02` can never start a bare envelope (`ENVELOPE_VERSION`
/// is `1`), and the tag is only used while this device has two sessions, so
/// single-session traffic (and any old agent/relay pair) is byte-for-byte
/// identical to before. Keep this parser in sync with `farm-relay`.
const SESSION_ROUTE_TAG: u8 = 0x02;
const SESSION_ROUTE_TAG_BYTES: usize = 1 + 32;

enum SessionRoute<'a> {
    Bare,
    Tagged(&'a str),
}

/// Recognizes a routing tag. Anything that is not a complete, valid tag is
/// treated as a bare opaque payload, matching the relay's parser.
fn parse_session_route(bytes: &[u8]) -> SessionRoute<'_> {
    if bytes.first() != Some(&SESSION_ROUTE_TAG) || bytes.len() < SESSION_ROUTE_TAG_BYTES {
        return SessionRoute::Bare;
    }
    let Ok(session_id) = std::str::from_utf8(&bytes[1..SESSION_ROUTE_TAG_BYTES]) else {
        return SessionRoute::Bare;
    };
    if session_id.len() != 32
        || !session_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return SessionRoute::Bare;
    }
    SessionRoute::Tagged(session_id)
}

fn tag_session_envelope(session_id: &str, envelope: Vec<u8>) -> Option<Vec<u8>> {
    if session_id.len() != 32
        || !session_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut tagged = Vec::with_capacity(SESSION_ROUTE_TAG_BYTES + envelope.len());
    tagged.push(SESSION_ROUTE_TAG);
    tagged.extend_from_slice(session_id.as_bytes());
    tagged.extend_from_slice(&envelope);
    Some(tagged)
}

/// Awaits the next device frame, or forever when no capture is running.
async fn recv_opt(rx: Option<&mut mpsc::Receiver<Frame>>) -> Option<Frame> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Reserves space in the device inbound queue, or forever when no capture is
/// running. Reserving keeps a slow backend from blocking the whole loop.
async fn reserve_opt(tx: Option<&mpsc::Sender<Frame>>) -> Option<mpsc::Permit<'_, Frame>> {
    match tx {
        Some(tx) => tx.reserve().await.ok(),
        None => std::future::pending().await,
    }
}

async fn run_device_loop(
    config: AgentConfig,
    endpoint: String,
    context: DeviceContext,
    mut command_rx: mpsc::Receiver<DeviceCommand>,
) {
    let initial_backoff = config.reconnect_initial;
    let max_backoff = config.reconnect_max.max(initial_backoff);
    let mut backoff = initial_backoff;

    loop {
        match connect_and_register(&endpoint, &config, &context).await {
            Ok(ws) => {
                backoff = initial_backoff;
                let generation = context.shared.mark_connected();
                let keep_running =
                    run_connection(ws, &config, &context, generation, &mut command_rx).await;
                context.shared.mark_disconnected();
                if !keep_running {
                    break;
                }
                if !sleep_with_commands(backoff, &context.shared, &mut command_rx).await {
                    break;
                }
                backoff = next_backoff(backoff, max_backoff);
            }
            Err(error) => {
                tracing::debug!(
                    device_id = %context.device_id,
                    error = %error,
                    "relay connection attempt failed"
                );
                if !sleep_with_commands(backoff, &context.shared, &mut command_rx).await {
                    break;
                }
                backoff = next_backoff(backoff, max_backoff);
            }
        }
    }
}

fn next_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max)
}

async fn sleep_with_commands(
    duration: Duration,
    shared: &DeviceShared,
    command_rx: &mut mpsc::Receiver<DeviceCommand>,
) -> bool {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return true,
            command = command_rx.recv() => match command {
                None | Some(DeviceCommand::Shutdown) => return false,
                Some(DeviceCommand::CreateCode { reply, .. }) => {
                    let _ = reply.send(Err(AgentError::RelayUnavailable));
                }
                Some(DeviceCommand::Revoke { reply }) => {
                    shared.clear_local_state();
                    let _ = reply.send(());
                }
            }
        }
    }
}

/// Connects the relay WebSocket and registers this device.
///
/// `endpoint` may use `ws://` or `wss://`. TLS support comes from the
/// workspace `tokio-tungstenite` `rustls-tls-webpki-roots` feature, so
/// `wss://` works without system OpenSSL (webpki roots are bundled).
/// Automated tests only exercise plain `ws://` endpoints.
async fn connect_and_register(
    endpoint: &str,
    config: &AgentConfig,
    context: &DeviceContext,
) -> Result<WanSocket, String> {
    let (ws, _) = tokio::time::timeout(
        RELAY_TIMEOUT,
        connect_async_with_config(endpoint, None, true),
    )
    .await
    .map_err(|_| "relay connect timed out".to_string())?
    .map_err(|error| format!("relay connect failed: {error}"))?;
    let mut ws = WanSocket::new(ws, config.send_timeout);

    let challenge_hex = match next_control(&mut ws, RELAY_TIMEOUT).await {
        Ok(WanControl::RelayChallenge { challenge }) => challenge,
        Ok(_) => return Err("expected relay challenge".to_string()),
        Err(_) => return Err("failed to read relay challenge".to_string()),
    };
    let challenge = decode_hex_exact::<32>(&challenge_hex)
        .ok_or_else(|| "invalid relay challenge".to_string())?;

    let public_key = context.keypair.public_key();
    let claims = RegistrationClaims {
        device_id: &context.device_id,
        public_key: &public_key,
        name: &context.descriptor.name,
        platform: context.descriptor.platform,
        model: context.descriptor.model.as_deref(),
        os_version: context.descriptor.os_version.as_deref(),
        capabilities: &context.descriptor.capabilities,
    };
    let payload = registration_payload(&challenge, &claims);
    let signature = context.keypair.sign(&payload);
    let register = WanControl::AgentRegister {
        enrollment_token: config.enrollment_token.clone(),
        device_id: context.device_id.clone(),
        public_key: hex_encode(&public_key),
        name: context.descriptor.name.clone(),
        platform: context.descriptor.platform,
        model: context.descriptor.model.clone(),
        os_version: context.descriptor.os_version.clone(),
        capabilities: context.descriptor.capabilities.clone(),
        signature: hex_encode(&signature),
    };
    send_control(&mut ws, &register)
        .await
        .map_err(|_| "failed to send registration".to_string())?;

    match next_control(&mut ws, RELAY_TIMEOUT).await {
        Ok(WanControl::AgentRegistered { device_id }) if device_id == context.device_id => Ok(ws),
        Ok(WanControl::Error { reason }) => Err(format!("relay rejected registration: {reason}")),
        Ok(_) => Err("unexpected registration response".to_string()),
        Err(_) => Err("registration response failed".to_string()),
    }
}

/// Runs one relay connection until it drops. Returns true to reconnect.
///
/// This loop owns the relay socket and multiplexes up to two sessions: one
/// primary plus one read-only monitor (enforced by the relay). Each session
/// has its own handshake phase and `EncryptedChannel`; the device capture is
/// started for the first session and shared by all of them.
async fn run_connection(
    mut ws: WanSocket,
    config: &AgentConfig,
    context: &DeviceContext,
    generation: u64,
    command_rx: &mut mpsc::Receiver<DeviceCommand>,
) -> bool {
    let mut phases: HashMap<String, Phase> = HashMap::new();
    let mut phase_started: HashMap<String, tokio::time::Instant> = HashMap::new();
    let mut sessions: HashMap<String, ActiveSession> = HashMap::new();
    let mut registrations: HashMap<String, (PendingRegistration, tokio::time::Instant)> =
        HashMap::new();
    // The shared device capture. The backend session outlives any single
    // viewer, so these are owned by the connection, not by a session.
    let mut capture_outbound: Option<mpsc::Receiver<Frame>> = None;
    let mut capture_inbound: Option<mpsc::Sender<Frame>> = None;
    let mut capture_cancel: Option<oneshot::Sender<()>> = None;
    // Viewer frames waiting for space in the device inbound queue.
    let mut pending_inbound: VecDeque<Frame> = VecDeque::new();
    // A late-joining monitor missed the one-shot StreamInfo; keep it to replay.
    let mut last_stream_info: Option<device_farm_protocol::StreamInfo> = None;

    let idle_timeout = config.socket_idle_timeout;
    let handshake_timeout = config.handshake_timeout;
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;

    loop {
        // Earliest handshake or offer-registration deadline, if any.
        let handshake_deadline = phases
            .keys()
            .filter_map(|id| {
                phase_started
                    .get(id)
                    .map(|start| *start + handshake_timeout)
            })
            .min();
        let registration_deadline = registrations
            .values()
            .map(|(_, started)| *started + RELAY_TIMEOUT)
            .min();
        let deadline = match (handshake_deadline, registration_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };

        tokio::select! {
            command = command_rx.recv() => {
                let Some(command) = command else {
                    // Host shutting down: end every session, then exit.
                    let ids: HashSet<String> =
                        sessions.keys().chain(phases.keys()).cloned().collect();
                    for id in ids {
                        let _ = send_session_end(&mut ws, &id, "host shutting down").await;
                    }
                    context.shared.clear_local_state();
                    return false;
                };
                match command {
                    DeviceCommand::Shutdown => {
                        let ids: HashSet<String> =
                            sessions.keys().chain(phases.keys()).cloned().collect();
                        for id in ids {
                            let _ = send_session_end(&mut ws, &id, "device detached").await;
                        }
                        if let Some(cancel) = capture_cancel.take() {
                            let _ = cancel.send(());
                        }
                        context.shared.clear_local_state();
                        return false;
                    }
                    DeviceCommand::CreateCode {
                        expected_generation,
                        permissions,
                        ttl_secs,
                        reply,
                    } => {
                        // A second code is only useful for a monitor: one
                        // session may already exist, but it must be a view
                        // scope, and no handshake or offer may be in flight.
                        let busy = !phases.is_empty()
                            || !registrations.is_empty()
                            || sessions.len() >= 2
                            || (sessions.len() == 1 && permissions != SCOPE_VIEW);
                        if expected_generation != generation {
                            let _ = reply.send(Err(AgentError::RelayUnavailable));
                        } else if busy {
                            let _ = reply.send(Err(AgentError::Busy));
                        } else {
                            match begin_offer(
                                &mut ws,
                                context,
                                permissions,
                                ttl_secs,
                                reply,
                                &mut registrations,
                            )
                            .await
                            {
                                Ok(()) => {}
                                Err(()) => {
                                    context.shared.clear_local_state();
                                    return true;
                                }
                            }
                        }
                    }
                    DeviceCommand::Revoke { reply } => {
                        let ids: HashSet<String> =
                            sessions.keys().chain(phases.keys()).cloned().collect();
                        for id in ids {
                            if send_session_end(&mut ws, &id, "revoked").await.is_err() {
                                context.shared.clear_local_state();
                                let _ = reply.send(());
                                return true;
                            }
                        }
                        phases.clear();
                        phase_started.clear();
                        sessions.clear();
                        context.shared.clear_active_sessions();

                        let mut hashes = Vec::new();
                        for (hash, (registration, _)) in registrations.drain() {
                            hashes.push(hash);
                            let _ = registration.reply.send(Err(AgentError::Busy));
                        }
                        if let Some(offer) = context.shared.take_pending_offer() {
                            hashes.push(offer.code_hash);
                        }
                        if revoke_offers(&mut ws, &context.device_id, &hashes).await.is_err() {
                            context.shared.clear_local_state();
                            let _ = reply.send(());
                            return true;
                        }
                        let _ = reply.send(());
                    }
                }
                // Command handling performs socket I/O; treat it as activity.
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
            }
            incoming = ws.next(), if pending_inbound.len() < INBOUND_QUEUE_CAPACITY => {
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Some(message) = decode_wan_control(text.as_bytes()) else {
                            tracing::debug!(device_id = %context.device_id, "ignored malformed relay control");
                            continue;
                        };
                        match message {
                            WanControl::SessionInvite {
                                session_id,
                                permissions,
                            } => {
                                if phases.contains_key(&session_id)
                                    || sessions.contains_key(&session_id)
                                {
                                    continue;
                                }
                                let matching = context.shared.pending_offer().filter(|offer| {
                                    offer.permissions == permissions
                                        && offer.expires_at_ms > now_millis()
                                });
                                match matching {
                                    Some(offer) => {
                                        context.shared.clear_pending_offer();
                                        phases.insert(
                                            session_id.clone(),
                                            Phase::AwaitingHello {
                                                permissions,
                                                canonical_code: offer.canonical_code,
                                            },
                                        );
                                        phase_started
                                            .insert(session_id, tokio::time::Instant::now());
                                    }
                                    None => {
                                        context.shared.clear_pending_offer();
                                        if send_session_end(
                                            &mut ws,
                                            &session_id,
                                            "no matching offer",
                                        )
                                        .await
                                        .is_err()
                                        {
                                            context.shared.clear_local_state();
                                            return true;
                                        }
                                    }
                                }
                            }
                            WanControl::BrowserHello {
                                session_id,
                                ephemeral_public_key,
                                nonce,
                            } => {
                                let Some(phase) = phases.remove(&session_id) else {
                                    continue;
                                };
                                let Phase::AwaitingHello {
                                    permissions,
                                    canonical_code,
                                } = phase
                                else {
                                    phases.insert(session_id.clone(), phase);
                                    if send_session_end(
                                        &mut ws,
                                        &session_id,
                                        "handshake failed",
                                    )
                                    .await
                                    .is_err()
                                    {
                                        context.shared.clear_local_state();
                                        return true;
                                    }
                                    continue;
                                };
                                let device_public_key = context.keypair.public_key();
                                match prepare_agent_hello(
                                    &context.device_id,
                                    &device_public_key,
                                    &session_id,
                                    permissions,
                                    &canonical_code,
                                    &ephemeral_public_key,
                                    &nonce,
                                ) {
                                    Ok((hello, keys, hash)) => {
                                        if send_control(&mut ws, &hello).await.is_err() {
                                            context.shared.clear_local_state();
                                            return true;
                                        }
                                        phases.insert(
                                            session_id,
                                            Phase::AwaitingFinish {
                                                permissions,
                                                keys,
                                                transcript_hash: hash,
                                            },
                                        );
                                    }
                                    Err(()) => {
                                        phase_started.remove(&session_id);
                                        if send_session_end(
                                            &mut ws,
                                            &session_id,
                                            "handshake failed",
                                        )
                                        .await
                                        .is_err()
                                        {
                                            context.shared.clear_local_state();
                                            return true;
                                        }
                                    }
                                }
                            }
                            WanControl::BrowserFinish { session_id, proof } => {
                                let Some(phase) = phases.remove(&session_id) else {
                                    continue;
                                };
                                let Phase::AwaitingFinish {
                                    permissions,
                                    keys,
                                    transcript_hash,
                                } = phase
                                else {
                                    phases.insert(session_id.clone(), phase);
                                    let _ = send_session_end(
                                        &mut ws,
                                        &session_id,
                                        "handshake failed",
                                    )
                                    .await;
                                    continue;
                                };
                                let expected = browser_proof(&keys.auth, &transcript_hash);
                                let verified = decode_hex_exact::<32>(&proof)
                                    .is_some_and(|actual| verify_proof(&expected, &actual));
                                if !verified {
                                    phase_started.remove(&session_id);
                                    if send_session_end(
                                        &mut ws,
                                        &session_id,
                                        "handshake failed",
                                    )
                                    .await
                                    .is_err()
                                    {
                                        context.shared.clear_local_state();
                                        return true;
                                    }
                                    continue;
                                }

                                phase_started.remove(&session_id);
                                let channel = EncryptedChannel::new_agent(&keys);
                                sessions.insert(
                                    session_id.clone(),
                                    ActiveSession {
                                        channel,
                                        permissions,
                                    },
                                );
                                context.shared.add_active_session(ActiveSessionInfo {
                                    session_id: session_id.clone(),
                                    permissions,
                                });
                                let active_message = WanControl::SessionActive {
                                    session_id: session_id.clone(),
                                };
                                if send_control(&mut ws, &active_message).await.is_err() {
                                    sessions.remove(&session_id);
                                    context.shared.remove_active_session(&session_id);
                                    context.shared.clear_local_state();
                                    return true;
                                }
                                // A monitor joins an already-running stream: replay
                                // the one-shot StreamInfo with its own session id and
                                // ask for a keyframe. A view session may only ever send
                                // that frame, so it is safe to do on its behalf.
                                if permissions == SCOPE_VIEW && sessions.len() > 1 {
                                    if let Some(mut info) = last_stream_info.clone() {
                                        info.session_id = session_id.clone();
                                        let plaintext = Frame::StreamInfo(info).encode();
                                        if let Some(session) = sessions.get_mut(&session_id)
                                            && let Ok(envelope) = session.channel.seal(&plaintext)
                                        {
                                            let message = if sessions.len() > 1 {
                                                tag_session_envelope(&session_id, envelope)
                                            } else {
                                                Some(envelope)
                                            };
                                            if let Some(message) = message
                                                && ws.send(Message::Binary(message)).await.is_err()
                                            {
                                                context.shared.clear_local_state();
                                                return true;
                                            }
                                        }
                                    }
                                    if pending_inbound.len() < INBOUND_QUEUE_CAPACITY {
                                        pending_inbound.push_back(Frame::keyframe_req());
                                    }
                                }
                            }
                            WanControl::SessionEnd {
                                session_id,
                                reason: _reason,
                            } => {
                                phases.remove(&session_id);
                                phase_started.remove(&session_id);
                                if sessions.remove(&session_id).is_some() {
                                    context.shared.remove_active_session(&session_id);
                                }
                            }
                            WanControl::OfferRegistered {
                                device_id,
                                code_hash,
                            } => {
                                if device_id != context.device_id {
                                    continue;
                                }
                                if let Some((registration, _)) = registrations.remove(&code_hash) {
                                    context.shared.set_pending_offer(registration.offer);
                                    let _ = registration.reply.send(Ok(registration.issued));
                                }
                            }
                            WanControl::OfferRevoked { .. } => {}
                            WanControl::Error { reason } => {
                                tracing::debug!(device_id = %context.device_id, %reason, "relay reported an error");
                                // An Error answers the oldest pending request;
                                // fail an in-flight code issuance now instead
                                // of waiting for its timeout.
                                if let Some((_, (registration, _))) = registrations.drain().next() {
                                    let _ = registration.reply.send(Err(AgentError::RelayRejected(reason)));
                                }
                            }
                            _ => {
                                tracing::debug!(device_id = %context.device_id, "ignored unexpected relay control");
                            }
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        let (tagged, payload) = match parse_session_route(&bytes) {
                            SessionRoute::Bare => (None, &bytes[..]),
                            SessionRoute::Tagged(session_id) => (
                                Some(session_id.to_string()),
                                &bytes[SESSION_ROUTE_TAG_BYTES..],
                            ),

                        };
                        // A bare envelope can only mean one session is left:
                        // the agent starts tagging as soon as a second exists.
                        let session_id = match tagged {
                            Some(session_id) => session_id,
                            None => match sessions.len() {
                                1 => sessions.keys().next().cloned().unwrap_or_default(),
                                _ => {
                                    tracing::debug!(device_id = %context.device_id, "dropped untagged frame with multiple sessions");
                                    continue;
                                }
                            },
                        };
                        let Some(session) = sessions.get_mut(&session_id) else {
                            tracing::debug!(device_id = %context.device_id, "dropped frame for unknown session");
                            continue;
                        };
                        let permissions = session.permissions;
                        let plaintext = match session.channel.open(payload) {
                            Ok(plaintext) => plaintext,
                            Err(_) => {
                                tracing::debug!(session_id = %session_id, "encrypted browser frame failed authentication");
                                sessions.remove(&session_id);
                                context.shared.remove_active_session(&session_id);
                                if send_session_end(&mut ws, &session_id, "decryption failed")
                                    .await
                                    .is_err()
                                {
                                    context.shared.clear_local_state();
                                    return true;
                                }
                                continue;
                            }
                        };
                        let Some(frame) = Frame::decode(&plaintext) else {
                            sessions.remove(&session_id);
                            context.shared.remove_active_session(&session_id);
                            if send_session_end(&mut ws, &session_id, "invalid frame")
                                .await
                                .is_err()
                            {
                                context.shared.clear_local_state();
                                return true;
                            }
                            continue;
                        };
                        if permissions == SCOPE_VIEW && !is_view_frame_allowed(&frame) {
                            tracing::debug!(session_id = %session_id, "dropped frame in view-only session");
                            continue;
                        }
                        if !is_control_frame_allowed(&frame) {
                            tracing::warn!(
                                session_id = %session_id,
                                "dropped disallowed control/privileged frame from remote guest"
                            );
                            continue;
                        }
                        pending_inbound.push_back(frame);
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws.send(Message::Pong(payload)).await.is_err() {
                            context.shared.clear_local_state();
                            return true;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        context.shared.clear_local_state();
                        return true;
                    }
                }
            }
            frame = recv_opt(capture_outbound.as_mut()), if capture_outbound.is_some() => {
                match frame {
                    Some(frame) => {
                        let encoded = frame.encode();
                        let ids: Vec<String> = sessions.keys().cloned().collect();
                        // Decide once per batch: a seal failure below removes
                        // a session, but the relay must keep seeing tags until
                        // it processes that SessionEnd.
                        let tagged = sessions.len() > 1;
                        if let Frame::StreamInfo(info) = &frame {
                            last_stream_info = Some(info.clone());
                        }
                        for id in ids {
                            let Some(session) = sessions.get_mut(&id) else {
                                continue;
                            };
                            // Each viewer sees its own session id even though
                            // the capture was started by the first session.
                            let plaintext = match &frame {
                                Frame::StreamInfo(info) => {
                                    let mut info = info.clone();
                                    info.session_id = id.clone();
                                    Frame::StreamInfo(info).encode()
                                }
                                _ => encoded.clone(),
                            };
                            let envelope = match session.channel.seal(&plaintext) {
                                Ok(envelope) => envelope,
                                Err(_) => {
                                    sessions.remove(&id);
                                    context.shared.remove_active_session(&id);
                                    let _ = send_session_end(&mut ws, &id, "frame too large").await;
                                    continue;
                                }
                            };
                            let message = if tagged {
                                match tag_session_envelope(&id, envelope) {
                                    Some(envelope) => envelope,
                                    None => {
                                        sessions.remove(&id);
                                        context.shared.remove_active_session(&id);
                                        let _ = send_session_end(&mut ws, &id, "invalid session")
                                            .await;
                                        continue;
                                    }
                                }
                            } else {
                                envelope
                            };
                            if ws.send(Message::Binary(message)).await.is_err() {
                                context.shared.clear_local_state();
                                return true;
                            }
                        }
                    }
                    None => {
                        let ids: Vec<String> = sessions.keys().cloned().collect();
                        for id in &ids {
                            context.shared.remove_active_session(id);
                            let _ = send_session_end(&mut ws, id, "session ended").await;
                        }
                        sessions.clear();
                    }
                }
            }
            permit = reserve_opt(capture_inbound.as_ref()), if !pending_inbound.is_empty() => {
                match permit {
                    Some(permit) => {
                        if let Some(frame) = pending_inbound.pop_front() {
                            permit.send(frame);
                        }
                    }
                    None => {
                        let ids: Vec<String> = sessions.keys().cloned().collect();
                        for id in &ids {
                            context.shared.remove_active_session(id);
                            let _ = send_session_end(&mut ws, id, "device session ended").await;
                        }
                        sessions.clear();
                    }
                }
            }
            _ = sleep_until_opt(deadline) => {
                let now = tokio::time::Instant::now();
                let expired: Vec<String> = phases
                    .keys()
                    .filter(|id| {
                        phase_started
                            .get(*id)
                            .is_some_and(|start| *start + handshake_timeout <= now)
                    })
                    .cloned()
                    .collect();
                for id in expired {
                    phases.remove(&id);
                    phase_started.remove(&id);
                    tracing::debug!(device_id = %context.device_id, session_id = %id, "handshake timed out");
                    if send_session_end(&mut ws, &id, "handshake timed out").await.is_err() {
                        context.shared.clear_local_state();
                        return true;
                    }
                }
                let expired: Vec<String> = registrations
                    .iter()
                    .filter(|(_, (_, started))| *started + RELAY_TIMEOUT <= now)
                    .map(|(hash, _)| hash.clone())
                    .collect();
                for hash in expired {
                    if let Some((registration, _)) = registrations.remove(&hash) {
                        let _ = registration.reply.send(Err(AgentError::RelayUnavailable));
                    }
                }
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                tracing::debug!(device_id = %context.device_id, "relay socket idle; reconnecting");
                context.shared.clear_local_state();
                return true;
            }
        }

        // Start the shared capture for the first session and stop it once no
        // session is left. Done after the select so no capture field is
        // borrowed by a select branch while it is mutated here.
        if capture_outbound.is_none()
            && let Some(session_id) = sessions.keys().next().cloned()
        {
            let device_session = context
                .backend
                .start_session(&context.device_id, &session_id);
            capture_outbound = Some(device_session.outbound);
            capture_inbound = Some(device_session.inbound);
            capture_cancel = Some(device_session.cancel);
        }
        if sessions.is_empty() && capture_outbound.is_some() {
            pending_inbound.clear();
            if let Some(cancel) = capture_cancel.take() {
                let _ = cancel.send(());
            }
            capture_outbound = None;
            capture_inbound = None;
        }
    }
}

/// Generates a one-time code and asks the relay to register its offer. The
/// `OfferRegistered` ack is handled by the main loop, so the socket keeps
/// serving any active session while the admin request waits.
async fn begin_offer(
    ws: &mut WanSocket,
    context: &DeviceContext,
    permissions: u8,
    ttl_secs: u64,
    reply: oneshot::Sender<Result<IssuedCode, AgentError>>,
    registrations: &mut HashMap<String, (PendingRegistration, tokio::time::Instant)>,
) -> Result<(), ()> {
    let canonical_code = generate_canonical_pairing_code();
    let Some(display_code) = format_pairing_code(&canonical_code) else {
        let _ = reply.send(Err(AgentError::Internal(
            "failed to format pairing code".to_string(),
        )));
        return Ok(());
    };
    let Some(code_hash_bytes) = pairing_code_hash(&context.device_id, &canonical_code) else {
        let _ = reply.send(Err(AgentError::Internal(
            "failed to hash pairing code".to_string(),
        )));
        return Ok(());
    };
    let code_hash = hex_encode(&code_hash_bytes);
    let expires_at_ms = now_millis().saturating_add(ttl_secs.saturating_mul(1_000));
    let register = WanControl::OfferRegister {
        device_id: context.device_id.clone(),
        code_hash: code_hash.clone(),
        permissions,
        expires_at_ms,
    };
    if send_control(ws, &register).await.is_err() {
        let _ = reply.send(Err(AgentError::RelayUnavailable));
        return Err(());
    }
    let issued = IssuedCode {
        device_id: context.device_id.clone(),
        code: display_code,
        scope: scope_name(permissions).to_string(),
        expires_at_ms,
    };
    let offer = PendingOffer {
        code_hash: code_hash.clone(),
        canonical_code,
        permissions,
        expires_at_ms,
    };
    registrations.insert(
        code_hash,
        (
            PendingRegistration {
                offer,
                issued,
                reply,
            },
            tokio::time::Instant::now(),
        ),
    );
    Ok(())
}

/// Revokes the given offer hashes and waits briefly for the acks so a caller
/// that immediately re-claims cannot race the revoke. Any `SessionInvite`
/// that slips in is ended; unknown offers answer with `Error` and end the wait.
async fn revoke_offers(ws: &mut WanSocket, device_id: &str, hashes: &[String]) -> Result<(), ()> {
    if hashes.is_empty() {
        return Ok(());
    }
    for hash in hashes {
        let revoke = WanControl::OfferRevoke {
            device_id: device_id.to_string(),
            code_hash: hash.clone(),
        };
        send_control(ws, &revoke).await?;
    }
    let deadline = tokio::time::Instant::now() + RELAY_TIMEOUT;
    let mut remaining: HashSet<String> = hashes.iter().cloned().collect();
    while !remaining.is_empty() {
        match next_control_until(ws, deadline).await {
            Ok(WanControl::OfferRevoked { code_hash, .. }) => {
                remaining.remove(&code_hash);
            }
            Ok(WanControl::Error { .. }) => return Ok(()),
            Ok(WanControl::SessionInvite { session_id, .. }) => {
                let _ = send_session_end(ws, &session_id, "revoked").await;
            }
            Ok(_) => {}
            // Sessions are already torn down here; skip stray binary frames
            // and keep waiting for the revoke acks until the deadline.
            Err(ControlReadError::Invalid) => continue,
            Err(ControlReadError::Closed) => return Err(()),
            Err(ControlReadError::Timeout) => return Ok(()),
        }
    }
    Ok(())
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

fn is_view_frame_allowed(frame: &Frame) -> bool {
    match frame {
        Frame::KeyframeReq => true,
        // Media stats are feedback about the viewer's own pipeline, not
        // control of the device, so a view-only session may send them too.
        Frame::ControlFrame(_) => matches!(
            frame.decode_control(),
            Some(device_farm_protocol::ControlMsg::ViewerStats { .. })
        ),
        _ => false,
    }
}

/// Strict allowlist for frames arriving from a WAN remote guest even when
/// `SCOPE_CONTROL` was granted. Blocks privileged host-local control messages
/// such as `InstallAppRequest`, `Acquire`, `Release`, and `Register`.
fn is_control_frame_allowed(frame: &Frame) -> bool {
    match frame {
        Frame::KeyframeReq
        | Frame::InputEvent(_)
        | Frame::KeyEvent(_)
        | Frame::TextInput(_)
        | Frame::AppCommand { .. } => true,
        Frame::ControlFrame(_) => matches!(
            frame.decode_control(),
            Some(
                device_farm_protocol::ControlMsg::ViewerStats { .. }
                    | device_farm_protocol::ControlMsg::DevSettingRequest { .. }
            )
        ),
        _ => false,
    }
}

fn scope_name(permissions: u8) -> &'static str {
    if permissions == SCOPE_VIEW {
        "view"
    } else {
        "control"
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

async fn send_control(ws: &mut WanSocket, message: &WanControl) -> Result<(), ()> {
    let bytes = encode_wan_control(message).map_err(|_| ())?;
    let text = String::from_utf8(bytes).map_err(|_| ())?;
    ws.send(Message::Text(text)).await.map_err(|_| ())
}

/// Sends a `SessionEnd` for `session_id`. An error means the send timed out or
/// the socket closed: the stream may be left mid-frame, so the caller must
/// drop the connection and reconnect.
async fn send_session_end(ws: &mut WanSocket, session_id: &str, reason: &str) -> Result<(), ()> {
    let message = WanControl::SessionEnd {
        session_id: session_id.to_string(),
        reason: reason.to_string(),
    };
    send_control(ws, &message).await
}

async fn next_control(
    ws: &mut WanSocket,
    timeout: Duration,
) -> Result<WanControl, ControlReadError> {
    let deadline = tokio::time::Instant::now() + timeout;
    next_control_until(ws, deadline).await
}

async fn next_control_until(
    ws: &mut WanSocket,
    deadline: tokio::time::Instant,
) -> Result<WanControl, ControlReadError> {
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(ControlReadError::Timeout);
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Err(_) => return Err(ControlReadError::Timeout),
            Ok(Some(Ok(Message::Text(text)))) => {
                return decode_wan_control(text.as_bytes()).ok_or(ControlReadError::Invalid);
            }
            Ok(Some(Ok(Message::Ping(_))))
            | Ok(Some(Ok(Message::Pong(_))))
            | Ok(Some(Ok(Message::Frame(_)))) => continue,
            Ok(Some(Ok(Message::Binary(_)))) => return Err(ControlReadError::Invalid),
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => return Err(ControlReadError::Closed),
            Ok(Some(Err(_))) => return Err(ControlReadError::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_only_filter_allows_keyframe_and_media_stats() {
        assert!(is_view_frame_allowed(&Frame::keyframe_req()));
        assert!(is_view_frame_allowed(&Frame::control(
            device_farm_protocol::ControlMsg::ViewerStats(device_farm_protocol::ViewerStats {
                version: 1,
                last_pts_us: 0,
                decode_queue: 0,
                rendered_fps_x100: 0,
                dropped_frames: 0,
                queue_delay_ms: 0,
            })
        )));
        for frame in [
            Frame::tap(0.1, 0.2),
            Frame::key(device_farm_protocol::Key::Back),
            Frame::text_input("hello"),
            Frame::app_launch("com.example.app"),
            Frame::app_terminate("com.example.app"),
            Frame::control(device_farm_protocol::ControlMsg::Ping),
            Frame::device_log("log"),
            Frame::video(vec![0x65], 0, true),
            Frame::telemetry("dev".to_string(), Some(0.5), None, None),
            Frame::StreamInfo(device_farm_protocol::StreamInfo {
                device_id: "dev".to_string(),
                session_id: "sess".to_string(),
                screen_width: 1,
                screen_height: 1,
                codec: None,
            }),
        ] {
            assert!(!is_view_frame_allowed(&frame), "{frame:?}");
        }
    }

    #[test]
    fn control_frame_filter_blocks_install_and_privileged_control_messages() {
        assert!(is_control_frame_allowed(&Frame::KeyframeReq));
        assert!(is_control_frame_allowed(&Frame::input(
            0.5,
            0.5,
            device_farm_protocol::InputKind::Tap
        )));
        assert!(is_control_frame_allowed(&Frame::control(
            device_farm_protocol::ControlMsg::ViewerStats(device_farm_protocol::ViewerStats {
                version: 1,
                last_pts_us: 0,
                decode_queue: 0,
                rendered_fps_x100: 0,
                dropped_frames: 0,
                queue_delay_ms: 0,
            })
        )));
        assert!(!is_control_frame_allowed(&Frame::control(
            device_farm_protocol::ControlMsg::InstallAppRequest {
                request_id: 1,
                path: "/etc/passwd".to_string(),
                filename: "evil.apk".to_string(),
            }
        )));
        assert!(!is_control_frame_allowed(&Frame::control(
            device_farm_protocol::ControlMsg::Acquire {
                session_id: "hijack".to_string(),
            }
        )));
        assert!(!is_control_frame_allowed(&Frame::control(
            device_farm_protocol::ControlMsg::Release {
                session_id: "hijack".to_string(),
            }
        )));
    }

    #[test]
    fn issued_code_debug_redacts_code() {
        let code = IssuedCode {
            device_id: "aaaaaaaaaaaaaaaa".to_string(),
            code: "ABCD-EFGH-IJKL-MNOP".to_string(),
            scope: "control".to_string(),
            expires_at_ms: 123,
        };
        let debug = format!("{code:?}");
        assert!(!debug.contains("ABCD"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn session_routing_tag_roundtrips_and_rejects_malformed() {
        let id = "0123456789abcdef0123456789abcdef";
        let tagged = tag_session_envelope(id, vec![1, 1, 0]).expect("valid session id");
        assert_eq!(tagged[0], SESSION_ROUTE_TAG);
        assert_eq!(&tagged[1..SESSION_ROUTE_TAG_BYTES], id.as_bytes());
        assert_eq!(&tagged[SESSION_ROUTE_TAG_BYTES..], &[1, 1, 0]);
        match parse_session_route(&tagged) {
            SessionRoute::Tagged(parsed) => assert_eq!(parsed, id),
            _ => panic!("expected a tagged route"),
        }
        assert!(matches!(
            parse_session_route(&[1, 1, 0]),
            SessionRoute::Bare
        ));
        // An incomplete tag is just an opaque payload, never dropped.
        assert!(matches!(
            parse_session_route(&[SESSION_ROUTE_TAG, 0]),
            SessionRoute::Bare
        ));
        assert!(matches!(
            parse_session_route(&[SESSION_ROUTE_TAG, b'z']),
            SessionRoute::Bare
        ));
        assert!(tag_session_envelope("bad", vec![]).is_none());
    }

    #[test]
    fn scope_names_map_to_expected_strings() {
        assert_eq!(scope_name(SCOPE_VIEW), "view");
        assert_eq!(
            scope_name(device_farm_protocol::wan::SCOPE_CONTROL),
            "control"
        );
    }
}
