//! In-memory relay state: devices, offers, sessions, and rate limits.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use device_farm_protocol::wan::{WanControl, encode_wan_control, is_valid_scope};
use device_farm_security::{decode_hex_exact, hex_encode, random_bytes};
use tokio::sync::{
    mpsc::{self, error::TrySendError},
    watch,
};

use crate::config::RelayConfig;

/// Fixed per-connection outbound queue capacity.
pub(crate) const OUTBOUND_QUEUE_CAPACITY: usize = 64;

/// Outbound message queued for a connection's writer task.
#[derive(Debug, Clone)]
pub(crate) enum Outbound {
    Text(String),
    Binary(Vec<u8>),
    Ping,
    Pong(Vec<u8>),
    Close,
}

/// Result of a non-blocking enqueue attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnqueueFailure {
    Full,
    Closed,
}

/// Bounded outbound queue handle plus a separate force-close signal that can
/// wake a stalled writer/handler without waiting on the full queue.
#[derive(Clone)]
pub(crate) struct OutboundSender {
    tx: mpsc::Sender<Outbound>,
    close_tx: watch::Sender<bool>,
}

impl OutboundSender {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Outbound>, watch::Receiver<bool>) {
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (close_tx, close_rx) = watch::channel(false);
        (Self { tx, close_tx }, rx, close_rx)
    }

    pub(crate) fn close_sender(&self) -> watch::Sender<bool> {
        self.close_tx.clone()
    }

    pub(crate) fn try_send(&self, outbound: Outbound) -> Result<(), EnqueueFailure> {
        match self.tx.try_send(outbound) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(EnqueueFailure::Full),
            Err(TrySendError::Closed(_)) => Err(EnqueueFailure::Closed),
        }
    }

    pub(crate) fn try_control(&self, message: &WanControl) -> Result<(), EnqueueFailure> {
        self.try_send(Outbound::Text(control_json(message)))
    }

    /// Enqueues a close frame if possible; a full/closed queue is torn down
    /// immediately through the force-close signal.
    pub(crate) fn request_close(&self) {
        if self.try_send(Outbound::Close).is_err() {
            self.force_close();
        }
    }

    /// Wakes the connection writer and read loop without touching the queue.
    pub(crate) fn force_close(&self) {
        self.close_tx.send_replace(true);
    }
}

/// Shared relay state.
pub struct RelayState {
    config: RelayConfig,
    inner: Mutex<Inner>,
}

struct Inner {
    next_conn_id: u64,
    connections: HashMap<IpAddr, usize>,
    devices: HashMap<String, DeviceEntry>,
    agent_conns: HashMap<u64, String>,
    sessions: HashMap<String, SessionEntry>,
    client_sessions: HashMap<u64, String>,
    claim_windows: HashMap<IpAddr, ClaimWindow>,
    register_windows: HashMap<IpAddr, ClaimWindow>,
    device_claim_windows: HashMap<String, ClaimWindow>,
    global_claim_window: Option<ClaimWindow>,
}

impl Inner {
    fn new() -> Self {
        Self {
            next_conn_id: 0,
            connections: HashMap::new(),
            devices: HashMap::new(),
            agent_conns: HashMap::new(),
            sessions: HashMap::new(),
            client_sessions: HashMap::new(),
            claim_windows: HashMap::new(),
            register_windows: HashMap::new(),
            device_claim_windows: HashMap::new(),
            global_claim_window: None,
        }
    }

    /// Removes one session and clears its slot on the owning device. Returns
    /// the session id and entry so the caller can notify its browser and the
    /// agent.
    fn remove_session(&mut self, session_id: &str) -> Option<(String, SessionEntry)> {
        let session = self.sessions.remove(session_id)?;
        tracing::debug!(
            session_id,
            device_id = %session.device_id,
            role = ?session.role,
            "relay: session removed"
        );
        self.client_sessions.remove(&session.client_conn_id);
        if let Some(device) = self.devices.get_mut(&session.device_id) {
            if device.primary_session.as_deref() == Some(session_id) {
                device.primary_session = None;
            }
            if device.monitor_session.as_deref() == Some(session_id) {
                device.monitor_session = None;
            }
        }
        Some((session_id.to_string(), session))
    }

    /// Removes the monitor session of `device_id`, if any.
    fn remove_monitor(&mut self, device_id: &str) -> Option<(String, SessionEntry)> {
        let monitor_id = self.devices.get(device_id)?.monitor_session.clone()?;
        self.remove_session(&monitor_id)
    }
}

/// One side of a session teardown: the socket to notify and the session id it
/// belongs to.
pub(crate) struct SessionNotice {
    pub sender: OutboundSender,
    pub session_id: String,
}

/// Everything a teardown must notify. Browsers are told with `SessionEnd` and
/// closed; the agent is told with `SessionEnd` per session so its per-session
/// state machine can drop the matching channel.
#[derive(Default)]
pub(crate) struct Teardown {
    pub agent_notices: Vec<SessionNotice>,
    pub browser_notices: Vec<SessionNotice>,
}

impl Teardown {
    pub fn is_empty(&self) -> bool {
        self.agent_notices.is_empty() && self.browser_notices.is_empty()
    }
}

/// Routing tag for binary frames on the agent socket when a device runs two
/// sessions. The agent seals each session's frames with that session's keys,
/// so the relay must know which browser an opaque envelope belongs to.
///
/// Layout: `[0x02][32 ASCII hex session id][encrypted envelope...]`.
/// `0x02` can never start a bare envelope (`ENVELOPE_VERSION` is `1`), so a
/// tagged frame is unambiguous. The tag is added and removed at the relay
/// boundary and never reaches a viewer, which keeps the viewer,
/// `farm-wall`, and the envelope format untouched. It is only used while a
/// device has both a primary and a monitor session; a single-session device
/// keeps the original bare envelope, so an old agent/viewer pair is unaffected.
/// `device-farm-agent`'s runtime has the mirror-image parser; keep them in sync.
pub(crate) const AGENT_ROUTE_TAG: u8 = 0x02;
pub(crate) const AGENT_ROUTE_TAG_BYTES: usize = 1 + 32;

pub(crate) enum AgentRoute<'a> {
    Bare,
    Tagged(&'a str),
}

/// Recognizes a routing tag. Anything that is not a complete, valid tag is
/// treated as a bare opaque payload: the relay must never drop or rewrite
/// viewer bytes just because they happen to start with the tag byte.
pub(crate) fn parse_agent_route(bytes: &[u8]) -> AgentRoute<'_> {
    if bytes.first() != Some(&AGENT_ROUTE_TAG) || bytes.len() < AGENT_ROUTE_TAG_BYTES {
        return AgentRoute::Bare;
    }
    let Ok(session_id) = std::str::from_utf8(&bytes[1..AGENT_ROUTE_TAG_BYTES]) else {
        return AgentRoute::Bare;
    };
    if session_id.len() != 32
        || !session_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return AgentRoute::Bare;
    }
    AgentRoute::Tagged(session_id)
}

/// Prefixes an envelope with its session routing tag.
pub(crate) fn tag_agent_frame(session_id: &str, envelope: &[u8]) -> Option<Vec<u8>> {
    if session_id.len() != 32
        || !session_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut tagged = Vec::with_capacity(AGENT_ROUTE_TAG_BYTES + envelope.len());
    tagged.push(AGENT_ROUTE_TAG);
    tagged.extend_from_slice(session_id.as_bytes());
    tagged.extend_from_slice(envelope);
    Some(tagged)
}

/// Agent socket plus session serving one paired browser.
pub(crate) struct ClientRoute {
    pub agent_tx: OutboundSender,
    pub session_id: String,
    pub tag_binary: bool,
}

/// Destination of one binary frame from the agent socket.
pub(crate) struct AgentBinaryRoute {
    pub client_tx: OutboundSender,
    pub session_id: String,
}

struct DeviceEntry {
    conn_id: u64,
    public_key: String,
    agent_tx: OutboundSender,
    offer: Option<OfferEntry>,
    /// The first session for a device. It may be control or view.
    primary_session: Option<String>,
    /// The optional second, read-only session. The relay only creates one for
    /// a `SCOPE_VIEW` offer while a primary session exists.
    monitor_session: Option<String>,
}

impl DeviceEntry {
    fn session_count(&self) -> usize {
        usize::from(self.primary_session.is_some()) + usize::from(self.monitor_session.is_some())
    }
}

struct OfferEntry {
    code_hash: String,
    permissions: u8,
    expires_at_ms: u64,
}

/// A relay session is either the device's primary session or its single
/// read-only monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionRole {
    Primary,
    Monitor,
}

struct SessionEntry {
    device_id: String,
    agent_conn_id: u64,
    agent_tx: OutboundSender,
    client_conn_id: u64,
    client_tx: OutboundSender,
    role: SessionRole,
}

struct ClaimWindow {
    start: Instant,
    count: u32,
}

/// RAII slot for one active WebSocket connection, released on every exit path
/// of its handler (including early returns and panics).
pub(crate) struct ConnectionGuard {
    state: Arc<RelayState>,
    ip: IpAddr,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut inner = self.state.lock();
        if let Some(active) = inner.connections.get_mut(&self.ip) {
            *active = active.saturating_sub(1);
            if *active == 0 {
                inner.connections.remove(&self.ip);
            }
        }
    }
}

/// Fixed-window rate limiter over a bounded map. Entries are pruned once the
/// map reaches `max_entries`; if nothing expired, the oldest window is dropped
/// so memory never exceeds the cap.
fn allow_window<K: Eq + std::hash::Hash + Clone>(
    windows: &mut HashMap<K, ClaimWindow>,
    key: K,
    limit: u32,
    window: Duration,
    max_entries: usize,
    now: Instant,
) -> bool {
    if limit == 0 {
        return false;
    }
    let max_entries = max_entries.max(1);
    if !windows.contains_key(&key) && windows.len() >= max_entries {
        windows.retain(|_, entry| now.saturating_duration_since(entry.start) < window);
        if windows.len() >= max_entries
            && let Some(oldest) = windows
                .iter()
                .min_by_key(|(_, entry)| entry.start)
                .map(|(key, _)| key.clone())
        {
            windows.remove(&oldest);
        }
    }
    match windows.get_mut(&key) {
        Some(entry) if now.saturating_duration_since(entry.start) < window => {
            if entry.count >= limit {
                false
            } else {
                entry.count += 1;
                true
            }
        }
        Some(entry) => {
            entry.start = now;
            entry.count = 1;
            true
        }
        None => {
            windows.insert(
                key,
                ClaimWindow {
                    start: now,
                    count: 1,
                },
            );
            true
        }
    }
}

/// Fixed-window limiter for a single global budget slot.
fn allow_single_window(
    slot: &mut Option<ClaimWindow>,
    limit: u32,
    window: Duration,
    now: Instant,
) -> bool {
    if limit == 0 {
        return false;
    }
    match slot {
        Some(entry) if now.saturating_duration_since(entry.start) < window => {
            if entry.count >= limit {
                false
            } else {
                entry.count += 1;
                true
            }
        }
        Some(entry) => {
            entry.start = now;
            entry.count = 1;
            true
        }
        None => {
            *slot = Some(ClaimWindow {
                start: now,
                count: 1,
            });
            true
        }
    }
}

/// Actions needed to discard a superseded device registration.
pub(crate) struct ReplacedDevice {
    pub old_agent_tx: OutboundSender,
    pub old_browsers: Vec<SessionNotice>,
}

/// Result of a browser claim attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimResult {
    Accepted,
    Rejected,
}

/// Creates shared relay state.
pub fn new_state(config: RelayConfig) -> Arc<RelayState> {
    Arc::new(RelayState {
        config,
        inner: Mutex::new(Inner::new()),
    })
}

/// Current wall-clock milliseconds since the Unix epoch.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

impl RelayState {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn config(&self) -> &RelayConfig {
        &self.config
    }

    pub(crate) fn next_conn_id(&self) -> u64 {
        let mut inner = self.lock();
        inner.next_conn_id = inner.next_conn_id.wrapping_add(1);
        inner.next_conn_id
    }

    /// Checks the per-IP fixed-window claim limit at the supplied instant.
    /// Exposed so tests can exercise the window without sleeping.
    pub fn allow_at(&self, ip: IpAddr, now: Instant) -> bool {
        let (limit, window, max_entries) = (
            self.config.claim_limit,
            self.config.claim_window,
            self.config.claim_windows_max_entries,
        );
        let mut inner = self.lock();
        allow_window(
            &mut inner.claim_windows,
            ip,
            limit,
            window,
            max_entries,
            now,
        )
    }

    /// Tries to reserve one active-connection slot for `ip`. The returned
    /// guard releases the slot when dropped, so handlers cannot leak it on any
    /// exit path. Entries are removed once an IP has no active connections.
    pub(crate) fn try_acquire_connection(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionGuard> {
        let max_connections = self.config.max_connections_per_ip;
        let mut inner = self.lock();
        match inner.connections.get_mut(&ip) {
            Some(active) if *active >= max_connections => None,
            Some(active) => {
                *active += 1;
                Some(ConnectionGuard {
                    state: Arc::clone(self),
                    ip,
                })
            }
            None => {
                if max_connections == 0 {
                    return None;
                }
                inner.connections.insert(ip, 1);
                Some(ConnectionGuard {
                    state: Arc::clone(self),
                    ip,
                })
            }
        }
    }

    /// Checks the per-IP fixed-window agent registration limit at the supplied
    /// instant. Exposed so tests can exercise the window without sleeping.
    pub fn allow_registration_at(&self, ip: IpAddr, now: Instant) -> bool {
        let (limit, window, max_entries) = (
            self.config.register_limit,
            self.config.register_window,
            self.config.claim_windows_max_entries,
        );
        let mut inner = self.lock();
        allow_window(
            &mut inner.register_windows,
            ip,
            limit,
            window,
            max_entries,
            now,
        )
    }

    /// Checks per-IP, per-device, and global fixed-window claim limits; all
    /// three must allow the attempt. Exposed so tests can exercise windows
    /// without sleeping.
    pub fn allow_claim_at(&self, ip: IpAddr, device_id: &str, now: Instant) -> bool {
        let (ip_limit, ip_window) = (self.config.claim_limit, self.config.claim_window);
        let (device_limit, device_window) = (
            self.config.device_claim_limit,
            self.config.device_claim_window,
        );
        let (global_limit, global_window) = (
            self.config.global_claim_limit,
            self.config.global_claim_window,
        );
        let max_entries = self.config.claim_windows_max_entries;
        let mut inner = self.lock();
        if !allow_window(
            &mut inner.claim_windows,
            ip,
            ip_limit,
            ip_window,
            max_entries,
            now,
        ) {
            return false;
        }
        let bucket = if is_valid_device_id(device_id) {
            Some(device_id.to_string())
        } else if device_id.is_empty() {
            // 9-digit short-code claims omit device_id; still enforce a
            // dedicated tight rate limit bucket so brute-forcing cannot bypass
            // the per-device ceiling.
            Some("__short_code__".to_string())
        } else {
            None
        };
        if let Some(bucket) = bucket
            && !allow_window(
                &mut inner.device_claim_windows,
                bucket,
                device_limit,
                device_window,
                max_entries,
                now,
            )
        {
            return false;
        }
        allow_single_window(
            &mut inner.global_claim_window,
            global_limit,
            global_window,
            now,
        )
    }

    /// Registers or replaces a device connection. A duplicate device ID closes
    /// the previous agent and every browser it was serving.
    pub(crate) fn register_device(
        &self,
        conn_id: u64,
        device_id: String,
        public_key: String,
        agent_tx: OutboundSender,
    ) -> Option<ReplacedDevice> {
        let mut inner = self.lock();
        let replaced = inner.devices.remove(&device_id).map(|old| {
            inner.agent_conns.remove(&old.conn_id);
            let mut old_browsers = Vec::new();
            for session_id in [old.primary_session, old.monitor_session]
                .into_iter()
                .flatten()
            {
                if let Some((session_id, session)) = inner.remove_session(&session_id) {
                    old_browsers.push(SessionNotice {
                        sender: session.client_tx,
                        session_id,
                    });
                }
            }
            ReplacedDevice {
                old_agent_tx: old.agent_tx,
                old_browsers,
            }
        });
        inner.agent_conns.insert(conn_id, device_id.clone());
        inner.devices.insert(
            device_id,
            DeviceEntry {
                conn_id,
                public_key,
                agent_tx,
                offer: None,
                primary_session: None,
                monitor_session: None,
            },
        );
        replaced
    }

    /// Removes an agent connection when its read loop ends. If it still owns
    /// the device entry, every session it served is torn down.
    pub(crate) fn unregister_agent(&self, conn_id: u64) -> Teardown {
        let mut inner = self.lock();
        let mut teardown = Teardown::default();
        let Some(device_id) = inner.agent_conns.remove(&conn_id) else {
            return teardown;
        };
        let is_current = inner
            .devices
            .get(&device_id)
            .is_some_and(|device| device.conn_id == conn_id);
        if !is_current {
            return teardown;
        }
        let Some(device) = inner.devices.remove(&device_id) else {
            return teardown;
        };
        for session_id in [device.primary_session, device.monitor_session]
            .into_iter()
            .flatten()
        {
            if let Some((session_id, session)) = inner.remove_session(&session_id) {
                teardown.browser_notices.push(SessionNotice {
                    sender: session.client_tx,
                    session_id,
                });
            }
        }
        teardown
    }

    pub(crate) fn register_offer(
        &self,
        conn_id: u64,
        device_id: &str,
        code_hash: &str,
        permissions: u8,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> bool {
        if !is_hex_32(code_hash) || !is_valid_scope(permissions) {
            return false;
        }
        let Some(latest_allowed) = now_ms.checked_add(self.config.offer_ttl_max_ms) else {
            return false;
        };
        if expires_at_ms <= now_ms || expires_at_ms > latest_allowed {
            return false;
        }
        let mut inner = self.lock();
        let Some(device) = inner.devices.get_mut(device_id) else {
            return false;
        };
        if device.conn_id != conn_id {
            return false;
        }
        device.offer = Some(OfferEntry {
            code_hash: code_hash.to_string(),
            permissions,
            expires_at_ms,
        });
        true
    }

    pub(crate) fn revoke_offer(&self, conn_id: u64, device_id: &str, code_hash: &str) -> bool {
        if !is_hex_32(code_hash) {
            return false;
        }
        let mut inner = self.lock();
        let Some(device) = inner.devices.get_mut(device_id) else {
            return false;
        };
        if device.conn_id != conn_id {
            return false;
        }
        match device.offer.as_ref() {
            Some(offer) if offer.code_hash == code_hash => {
                device.offer = None;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn accept_session_active(&self, conn_id: u64, session_id: &str) -> bool {
        let inner = self.lock();
        let Some(device_id) = inner.agent_conns.get(&conn_id) else {
            return false;
        };
        let Some(device) = inner.devices.get(device_id) else {
            return false;
        };
        if device.conn_id != conn_id {
            return false;
        }
        let known = device.primary_session.as_deref() == Some(session_id)
            || device.monitor_session.as_deref() == Some(session_id);
        if !known {
            return false;
        }
        match inner.sessions.get(session_id) {
            Some(session) => session.agent_conn_id == conn_id,
            None => false,
        }
    }

    /// Attempts to consume an offer and pair a browser. On success the agent
    /// writer is enqueued with `SessionInvite` before the browser writer is
    /// enqueued with `ClaimAccepted`.
    ///
    /// A device accepts one primary session (control or view) and then at most
    /// one monitor, which must claim a `SCOPE_VIEW` offer. Monitors have their
    /// own budget (`max_concurrent_monitors`) instead of consuming the global
    /// primary-session cap.
    pub(crate) fn claim(
        &self,
        client_conn_id: u64,
        device_id: &str,
        code_hash: &str,
        client_tx: &OutboundSender,
        now_ms: u64,
    ) -> ClaimResult {
        if !is_hex_32(code_hash) {
            return ClaimResult::Rejected;
        }
        if !device_id.is_empty() && !is_valid_device_id(device_id) {
            return ClaimResult::Rejected;
        }
        let mut inner = self.lock();
        let resolved_id = if device_id.is_empty() {
            let Some(found) = inner
                .devices
                .iter()
                .find(|(_, entry)| {
                    entry
                        .offer
                        .as_ref()
                        .is_some_and(|o| o.code_hash == code_hash && o.expires_at_ms > now_ms)
                })
                .map(|(id, _)| id.clone())
            else {
                return ClaimResult::Rejected;
            };
            found
        } else {
            device_id.to_string()
        };
        let device_id = resolved_id.as_str();
        let primary_count = inner
            .sessions
            .values()
            .filter(|session| session.role == SessionRole::Primary)
            .count();
        let monitor_count = inner.sessions.len().saturating_sub(primary_count);
        let Some(device) = inner.devices.get_mut(device_id) else {
            return ClaimResult::Rejected;
        };
        let role = if device.primary_session.is_some() {
            SessionRole::Monitor
        } else {
            SessionRole::Primary
        };
        match role {
            SessionRole::Primary => {
                // A monitor never exists without a primary; reject rather
                // than create an ambiguous pair if that invariant broke.
                if device.monitor_session.is_some()
                    || primary_count >= self.config.max_concurrent_sessions
                {
                    return ClaimResult::Rejected;
                }
            }
            SessionRole::Monitor => {
                if device.monitor_session.is_some()
                    || monitor_count >= self.config.max_concurrent_monitors
                {
                    return ClaimResult::Rejected;
                }
            }
        }
        let Some(offer) = device.offer.as_ref() else {
            return ClaimResult::Rejected;
        };
        if offer.code_hash != code_hash {
            return ClaimResult::Rejected;
        }
        if role == SessionRole::Monitor
            && offer.permissions != device_farm_protocol::wan::SCOPE_VIEW
        {
            return ClaimResult::Rejected;
        }
        if offer.expires_at_ms <= now_ms {
            device.offer = None;
            return ClaimResult::Rejected;
        }
        let offer = device.offer.take().expect("offer checked above");
        let permissions = offer.permissions;
        let agent_conn_id = device.conn_id;
        let agent_tx = device.agent_tx.clone();
        let device_public_key = device.public_key.clone();

        let session_id = hex_encode(&random_bytes::<16>());
        let invite = control_json(&WanControl::SessionInvite {
            session_id: session_id.clone(),
            permissions,
        });
        let accepted = control_json(&WanControl::ClaimAccepted {
            session_id: session_id.clone(),
            device_id: device_id.to_string(),
            permissions,
            device_public_key,
        });

        if let Err(failure) = agent_tx.try_send(Outbound::Text(invite)) {
            if failure == EnqueueFailure::Full {
                agent_tx.force_close();
            }
            // The agent socket is dead or full: its handler tears the whole
            // registration (and every session, including an existing primary)
            // down. Never leave a new session pointing at a closed agent.
            return ClaimResult::Rejected;
        }
        if let Err(failure) = client_tx.try_send(Outbound::Text(accepted)) {
            if failure == EnqueueFailure::Full {
                client_tx.force_close();
            }
            if agent_tx
                .try_send(Outbound::Text(control_json(&WanControl::SessionEnd {
                    session_id: session_id.clone(),
                    reason: "browser disconnected".to_string(),
                })))
                .is_err()
            {
                agent_tx.force_close();
            }
            if let Some(device) = inner.devices.get_mut(device_id) {
                let slot_free = match role {
                    SessionRole::Primary => device.primary_session.is_none(),
                    SessionRole::Monitor => device.monitor_session.is_none(),
                };
                if slot_free {
                    device.offer = Some(offer);
                }
            }
            return ClaimResult::Rejected;
        }

        if let Some(device) = inner.devices.get_mut(device_id) {
            match role {
                SessionRole::Primary => device.primary_session = Some(session_id.clone()),
                SessionRole::Monitor => device.monitor_session = Some(session_id.clone()),
            }
        }
        inner.sessions.insert(
            session_id.clone(),
            SessionEntry {
                device_id: device_id.to_string(),
                agent_conn_id,
                agent_tx,
                client_conn_id,
                client_tx: client_tx.clone(),
                role,
            },
        );
        inner.client_sessions.insert(client_conn_id, session_id);
        ClaimResult::Accepted
    }

    /// Resolves the agent socket and session that serve one paired browser.
    /// `tag_binary` is true when the device also has a monitor, so binary
    /// frames on the agent socket must carry the session routing tag.
    pub(crate) fn route_for_client(&self, client_conn_id: u64) -> Option<ClientRoute> {
        let inner = self.lock();
        let session_id = inner.client_sessions.get(&client_conn_id)?;
        let session = inner.sessions.get(session_id)?;
        let device = inner.devices.get(&session.device_id)?;
        Some(ClientRoute {
            agent_tx: session.agent_tx.clone(),
            session_id: session_id.clone(),
            tag_binary: device.session_count() > 1,
        })
    }

    pub(crate) fn client_tx_for_agent_session(
        &self,
        agent_conn_id: u64,
        session_id: &str,
    ) -> Option<OutboundSender> {
        let inner = self.lock();
        let device_id = inner.agent_conns.get(&agent_conn_id)?;
        let device = inner.devices.get(device_id)?;
        if device.conn_id != agent_conn_id {
            return None;
        }
        let session = inner.sessions.get(session_id)?;
        if session.device_id != *device_id || session.agent_conn_id != agent_conn_id {
            return None;
        }
        Some(session.client_tx.clone())
    }

    /// Routes one binary frame from the agent socket to the browser of the
    /// session named by its routing tag. Bare envelopes (single-session mode,
    /// or a frame already in flight when the monitor was added) go to the
    /// primary session.
    pub(crate) fn route_agent_binary<'a>(
        &self,
        agent_conn_id: u64,
        bytes: &'a [u8],
    ) -> Option<(AgentBinaryRoute, &'a [u8])> {
        let inner = self.lock();
        let device_id = inner.agent_conns.get(&agent_conn_id)?;
        let device = inner.devices.get(device_id)?;
        if device.conn_id != agent_conn_id {
            return None;
        }
        let (session_id, payload) = match parse_agent_route(bytes) {
            AgentRoute::Bare => (device.primary_session.clone()?, bytes),
            AgentRoute::Tagged(session_id) => {
                (session_id.to_string(), &bytes[AGENT_ROUTE_TAG_BYTES..])
            }
        };
        let session = inner.sessions.get(&session_id)?;
        if session.agent_conn_id != agent_conn_id || session.device_id != *device_id {
            return None;
        }
        Some((
            AgentBinaryRoute {
                client_tx: session.client_tx.clone(),
                session_id,
            },
            payload,
        ))
    }

    /// Removes a session initiated by an agent `SessionEnd`. Ending the
    /// primary also ends its monitor, which cannot outlive the capture owner.
    pub(crate) fn end_session_by_agent(&self, agent_conn_id: u64, session_id: &str) -> Teardown {
        let mut inner = self.lock();
        let mut teardown = Teardown::default();
        let Some(session) = inner.sessions.get(session_id) else {
            return teardown;
        };
        if session.agent_conn_id != agent_conn_id {
            return teardown;
        }
        let device_id = session.device_id.clone();
        let role = session.role;
        let Some((session_id, session)) = inner.remove_session(session_id) else {
            return teardown;
        };
        teardown.browser_notices.push(SessionNotice {
            sender: session.client_tx,
            session_id,
        });
        if role == SessionRole::Primary
            && let Some((monitor_id, monitor)) = inner.remove_monitor(&device_id)
        {
            teardown.agent_notices.push(SessionNotice {
                sender: monitor.agent_tx,
                session_id: monitor_id.clone(),
            });
            teardown.browser_notices.push(SessionNotice {
                sender: monitor.client_tx,
                session_id: monitor_id,
            });
        }
        teardown
    }

    /// Tears down a browser's session and returns the notices for the
    /// surviving agent (and the monitor browser, if the primary left).
    pub(crate) fn browser_disconnected(&self, client_conn_id: u64) -> Teardown {
        let mut inner = self.lock();
        let mut teardown = Teardown::default();
        let Some(session_id) = inner.client_sessions.get(&client_conn_id).cloned() else {
            return teardown;
        };
        let Some((session_id, session)) = inner.remove_session(&session_id) else {
            return teardown;
        };
        let device_id = session.device_id.clone();
        let role = session.role;
        teardown.agent_notices.push(SessionNotice {
            sender: session.agent_tx,
            session_id,
        });
        if role == SessionRole::Primary
            && let Some((monitor_id, monitor)) = inner.remove_monitor(&device_id)
        {
            teardown.agent_notices.push(SessionNotice {
                sender: monitor.agent_tx,
                session_id: monitor_id.clone(),
            });
            teardown.browser_notices.push(SessionNotice {
                sender: monitor.client_tx,
                session_id: monitor_id,
            });
        }
        teardown
    }

    /// Tears down one session when forwarding toward its browser fails (the
    /// browser queue is full or its writer closed). The failed browser is
    /// already being closed by the caller; the agent and any monitor are told.
    pub(crate) fn teardown_session_for_agent(
        &self,
        agent_conn_id: u64,
        session_id: &str,
    ) -> Teardown {
        let mut inner = self.lock();
        let mut teardown = Teardown::default();
        let Some(session) = inner.sessions.get(session_id) else {
            return teardown;
        };
        if session.agent_conn_id != agent_conn_id {
            return teardown;
        }
        let device_id = session.device_id.clone();
        let role = session.role;
        let Some((session_id, session)) = inner.remove_session(session_id) else {
            return teardown;
        };
        teardown.agent_notices.push(SessionNotice {
            sender: session.agent_tx,
            session_id,
        });
        if role == SessionRole::Primary
            && let Some((monitor_id, monitor)) = inner.remove_monitor(&device_id)
        {
            teardown.agent_notices.push(SessionNotice {
                sender: monitor.agent_tx,
                session_id: monitor_id.clone(),
            });
            teardown.browser_notices.push(SessionNotice {
                sender: monitor.client_tx,
                session_id: monitor_id,
            });
        }
        teardown
    }

    /// Tears down the paired agent device and every session when forwarding
    /// toward the agent queue fails. The caller notifies the browsers.
    pub(crate) fn teardown_agent_for_client(&self, client_conn_id: u64) -> Teardown {
        let mut inner = self.lock();
        let mut teardown = Teardown::default();
        let Some(session_id) = inner.client_sessions.get(&client_conn_id).cloned() else {
            return teardown;
        };
        let Some(session) = inner.sessions.get(&session_id) else {
            return teardown;
        };
        let device_id = session.device_id.clone();
        let agent_conn_id = session.agent_conn_id;
        inner.agent_conns.remove(&agent_conn_id);
        let Some(device) = inner.devices.remove(&device_id) else {
            return teardown;
        };
        for session_id in [device.primary_session, device.monitor_session]
            .into_iter()
            .flatten()
        {
            if let Some((session_id, session)) = inner.remove_session(&session_id) {
                teardown.browser_notices.push(SessionNotice {
                    sender: session.client_tx,
                    session_id,
                });
            }
        }
        teardown
    }
}

fn control_json(message: &WanControl) -> String {
    let bytes = encode_wan_control(message).expect("control message serializes");
    String::from_utf8(bytes).expect("control JSON is UTF-8")
}

pub(crate) fn is_valid_device_id(device_id: &str) -> bool {
    device_id.len() == 16
        && device_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(&byte))
}

fn is_hex_32(input: &str) -> bool {
    decode_hex_exact::<32>(input).is_some()
        && input
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::wan::decode_wan_control;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn config_defaults_match_contract() {
        let config = RelayConfig::new("super-secret-value");
        assert_eq!(config.enrollment_token, "super-secret-value");
        assert_eq!(config.claim_limit, 20);
        assert_eq!(config.claim_window, std::time::Duration::from_secs(60));
        assert_eq!(config.max_concurrent_sessions, 50);
        assert_eq!(config.max_concurrent_monitors, 50);
        assert_eq!(config.offer_ttl_max_ms, 300_000);
        assert_eq!(config.ping_interval, std::time::Duration::from_secs(15));
        assert_eq!(config.idle_timeout, std::time::Duration::from_secs(60));
        assert_eq!(config.claim_windows_max_entries, 4096);
        assert_eq!(config.device_claim_limit, 10);
        assert_eq!(
            config.device_claim_window,
            std::time::Duration::from_secs(60)
        );
        assert_eq!(config.global_claim_limit, 100);
        assert_eq!(
            config.global_claim_window,
            std::time::Duration::from_secs(60)
        );
        assert_eq!(config.max_connections_per_ip, 100);
        assert_eq!(config.register_limit, 30);
        assert_eq!(config.register_window, std::time::Duration::from_secs(60));
        assert!(!format!("{config:?}").contains("super-secret-value"));
    }

    #[test]
    fn connection_limiter_tracks_per_ip_and_releases_on_drop() {
        let mut config = RelayConfig::new("token");
        config.max_connections_per_ip = 2;
        let state = new_state(config);
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let other = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));

        let first = state.try_acquire_connection(ip).expect("first connection");
        let second = state.try_acquire_connection(ip).expect("second connection");
        assert!(state.try_acquire_connection(ip).is_none());
        // Other IPs have independent budgets.
        let other_guard = state.try_acquire_connection(other).expect("other ip");
        let other_guard_2 = state.try_acquire_connection(other).expect("other ip");
        assert!(state.try_acquire_connection(other).is_none());

        // Dropping a guard frees exactly one slot.
        drop(first);
        let third = state.try_acquire_connection(ip).expect("slot after drop");
        assert!(state.try_acquire_connection(ip).is_none());

        drop((second, third, other_guard, other_guard_2));
        assert!(state.lock().connections.is_empty());
        assert!(state.try_acquire_connection(ip).is_some());
    }

    #[test]
    fn registration_window_rejects_past_limit_and_refills() {
        let mut config = RelayConfig::new("token");
        config.register_limit = 2;
        config.register_window = std::time::Duration::from_secs(10);
        let state = new_state(config);
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let other = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
        let start = Instant::now();

        assert!(state.allow_registration_at(ip, start));
        assert!(state.allow_registration_at(ip, start + std::time::Duration::from_secs(1)));
        assert!(!state.allow_registration_at(ip, start + std::time::Duration::from_secs(2)));
        // Independent per IP.
        assert!(state.allow_registration_at(other, start + std::time::Duration::from_secs(2)));
        // Fixed window refills after register_window.
        let later = start + std::time::Duration::from_secs(10);
        assert!(state.allow_registration_at(ip, later));
        assert!(state.allow_registration_at(ip, later));
        assert!(!state.allow_registration_at(ip, later));
    }

    #[test]
    fn claim_window_maps_stay_bounded_at_cap() {
        let mut config = RelayConfig::new("token");
        config.claim_limit = 100;
        config.claim_window = std::time::Duration::from_secs(10);
        config.claim_windows_max_entries = 8;
        let state = new_state(config);
        let start = Instant::now();
        for i in 0..64u32 {
            let ip = IpAddr::V4(Ipv4Addr::from(i));
            // Distinct instants make oldest-first eviction deterministic.
            let now = start + std::time::Duration::from_millis(u64::from(i));
            assert!(state.allow_at(ip, now));
            assert!(state.lock().claim_windows.len() <= 8);
        }
        // None of the windows expired, so the oldest entries were dropped.
        let inner = state.lock();
        assert_eq!(inner.claim_windows.len(), 8);
        assert!(
            !inner
                .claim_windows
                .contains_key(&IpAddr::V4(Ipv4Addr::from(0)))
        );
        assert!(
            inner
                .claim_windows
                .contains_key(&IpAddr::V4(Ipv4Addr::from(63)))
        );
    }

    #[test]
    fn claim_window_map_prunes_expired_entries_first() {
        let mut config = RelayConfig::new("token");
        config.claim_limit = 100;
        config.claim_window = std::time::Duration::from_secs(10);
        config.claim_windows_max_entries = 8;
        let state = new_state(config);
        let start = Instant::now();
        for i in 0..8u32 {
            assert!(state.allow_at(IpAddr::V4(Ipv4Addr::from(i)), start));
        }
        // All entries are now expired, so a new insert prunes them instead of
        // evicting the oldest unexpired one.
        let later = start + std::time::Duration::from_secs(11);
        let fresh = IpAddr::V4(Ipv4Addr::from(100));
        assert!(state.allow_at(fresh, later));
        let inner = state.lock();
        assert_eq!(inner.claim_windows.len(), 1);
        assert!(inner.claim_windows.contains_key(&fresh));
    }

    #[test]
    fn allow_claim_at_enforces_device_and_global_windows() {
        let mut config = RelayConfig::new("token");
        config.device_claim_limit = 1;
        config.global_claim_limit = 2;
        let state = new_state(config);
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let start = Instant::now();
        let device = "aaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbb";

        // One attempt per device window.
        assert!(state.allow_claim_at(ip, device, start));
        assert!(!state.allow_claim_at(ip, device, start));
        // Another device is still allowed until the global window fills.
        assert!(state.allow_claim_at(ip, other, start));
        assert!(!state.allow_claim_at(ip, "cccccccccccccccc", start));
        // After both windows expire, claims are allowed again.
        let later = start + std::time::Duration::from_secs(61);
        assert!(state.allow_claim_at(ip, device, later));
    }

    #[tokio::test]
    async fn outbound_queue_is_bounded_and_non_blocking() {
        let (sender, mut rx, close_rx) = OutboundSender::channel();
        for _ in 0..OUTBOUND_QUEUE_CAPACITY {
            assert!(
                sender
                    .try_send(Outbound::Text("queued".to_string()))
                    .is_ok()
            );
        }
        assert_eq!(
            sender.try_send(Outbound::Text("overflow".to_string())),
            Err(EnqueueFailure::Full)
        );
        assert_eq!(sender.try_send(Outbound::Close), Err(EnqueueFailure::Full));
        sender.request_close();
        assert!(*close_rx.borrow());
        // Queue length stayed bounded at the fixed capacity.
        let mut drained = 0;
        while rx.try_recv().is_ok() {
            drained += 1;
        }
        assert_eq!(drained, OUTBOUND_QUEUE_CAPACITY);
    }

    struct PairedDevice {
        device_id: String,
        agent_rx: mpsc::Receiver<Outbound>,
        primary_session: String,
        monitor_session: String,
        _primary_client_rx: mpsc::Receiver<Outbound>,
        _monitor_client_rx: mpsc::Receiver<Outbound>,
    }

    fn invited_session(rx: &mut mpsc::Receiver<Outbound>) -> String {
        match rx.try_recv() {
            Ok(Outbound::Text(text)) => match decode_wan_control(text.as_bytes()) {
                Some(WanControl::SessionInvite { session_id, .. }) => session_id,
                other => panic!("expected SessionInvite, got {other:?}"),
            },
            other => panic!("expected invite text, got {other:?}"),
        }
    }

    /// Registers one device and pairs a control primary plus a view monitor,
    /// keeping every queue receiver alive for later claims.
    fn paired_device(state: &RelayState) -> PairedDevice {
        let now = now_millis();
        let device_id = "aaaaaaaaaaaaaaaa";
        let (agent_tx, mut agent_rx, _agent_close) = OutboundSender::channel();
        assert!(
            state
                .register_device(1, device_id.to_string(), "00".repeat(32), agent_tx)
                .is_none()
        );

        let primary_hash = "ab".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &primary_hash,
            device_farm_protocol::wan::SCOPE_CONTROL,
            now + 60_000,
            now,
        ));
        let (primary_tx, primary_client_rx, _primary_close) = OutboundSender::channel();
        assert_eq!(
            state.claim(2, device_id, &primary_hash, &primary_tx, now),
            ClaimResult::Accepted
        );
        let primary_session = invited_session(&mut agent_rx);

        let monitor_hash = "cd".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &monitor_hash,
            device_farm_protocol::wan::SCOPE_VIEW,
            now + 60_000,
            now,
        ));
        let (monitor_tx, monitor_client_rx, _monitor_close) = OutboundSender::channel();
        assert_eq!(
            state.claim(3, device_id, &monitor_hash, &monitor_tx, now),
            ClaimResult::Accepted
        );
        let monitor_session = invited_session(&mut agent_rx);
        assert_ne!(primary_session, monitor_session);

        PairedDevice {
            device_id: device_id.to_string(),
            agent_rx,
            primary_session,
            monitor_session,
            _primary_client_rx: primary_client_rx,
            _monitor_client_rx: monitor_client_rx,
        }
    }

    #[test]
    fn claim_allows_one_primary_and_one_view_monitor() {
        let state = new_state(RelayConfig::new("token"));
        let mut paired = paired_device(&state);
        let now = now_millis();
        let device_id = paired.device_id.as_str();

        // A second monitor is rejected and its offer stays claimable later.
        let second_monitor_hash = "ef".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &second_monitor_hash,
            device_farm_protocol::wan::SCOPE_VIEW,
            now + 60_000,
            now,
        ));
        let (second_tx, _second_rx, _second_close) = OutboundSender::channel();
        assert_eq!(
            state.claim(4, device_id, &second_monitor_hash, &second_tx, now),
            ClaimResult::Rejected
        );
        assert!(state.lock().devices.get(device_id).unwrap().offer.is_some());
        assert_eq!(
            paired.agent_rx.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Empty
        );

        // A second primary is rejected: a control offer cannot be a monitor.
        let second_primary_hash = "12".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &second_primary_hash,
            device_farm_protocol::wan::SCOPE_CONTROL,
            now + 60_000,
            now,
        ));
        let (second_primary_tx, _second_primary_rx, _second_primary_close) =
            OutboundSender::channel();
        assert_eq!(
            state.claim(5, device_id, &second_primary_hash, &second_primary_tx, now),
            ClaimResult::Rejected
        );
    }

    #[test]
    fn monitors_have_their_own_budget_and_are_capped() {
        let mut config = RelayConfig::new("token");
        config.max_concurrent_sessions = 1;
        config.max_concurrent_monitors = 1;
        let state = new_state(config);
        let now = now_millis();
        let device_id = "aaaaaaaaaaaaaaaa";
        let (agent_tx, _agent_rx, _agent_close) = OutboundSender::channel();
        assert!(
            state
                .register_device(1, device_id.to_string(), "00".repeat(32), agent_tx)
                .is_none()
        );

        // The primary fills the single primary budget.
        let primary_hash = "ab".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &primary_hash,
            device_farm_protocol::wan::SCOPE_CONTROL,
            now + 60_000,
            now,
        ));
        let (primary_tx, _primary_rx, _primary_close) = OutboundSender::channel();
        assert_eq!(
            state.claim(2, device_id, &primary_hash, &primary_tx, now),
            ClaimResult::Accepted
        );

        // A monitor is not charged to the primary budget.
        let monitor_hash = "cd".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &monitor_hash,
            device_farm_protocol::wan::SCOPE_VIEW,
            now + 60_000,
            now,
        ));
        let (monitor_tx, _monitor_rx, _monitor_close) = OutboundSender::channel();
        assert_eq!(
            state.claim(3, device_id, &monitor_hash, &monitor_tx, now),
            ClaimResult::Accepted
        );

        // The monitor budget is now full as well.
        let second_monitor_hash = "ef".repeat(32);
        assert!(state.register_offer(
            1,
            device_id,
            &second_monitor_hash,
            device_farm_protocol::wan::SCOPE_VIEW,
            now + 60_000,
            now,
        ));
        let (second_tx, _second_rx, _second_close) = OutboundSender::channel();
        assert_eq!(
            state.claim(4, device_id, &second_monitor_hash, &second_tx, now),
            ClaimResult::Rejected
        );
    }

    #[test]
    fn ending_the_primary_ends_its_monitor() {
        let state = new_state(RelayConfig::new("token"));
        let paired = paired_device(&state);
        let primary_client_conn = {
            let inner = state.lock();
            inner
                .sessions
                .iter()
                .find(|(id, _)| **id == paired.primary_session)
                .map(|(_, session)| session.client_conn_id)
                .unwrap()
        };

        let teardown = state.browser_disconnected(primary_client_conn);
        assert_eq!(teardown.agent_notices.len(), 2);
        assert_eq!(teardown.browser_notices.len(), 1);
        assert_eq!(
            teardown.browser_notices[0].session_id,
            paired.monitor_session
        );
        let inner = state.lock();
        assert!(inner.sessions.is_empty());
        let device = inner.devices.get(&paired.device_id).unwrap();
        assert!(device.primary_session.is_none());
        assert!(device.monitor_session.is_none());
    }

    #[test]
    fn agent_binary_routes_by_tag_and_bare_goes_to_primary() {
        let state = new_state(RelayConfig::new("token"));
        let paired = paired_device(&state);
        let payload = vec![1u8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0xaa];

        let tagged = tag_agent_frame(&paired.monitor_session, &payload).unwrap();
        let (route, routed) = state.route_agent_binary(1, &tagged).unwrap();
        assert_eq!(route.session_id, paired.monitor_session);
        assert_eq!(routed, payload);

        let (route, routed) = state.route_agent_binary(1, &payload).unwrap();
        assert_eq!(route.session_id, paired.primary_session);
        assert_eq!(routed, payload);

        // An unknown tag is not delivered anywhere.
        let unknown = tag_agent_frame(&"ff".repeat(16), &payload).unwrap();
        assert!(state.route_agent_binary(1, &unknown).is_none());
    }

    #[tokio::test]
    async fn claim_restores_offer_when_browser_queue_is_full() {
        let state = new_state(RelayConfig::new("token"));
        let now = now_millis();
        let device_id = "aaaaaaaaaaaaaaaa";
        let code_hash = "ab".repeat(32);
        let (agent_tx, mut agent_rx, _agent_close_rx) = OutboundSender::channel();
        assert!(
            state
                .register_device(1, device_id.to_string(), "00".repeat(32), agent_tx.clone(),)
                .is_none()
        );
        assert!(state.register_offer(
            1,
            device_id,
            &code_hash,
            device_farm_protocol::wan::SCOPE_VIEW,
            now + 60_000,
            now,
        ));

        let (full_client_tx, _full_client_rx, full_client_close_rx) = OutboundSender::channel();
        for _ in 0..OUTBOUND_QUEUE_CAPACITY {
            assert!(
                full_client_tx
                    .try_send(Outbound::Text("fill".to_string()))
                    .is_ok()
            );
        }
        assert_eq!(
            state.claim(2, device_id, &code_hash, &full_client_tx, now),
            ClaimResult::Rejected
        );
        assert!(*full_client_close_rx.borrow());

        // The agent saw the invite and rollback SessionEnd.
        match agent_rx.recv().await {
            Some(Outbound::Text(text)) => match decode_wan_control(text.as_bytes()) {
                Some(WanControl::SessionInvite { permissions, .. }) => {
                    assert_eq!(permissions, device_farm_protocol::wan::SCOPE_VIEW);
                }
                other => panic!("unexpected agent message: {other:?}"),
            },
            other => panic!("unexpected agent message: {other:?}"),
        }
        match agent_rx.recv().await {
            Some(Outbound::Text(text)) => {
                assert!(matches!(
                    decode_wan_control(text.as_bytes()),
                    Some(WanControl::SessionEnd { .. })
                ));
            }
            other => panic!("unexpected agent message: {other:?}"),
        }

        // Offer was restored: a fresh browser can claim it.
        let (client_tx, _client_rx, _client_close_rx) = OutboundSender::channel();
        assert_eq!(
            state.claim(3, device_id, &code_hash, &client_tx, now),
            ClaimResult::Accepted
        );
        match agent_rx.recv().await {
            Some(Outbound::Text(text)) => {
                assert!(matches!(
                    decode_wan_control(text.as_bytes()),
                    Some(WanControl::SessionInvite { .. })
                ));
            }
            other => panic!("unexpected agent message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn claim_rejects_and_tears_down_agent_when_agent_queue_is_full() {
        let state = new_state(RelayConfig::new("token"));
        let now = now_millis();
        let device_id = "aaaaaaaaaaaaaaaa";
        let code_hash = "ab".repeat(32);
        let (agent_tx, mut agent_rx, agent_close_rx) = OutboundSender::channel();
        assert!(
            state
                .register_device(1, device_id.to_string(), "00".repeat(32), agent_tx.clone(),)
                .is_none()
        );
        assert!(state.register_offer(
            1,
            device_id,
            &code_hash,
            device_farm_protocol::wan::SCOPE_VIEW,
            now + 60_000,
            now,
        ));
        for _ in 0..OUTBOUND_QUEUE_CAPACITY {
            assert!(
                agent_tx
                    .try_send(Outbound::Text("fill".to_string()))
                    .is_ok()
            );
        }

        let (client_tx, _client_rx, _client_close_rx) = OutboundSender::channel();
        assert_eq!(
            state.claim(2, device_id, &code_hash, &client_tx, now),
            ClaimResult::Rejected
        );
        // Agent queue full tears down the stalled registration and signals it.
        assert!(*agent_close_rx.borrow());
        assert!(
            agent_tx
                .try_send(Outbound::Text("after".to_string()))
                .is_err()
        );
        let mut drained = 0;
        while agent_rx.try_recv().is_ok() {
            drained += 1;
        }
        assert_eq!(drained, OUTBOUND_QUEUE_CAPACITY);
        // Device/offer is gone, so a later claim is rejected generically.
        let (fresh_client_tx, _fresh_client_rx, _fresh_client_close_rx) = OutboundSender::channel();
        assert_eq!(
            state.claim(3, device_id, &code_hash, &fresh_client_tx, now),
            ClaimResult::Rejected
        );
    }

    #[test]
    fn global_claim_window_rejects_past_the_limit_and_resets() {
        let mut slot = None;
        let start = Instant::now();
        let window = std::time::Duration::from_secs(10);
        assert!(allow_single_window(&mut slot, 2, window, start));
        assert!(allow_single_window(&mut slot, 2, window, start));
        assert!(!allow_single_window(&mut slot, 2, window, start));
        assert!(slot.is_some());
        // The fixed window resets after it elapses.
        let later = start + window;
        assert!(allow_single_window(&mut slot, 2, window, later));
        assert!(!allow_single_window(&mut slot, 0, window, later));
    }

    #[test]
    fn allow_at_enforces_fixed_window_per_ip() {
        let mut config = RelayConfig::new("token");
        config.claim_limit = 2;
        config.claim_window = std::time::Duration::from_secs(10);
        let state = new_state(config);
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let other = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
        let start = Instant::now();

        assert!(state.allow_at(ip, start));
        assert!(state.allow_at(ip, start + std::time::Duration::from_secs(1)));
        assert!(!state.allow_at(ip, start + std::time::Duration::from_secs(2)));
        // Other IPs have independent windows.
        assert!(state.allow_at(other, start + std::time::Duration::from_secs(2)));
        // Window resets after claim_window elapses.
        assert!(state.allow_at(ip, start + std::time::Duration::from_secs(10)));
        assert!(state.allow_at(ip, start + std::time::Duration::from_secs(11)));
        assert!(!state.allow_at(ip, start + std::time::Duration::from_secs(11)));
    }
}
