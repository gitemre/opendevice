//! Server state (D1): `Hub` — device registry, session bookkeeping, per-device
//! video fanout channel.
//!
//! Shared as `Arc<Hub>` in axum state. Metadata lives in `std::sync::Mutex`
//! maps with **sync-only critical sections** (R12): lock, clone/insert/remove,
//! unlock — never hold a lock across an `.await`. Per-device video state is a
//! short `std::sync::Mutex<VideoState>` guarding the GOP cache + broadcast
//! sender; `broadcast::send` is non-blocking and never awaits.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use device_farm_protocol::{
    Frame,
    frame::TelemetryPayload,
    types::{ControlMsg, DeviceInfo, DeviceStatus, StreamInfo},
};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::{logs::DeviceLogs, recordings::RecordingStore, video::VideoState};

/// Maximum concurrent app package uploads/installs across the server.
pub const MAX_CONCURRENT_INSTALLS: usize = 2;

/// Dedicated staging directory for uploaded `.apk`/`.ipa` packages before the
/// device agent installs them.
pub fn install_staging_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("opendevice-install-staging")
}

/// Ensures [`install_staging_dir`] exists as a real (non-symlink) directory
/// with owner-only (`0700`) permissions on Unix.
pub fn ensure_install_staging_dir() -> std::io::Result<std::path::PathBuf> {
    let dir = install_staging_dir();
    if let Ok(meta) = std::fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "install staging path is not a real directory",
            ));
        }
    } else {
        std::fs::create_dir_all(&dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Best-effort startup cleanup of leftover staged packages from a prior crash.
pub fn cleanup_stale_staged_installs() {
    let dir = install_staging_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Frames buffered per device video channel. Must exceed the GOP cache frame
/// cap with headroom for live frames published during cache replay (A4).
pub const VIDEO_CHANNEL_CAPACITY: usize = 512;

/// Control results buffered per device before the viewer sees a lag. Developer
/// setting answers are small and infrequent; a handful is plenty.
pub const DEV_RESULTS_CAPACITY: usize = 32;

/// Bounded capacity for commands pushed from server/viewers to a device agent.
/// Prevents a stalled device socket from growing memory without bound.
pub const CONTROL_CHANNEL_CAPACITY: usize = 256;

/// Default screen size used when `Register` doesn't carry one (the extended
/// fields arrive in the B1/D5 protocol patch).
pub const DEFAULT_SCREEN_WIDTH: u32 = 1080;
/// Default screen height (see [`DEFAULT_SCREEN_WIDTH`]).
pub const DEFAULT_SCREEN_HEIGHT: u32 = 2400;

/// Commands pushed to a connected device agent over its control channel.
#[derive(Debug)]
pub enum ServerCmd {
    /// Control-plane message, JSON-encoded into a `ControlFrame` on the wire.
    Control(ControlMsg),
    /// Raw frame passthrough (input relay, keyframe requests).
    Raw(Frame),
    /// Reaper/teardown: close the device socket.
    Shutdown,
}

/// Per-device registry entry.
pub struct DeviceEntry {
    /// Metadata as shown by `GET /api/devices`.
    pub info: DeviceInfo,
    /// Identity of the current WS connection; guards dedup/teardown races (R2).
    pub conn_id: Uuid,
    /// Push control frames (Acquire/Release/Ping) to the agent.
    pub control_tx: mpsc::Sender<ServerCmd>,
    /// Video fanout + latest GOP cache, shared with the device read loop.
    pub video: Arc<Mutex<VideoState>>,
    /// Log backlog + live fanout, shared with the device read loop.
    pub logs: Arc<DeviceLogs>,
    /// Agent-originated control results (developer settings) for the viewer.
    pub dev_results: broadcast::Sender<ControlMsg>,
    /// Active viewer session IDs currently attached to this device.
    /// Multiple viewers may watch and control the same device concurrently.
    pub sessions: HashSet<String>,
    /// Session ID sent to the agent in `ControlMsg::Acquire` when the first
    /// viewer joined; sent back in `ControlMsg::Release` only when the last
    /// viewer disconnects.
    pub agent_session_id: Option<String>,
    /// Video codec advertised by the agent (`None` = H.264, `Some("hevc")` = HEVC).
    pub codec: Option<String>,
}

impl DeviceEntry {
    /// New entry with fresh channels (used by tests without a live writer).
    pub fn new(info: DeviceInfo) -> Self {
        let (control_tx, _) = mpsc::channel(CONTROL_CHANNEL_CAPACITY);
        Self::with_control(info, control_tx)
    }

    /// New entry using an existing control channel (real device connection).
    pub fn with_control(info: DeviceInfo, control_tx: mpsc::Sender<ServerCmd>) -> Self {
        Self {
            info,
            conn_id: Uuid::new_v4(),
            control_tx,
            video: Arc::new(Mutex::new(VideoState::new(VIDEO_CHANNEL_CAPACITY))),
            logs: Arc::new(DeviceLogs::new()),
            dev_results: broadcast::channel(DEV_RESULTS_CAPACITY).0,
            sessions: HashSet::new(),
            agent_session_id: None,
            codec: None,
        }
    }
}

/// Server-side session bookkeeping (one user ↔ one device).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionEntry {
    pub id: String,
    pub device_id: String,
    pub owner: Option<String>,
    pub started_at: i64,
    pub last_activity: i64,
}

/// What a viewer gets at acquire time: everything is bound to the device
/// connection that existed when the session was created, so a later reconnect
/// cannot receive this session's Acquire/input/Release.
pub struct SessionLease {
    pub session: SessionEntry,
    pub device: DeviceInfo,
    pub codec: Option<String>,
    pub conn_id: Uuid,
    pub control_tx: mpsc::Sender<ServerCmd>,
    /// `true` when this viewer transitioned the device from 0 to 1 active
    /// sessions and should send `ControlMsg::Acquire` to the agent.
    pub first_viewer: bool,
    /// Latest GOP snapshot taken atomically with the live subscription.
    pub cached_video: Vec<Frame>,
    pub video_rx: broadcast::Receiver<Frame>,
    pub cached_logs: Vec<String>,
    pub log_rx: broadcast::Receiver<String>,
    /// Developer-setting results from the agent for this device connection.
    pub dev_rx: broadcast::Receiver<ControlMsg>,
}

/// Result of releasing one viewer session from [`Hub`].
pub struct ReleasedSession {
    pub session: SessionEntry,
    /// Present only when this release dropped the last active viewer on the
    /// device; callers send `ControlMsg::Release` with this agent session ID.
    pub final_agent_session_id: Option<String>,
}

/// Read-only video access for the monitor wall: no session, no status change.
pub struct PreviewLease {
    pub device: DeviceInfo,
    pub codec: Option<String>,
    pub control_tx: mpsc::Sender<ServerCmd>,
    pub cached_video: Vec<Frame>,
    pub video_rx: broadcast::Receiver<Frame>,
    pub cached_logs: Vec<String>,
    pub log_rx: broadcast::Receiver<String>,
}

/// Full duplex lease used by the host's E2EE WAN remote-share bridge so a
/// remote guest can watch and control a local USB device alongside the host.
pub struct BridgeLease {
    pub device: DeviceInfo,
    pub codec: Option<String>,
    pub control_tx: mpsc::Sender<ServerCmd>,
    pub cached_video: Vec<Frame>,
    pub video_rx: broadcast::Receiver<Frame>,
    pub log_rx: broadcast::Receiver<String>,
    pub dev_rx: broadcast::Receiver<ControlMsg>,
}

impl std::ops::Deref for SessionLease {
    type Target = SessionEntry;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

/// A viewer that sends no traffic for this long is disconnected.
pub const DEFAULT_VIEWER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// A device socket must send `Register` within this window.
pub const DEFAULT_DEVICE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Registry + sessions, shared via `Arc<Hub>`.
pub struct Hub {
    devices: Mutex<HashMap<String, DeviceEntry>>,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    /// Dropping a session's sender closes its viewer writer (reaper, reconnect).
    session_closes: Mutex<HashMap<String, watch::Sender<()>>>,
    /// Serializes acquire/release so the session, signal, and device state
    /// cannot be torn apart by a concurrent reaper/reconnect.
    session_ops: Mutex<()>,
    viewer_idle_timeout: Duration,
    device_handshake_timeout: Duration,
    recordings: Option<Arc<RecordingStore>>,
    auth_token: Option<String>,
    local_token: Option<String>,
    allow_remote_agents: bool,
    allow_lan_install: bool,
    server_id: String,
    server_name: String,
    lan_shared: Arc<AtomicBool>,
    sharing_notify: Arc<tokio::sync::Notify>,
    remote_shares: Arc<crate::remote_share::RemoteShareManager>,
    next_install_id: AtomicU64,
    pending_installs: Mutex<HashMap<u64, oneshot::Sender<(bool, String)>>>,
    install_semaphore: Arc<Semaphore>,
    active_installs: Mutex<HashSet<String>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            devices: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            session_closes: Mutex::new(HashMap::new()),
            session_ops: Mutex::new(()),
            viewer_idle_timeout: DEFAULT_VIEWER_IDLE_TIMEOUT,
            device_handshake_timeout: DEFAULT_DEVICE_HANDSHAKE_TIMEOUT,
            recordings: None,
            auth_token: None,
            local_token: None,
            allow_remote_agents: false,
            allow_lan_install: false,
            server_id: Uuid::new_v4().to_string(),
            server_name: crate::discovery::server_name(),
            lan_shared: Arc::new(AtomicBool::new(true)),
            sharing_notify: Arc::new(tokio::sync::Notify::new()),
            remote_shares: Arc::new(crate::remote_share::RemoteShareManager::new()),
            next_install_id: AtomicU64::new(1),
            pending_installs: Mutex::new(HashMap::new()),
            install_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_INSTALLS)),
            active_installs: Mutex::new(HashSet::new()),
        }
    }
}

/// Lock helper that recovers from poisoning (registry state is never corrupted
/// by a panicking holder — entries are plain data).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test/tuning hook for viewer liveness.
    pub fn with_viewer_idle_timeout(mut self, timeout: Duration) -> Self {
        self.viewer_idle_timeout = timeout;
        self
    }

    pub fn viewer_idle_timeout(&self) -> Duration {
        self.viewer_idle_timeout
    }

    /// Test/tuning hook for the device Register handshake.
    pub fn with_device_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.device_handshake_timeout = timeout;
        self
    }

    pub fn device_handshake_timeout(&self) -> Duration {
        self.device_handshake_timeout
    }

    /// Enable session recordings in `store` (main.rs; tests opt in).
    pub fn with_recordings(mut self, store: Arc<RecordingStore>) -> Self {
        self.recordings = Some(store);
        self
    }

    pub fn recordings(&self) -> Option<Arc<RecordingStore>> {
        self.recordings.clone()
    }

    /// Require a shared bearer/query token on all API and WebSocket endpoints
    /// (except `/health`). Passing `None` or an empty string disables auth.
    pub fn with_auth_token(mut self, token: Option<String>) -> Self {
        self.auth_token = token.filter(|t| !t.is_empty());
        self
    }

    pub fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref()
    }

    /// Per-launch secret token required on loopback requests (protecting the
    /// local desktop server from DNS rebinding, CSWSH, and malicious browser
    /// tabs) without forcing a password prompt on LAN teammates when LAN
    /// sharing is explicitly enabled.
    pub fn with_local_token(mut self, token: Option<String>) -> Self {
        self.local_token = token.filter(|t| !t.is_empty());
        self
    }

    pub fn local_token(&self) -> Option<&str> {
        self.local_token.as_deref()
    }

    /// Allow non-loopback device agents to register on `/ws/devices` without
    /// `FARM_AUTH_TOKEN`. Disabled by default.
    pub fn with_allow_remote_agents(mut self, allow: bool) -> Self {
        self.allow_remote_agents = allow;
        self
    }

    /// Whether non-loopback peers may register devices on `/ws/devices`.
    pub fn allow_remote_agents(&self) -> bool {
        self.allow_remote_agents || self.auth_token.is_some()
    }

    /// Allow unauthenticated non-loopback LAN peers to upload and install
    /// `.apk`/`.ipa` packages via `POST /api/devices/{id}/install`.
    pub fn with_allow_lan_install(mut self, allow: bool) -> Self {
        self.allow_lan_install = allow;
        self
    }

    /// Whether non-loopback LAN peers may install packages on attached devices.
    pub fn allow_lan_install(&self) -> bool {
        self.allow_lan_install || self.auth_token.is_some()
    }

    /// Global upload/install concurrency limiter.
    pub fn install_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.install_semaphore)
    }

    /// Marks `device_id` as having an active app install; returns `false` if
    /// another install is already in flight on that device.
    pub fn try_start_device_install(&self, device_id: &str) -> bool {
        lock(&self.active_installs).insert(device_id.to_string())
    }

    /// Clears the in-flight app install marker for `device_id`.
    pub fn finish_device_install(&self, device_id: &str) {
        lock(&self.active_installs).remove(device_id);
    }

    /// Control whether non-loopback LAN clients may connect to this server.
    pub fn with_lan_shared(self, shared: bool) -> Self {
        self.lan_shared.store(shared, Ordering::SeqCst);
        self
    }

    /// Returns the live control channel for `device_id` (if connected).
    pub fn device_control_tx(&self, device_id: &str) -> Option<mpsc::Sender<ServerCmd>> {
        let devices = lock(&self.devices);
        let entry = devices.get(device_id)?;
        if entry.info.status == DeviceStatus::Offline {
            return None;
        }
        Some(entry.control_tx.clone())
    }

    /// Allocates a unique install request ID and registers its completion channel.
    pub fn register_install_waiter(&self) -> (u64, oneshot::Receiver<(bool, String)>) {
        let id = self.next_install_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending_installs).insert(id, tx);
        (id, rx)
    }

    /// Removes an abandoned install waiter (e.g. on timeout or send failure).
    pub fn cancel_install_waiter(&self, request_id: u64) {
        lock(&self.pending_installs).remove(&request_id);
    }

    /// Completes a pending app install request when the device agent reports back.
    pub fn complete_install(&self, request_id: u64, ok: bool, message: String) {
        if let Some(tx) = lock(&self.pending_installs).remove(&request_id) {
            let _ = tx.send((ok, message));
        }
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn lan_shared(&self) -> bool {
        self.lan_shared.load(Ordering::Relaxed)
    }

    pub fn set_lan_shared(&self, shared: bool) {
        self.lan_shared.store(shared, Ordering::SeqCst);
        self.sharing_notify.notify_waiters();
    }

    pub fn sharing_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.sharing_notify)
    }

    pub fn remote_shares(&self) -> &Arc<crate::remote_share::RemoteShareManager> {
        &self.remote_shares
    }

    /// Upsert a device entry. Returns the replaced entry's info when this
    /// `device_id` was already registered (R2 dedup: the server is
    /// authoritative for device ids).
    pub fn register_device(&self, entry: DeviceEntry) -> Option<DeviceInfo> {
        let replaced = lock(&self.devices).insert(entry.info.id.clone(), entry);
        if let Some(old) = &replaced {
            // A reconnect supersedes the old connection: close its socket and
            // release all of its active sessions so stale viewers do not hang.
            let _ = old.control_tx.try_send(ServerCmd::Shutdown);
            for session_id in &old.sessions {
                self.release_session(session_id);
            }
        }
        replaced.map(|old| old.info)
    }

    /// Clone of a device's metadata.
    pub fn get_device(&self, id: &str) -> Option<DeviceInfo> {
        lock(&self.devices).get(id).map(|entry| entry.info.clone())
    }

    /// All devices, sorted by id (stable HTTP output).
    pub fn list_devices(&self) -> Vec<DeviceInfo> {
        let mut list: Vec<DeviceInfo> = lock(&self.devices)
            .values()
            .map(|entry| entry.info.clone())
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Remove a device unconditionally (tests / future reaper).
    pub fn remove_device(&self, id: &str) -> Option<DeviceEntry> {
        lock(&self.devices).remove(id)
    }

    /// Remove a device only if its connection is still `conn_id` (R2 guard).
    pub fn remove_device_if(&self, id: &str, conn_id: Uuid) -> Option<DeviceEntry> {
        let mut devices = lock(&self.devices);
        match devices.get(id) {
            Some(entry) if entry.conn_id == conn_id => devices.remove(id),
            _ => None,
        }
    }

    /// Connection closed: keep the entry listed, mark it `Offline`, and drop
    /// its session immediately. No-op if a newer Register replaced this
    /// connection (R2).
    pub fn mark_disconnected(&self, id: &str, conn_id: Uuid) -> bool {
        let (sessions, video) = {
            let mut devices = lock(&self.devices);
            match devices.get_mut(id) {
                Some(entry) if entry.conn_id == conn_id => {
                    entry.info.last_seen = now_millis();
                    entry.info.status = DeviceStatus::Offline;
                    entry.agent_session_id = None;
                    (
                        std::mem::take(&mut entry.sessions)
                            .into_iter()
                            .collect::<Vec<_>>(),
                        entry.video.clone(),
                    )
                }
                _ => return false,
            }
        };
        // A gone device cannot serve its viewers: release immediately and drop
        // the cached media instead of retaining it until restart.
        lock(&video).shutdown();
        for session_id in sessions {
            self.release_session(&session_id);
        }
        true
    }

    /// Viewer activity refreshes the session's `last_activity`.
    pub fn touch_session(&self, session_id: &str) {
        if let Some(session) = lock(&self.sessions).get_mut(session_id) {
            session.last_activity = now_millis();
        }
    }

    /// Any traffic from the current connection proves liveness (A5).
    pub fn touch_device(&self, id: &str, conn_id: Uuid) -> bool {
        match lock(&self.devices).get_mut(id) {
            Some(entry) if entry.conn_id == conn_id => {
                entry.info.last_seen = now_millis();
                true
            }
            _ => false,
        }
    }

    /// Snapshot devices that have been silent past `offline_after_ms`, with the
    /// connection id that was current at snapshot time.
    pub fn stale_devices(&self, now_ms: i64, offline_after_ms: i64) -> Vec<(String, Uuid)> {
        lock(&self.devices)
            .values()
            .filter(|entry| {
                entry.info.status != DeviceStatus::Offline
                    && now_ms.saturating_sub(entry.info.last_seen) > offline_after_ms
            })
            .map(|entry| (entry.info.id.clone(), entry.conn_id))
            .collect()
    }

    /// Mark offline only if the connection still matches the snapshot. A
    /// reconnect between snapshot and mark must win (R2).
    pub fn mark_offline_if(&self, id: &str, conn_id: Uuid) -> bool {
        let (sessions, video) = {
            let mut devices = lock(&self.devices);
            let Some(entry) = devices.get_mut(id) else {
                return false;
            };
            if entry.conn_id != conn_id || entry.info.status == DeviceStatus::Offline {
                return false;
            }
            entry.info.status = DeviceStatus::Offline;
            entry.agent_session_id = None;
            (
                std::mem::take(&mut entry.sessions)
                    .into_iter()
                    .collect::<Vec<_>>(),
                entry.video.clone(),
            )
        };
        lock(&video).shutdown();
        for session_id in sessions {
            self.release_session(&session_id);
        }
        true
    }

    /// Flag a device `Offline` and release all active sessions, if any. Returns
    /// one released session so the caller can log/notify. No-op when the device
    /// is unknown or already offline.
    pub fn mark_offline(&self, id: &str) -> Option<SessionEntry> {
        let (sessions, video) = {
            let mut devices = lock(&self.devices);
            let entry = devices.get_mut(id)?;
            if entry.info.status == DeviceStatus::Offline {
                return None;
            }
            entry.info.status = DeviceStatus::Offline;
            entry.agent_session_id = None;
            (
                std::mem::take(&mut entry.sessions)
                    .into_iter()
                    .collect::<Vec<_>>(),
                entry.video.clone(),
            )
        };
        lock(&video).shutdown();
        let mut first = None;
        for sid in sessions {
            if let Some(released) = self.release_session(&sid)
                && first.is_none()
            {
                first = Some(released);
            }
        }
        first
    }

    /// Control channel for pushing commands to a connected device.
    pub fn control_sender(&self, id: &str) -> Option<mpsc::Sender<ServerCmd>> {
        lock(&self.devices)
            .get(id)
            .map(|entry| entry.control_tx.clone())
    }

    /// Read-only preview lease: device info + cached GOP + live subscription.
    /// Does not touch the device status, session map, or control channel.
    pub fn preview_lease(&self, id: &str) -> Option<PreviewLease> {
        let (device, codec, control_tx, video, logs) = {
            let devices = lock(&self.devices);
            let entry = devices.get(id)?;
            if !matches!(entry.info.status, DeviceStatus::Idle | DeviceStatus::Busy) {
                return None;
            }
            (
                entry.info.clone(),
                entry.codec.clone(),
                entry.control_tx.clone(),
                entry.video.clone(),
                entry.logs.clone(),
            )
        };
        let (cached_video, video_rx) = lock(&video).snapshot_and_subscribe();
        let (cached_logs, log_rx) = logs.snapshot_and_subscribe();
        Some(PreviewLease {
            device,
            codec,
            control_tx,
            cached_video,
            video_rx,
            cached_logs,
            log_rx,
        })
    }

    /// Duplex stream lease for the host's on-demand E2EE remote-share bridge.
    pub fn bridge_lease(&self, id: &str) -> Option<BridgeLease> {
        let (device, codec, control_tx, video, logs, dev_rx) = {
            let devices = lock(&self.devices);
            let entry = devices.get(id)?;
            if !matches!(entry.info.status, DeviceStatus::Idle | DeviceStatus::Busy) {
                return None;
            }
            (
                entry.info.clone(),
                entry.codec.clone(),
                entry.control_tx.clone(),
                entry.video.clone(),
                entry.logs.clone(),
                entry.dev_results.subscribe(),
            )
        };
        let (cached_video, video_rx) = lock(&video).snapshot_and_subscribe();
        let (_, log_rx) = logs.snapshot_and_subscribe();
        Some(BridgeLease {
            device,
            codec,
            control_tx,
            cached_video,
            video_rx,
            log_rx,
            dev_rx,
        })
    }

    /// Apply stream geometry and codec updates reported by the device agent.
    pub fn apply_stream_info(&self, device_id: &str, conn_id: Uuid, info: &StreamInfo) -> bool {
        match lock(&self.devices).get_mut(device_id) {
            Some(entry) if entry.conn_id == conn_id => {
                if info.screen_width > 0 && info.screen_height > 0 {
                    entry.info.screen_width = info.screen_width;
                    entry.info.screen_height = info.screen_height;
                }
                entry.codec = info.codec.clone();
                entry.info.last_seen = now_millis();
                true
            }
            _ => false,
        }
    }

    /// Subscribe to a device's live video only (no GOP snapshot). Viewer
    /// sessions use `acquire_session`, which includes the cached GOP.
    pub fn video_subscriber(&self, id: &str) -> Option<broadcast::Receiver<Frame>> {
        let video = lock(&self.devices).get(id)?.video.clone();
        Some(lock(&video).subscribe())
    }

    /// Append one device log line from the current connection (stale
    /// connections are ignored by `conn_id`, R2).
    pub fn append_log(&self, device_id: &str, conn_id: Uuid, line: String) -> bool {
        let logs = match lock(&self.devices).get(device_id) {
            Some(entry) if entry.conn_id == conn_id => Some(entry.logs.clone()),
            _ => None,
        };
        if let Some(logs) = logs {
            logs.push(line);
            true
        } else {
            false
        }
    }

    /// Apply telemetry from the current connection (stale connections are
    /// ignored by `conn_id`, R2).
    pub fn apply_telemetry(&self, payload: &TelemetryPayload, conn_id: Uuid) -> bool {
        match lock(&self.devices).get_mut(&payload.device_id) {
            Some(entry) if entry.conn_id == conn_id => {
                entry.info.battery_level = payload.battery_level;
                entry.info.temperature_celsius = payload.temperature_celsius;
                entry.info.last_seen = now_millis();
                true
            }
            _ => false,
        }
    }

    /// Attach a viewer session to an online device (`Idle` or `Busy`).
    /// Multiple viewers can control the same device concurrently; the lease
    /// binds the session to the device connection that was current at join
    /// time, and sets `first_viewer = true` only on the 0 → 1 transition.
    pub fn acquire_session(
        &self,
        device_id: &str,
        session_id: String,
        owner: Option<String>,
    ) -> Option<SessionLease> {
        let _ops = lock(&self.session_ops);
        let now = now_millis();
        let (
            device,
            codec,
            conn_id,
            control_tx,
            first_viewer,
            cached_video,
            video_rx,
            cached_logs,
            log_rx,
            dev_rx,
        ) = {
            let mut devices = lock(&self.devices);
            let entry = devices.get_mut(device_id)?;
            if !matches!(entry.info.status, DeviceStatus::Idle | DeviceStatus::Busy) {
                return None;
            }
            let first_viewer = entry.sessions.is_empty();
            if first_viewer {
                entry.agent_session_id = Some(session_id.clone());
            }
            entry.sessions.insert(session_id.clone());
            entry.info.status = DeviceStatus::Busy;
            let video = entry.video.clone();
            let logs = entry.logs.clone();
            let (cached_video, video_rx) = lock(&video).snapshot_and_subscribe();
            let (cached_logs, log_rx) = logs.snapshot_and_subscribe();
            let dev_rx = entry.dev_results.subscribe();
            (
                entry.info.clone(),
                entry.codec.clone(),
                entry.conn_id,
                entry.control_tx.clone(),
                first_viewer,
                cached_video,
                video_rx,
                cached_logs,
                log_rx,
                dev_rx,
            )
        };
        let session = SessionEntry {
            id: session_id,
            device_id: device_id.to_string(),
            owner,
            started_at: now,
            last_activity: now,
        };
        lock(&self.sessions).insert(session.id.clone(), session.clone());
        // Created with the session so release can never race a viewer's
        // subscription.
        let (close_tx, _) = watch::channel(());
        lock(&self.session_closes).insert(session.id.clone(), close_tx);
        Some(SessionLease {
            session,
            device,
            codec,
            conn_id,
            control_tx,
            first_viewer,
            cached_video,
            video_rx,
            cached_logs,
            log_rx,
            dev_rx,
        })
    }

    /// Relay one agent-originated control result to the viewer of the current
    /// device connection (stale connections are ignored by `conn_id`, R2).
    /// Returns `false` when the device is unknown/replaced or nobody listens.
    pub fn publish_dev_result(&self, device_id: &str, conn_id: Uuid, msg: ControlMsg) -> bool {
        let sender = match lock(&self.devices).get(device_id) {
            Some(entry) if entry.conn_id == conn_id => entry.dev_results.clone(),
            _ => return false,
        };
        sender.send(msg).is_ok()
    }

    /// Watch for external session teardown (reaper, device reconnect).
    pub fn session_close_receiver(&self, session_id: &str) -> Option<watch::Receiver<()>> {
        lock(&self.session_closes)
            .get(session_id)
            .map(watch::Sender::subscribe)
    }

    /// Release a session by id: drops the session, closes its viewer writer,
    /// and returns the device to `Idle` only when the last active viewer on
    /// that device has disconnected.
    pub fn release_session_with_status(&self, session_id: &str) -> Option<ReleasedSession> {
        let _ops = lock(&self.session_ops);
        let session = lock(&self.sessions).remove(session_id)?;
        lock(&self.session_closes).remove(session_id);
        let mut final_agent_session_id = None;
        let mut devices = lock(&self.devices);
        if let Some(entry) = devices.get_mut(&session.device_id)
            && entry.sessions.remove(session_id)
            && entry.sessions.is_empty()
        {
            // A disconnected device stays Offline; only a live one returns Idle.
            if entry.info.status != DeviceStatus::Offline {
                entry.info.status = DeviceStatus::Idle;
            }
            final_agent_session_id = entry.agent_session_id.take();
        }
        Some(ReleasedSession {
            session,
            final_agent_session_id,
        })
    }

    /// Release a session by id, returning the dropped [`SessionEntry`].
    pub fn release_session(&self, session_id: &str) -> Option<SessionEntry> {
        self.release_session_with_status(session_id)
            .map(|released| released.session)
    }

    /// Clone of a session entry.
    pub fn get_session(&self, id: &str) -> Option<SessionEntry> {
        lock(&self.sessions).get(id).cloned()
    }

    /// All sessions.
    pub fn list_sessions(&self) -> Vec<SessionEntry> {
        lock(&self.sessions).values().cloned().collect()
    }
}

/// Wall-clock millis (UTC) for `DeviceInfo`/`SessionEntry` timestamps.
pub fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::types::{DeviceStatus, Platform};

    fn device_info(id: &str) -> DeviceInfo {
        let now = now_millis();
        DeviceInfo {
            id: id.to_string(),
            name: format!("device-{id}"),
            platform: Platform::Android,
            model: None,
            os_version: None,
            serial: "unknown".to_string(),
            status: DeviceStatus::Idle,
            screen_width: DEFAULT_SCREEN_WIDTH,
            screen_height: DEFAULT_SCREEN_HEIGHT,
            density_dpi: None,
            battery_level: None,
            temperature_celsius: None,
            connected_at: now,
            last_seen: now,
        }
    }

    #[test]
    fn insert_and_remove_device() {
        let hub = Hub::new();
        let entry = DeviceEntry::new(device_info("dev-1"));
        assert!(hub.register_device(entry).is_none()); // first registration replaces nothing
        assert_eq!(hub.list_devices().len(), 1);
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Idle);
        assert!(hub.remove_device("dev-1").is_some());
        assert!(hub.list_devices().is_empty());
        assert!(hub.remove_device("dev-1").is_none());
    }

    #[test]
    fn duplicate_register_replaces() {
        let hub = Hub::new();
        hub.register_device(DeviceEntry::new(device_info("dev-1")));
        let mut second = DeviceEntry::new(device_info("dev-1"));
        second.info.name = "second".into();
        let replaced = hub.register_device(second);
        assert_eq!(replaced.unwrap().name, "device-dev-1");

        let listed = hub.list_devices();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "second");
    }

    #[test]
    fn acquire_marks_busy() {
        let hub = Hub::new();
        hub.register_device(DeviceEntry::new(device_info("dev-1")));
        let session = hub.acquire_session("dev-1", "sess-1".into(), None);
        assert!(session.is_some());
        let session = session.unwrap();
        assert_eq!(session.id, "sess-1");
        assert_eq!(session.device_id, "dev-1");
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Busy);
        assert_eq!(hub.get_session("sess-1").unwrap().id, "sess-1");
    }

    #[test]
    fn concurrent_viewers_share_device_until_last_releases() {
        let hub = Hub::new();
        hub.register_device(DeviceEntry::new(device_info("dev-1")));

        let first = hub
            .acquire_session("dev-1", "sess-1".into(), None)
            .expect("first viewer");
        assert!(first.first_viewer);

        let second = hub
            .acquire_session("dev-1", "sess-2".into(), None)
            .expect("second concurrent viewer");
        assert!(!second.first_viewer);
        assert_eq!(hub.list_sessions().len(), 2);
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Busy);

        // Releasing the first viewer keeps the device Busy and does not emit
        // a final agent release yet.
        let r1 = hub
            .release_session_with_status("sess-1")
            .expect("release first");
        assert!(r1.final_agent_session_id.is_none());
        assert_eq!(hub.list_sessions().len(), 1);
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Busy);

        // Releasing the last viewer returns the original agent session ID and
        // marks the device Idle.
        let r2 = hub
            .release_session_with_status("sess-2")
            .expect("release second");
        assert_eq!(r2.final_agent_session_id.as_deref(), Some("sess-1"));
        assert!(hub.list_sessions().is_empty());
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Idle);
    }

    #[test]
    fn offline_device_rejects_acquire() {
        let hub = Hub::new();
        hub.register_device(DeviceEntry::new(device_info("dev-1")));
        hub.mark_offline("dev-1");
        assert!(
            hub.acquire_session("dev-1", "sess-1".into(), None)
                .is_none()
        );
    }

    #[test]
    fn release_marks_idle_and_drops_session() {
        let hub = Hub::new();
        hub.register_device(DeviceEntry::new(device_info("dev-1")));
        hub.acquire_session("dev-1", "sess-1".into(), None);

        let released = hub.release_session("sess-1");
        assert!(released.is_some());
        assert_eq!(released.unwrap().id, "sess-1");
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Idle);
        assert!(hub.list_sessions().is_empty());
        assert!(hub.release_session("sess-1").is_none());
    }

    #[test]
    fn conn_id_guards_teardown() {
        let hub = Hub::new();
        let first = DeviceEntry::new(device_info("dev-1"));
        let first_conn = first.conn_id;
        hub.register_device(first);
        let second = DeviceEntry::new(device_info("dev-1"));
        let second_conn = second.conn_id;
        hub.register_device(second);

        // Stale connection closes: entry kept (new conn is current).
        assert!(!hub.mark_disconnected("dev-1", first_conn));
        assert_eq!(hub.list_devices().len(), 1);

        // Current connection closes: last_seen refreshed, still listed.
        let before = hub.get_device("dev-1").unwrap().last_seen;
        assert!(hub.mark_disconnected("dev-1", second_conn));
        assert!(hub.get_device("dev-1").unwrap().last_seen >= before);

        // remove_device_if only removes when the conn matches.
        assert!(hub.remove_device_if("dev-1", first_conn).is_none());
        assert!(hub.remove_device_if("dev-1", second_conn).is_some());
        assert!(hub.list_devices().is_empty());
    }

    #[test]
    fn mark_offline_if_ignores_stale_connection() {
        let hub = Hub::new();
        let now = now_millis();
        let mut info = device_info("dev-1");
        info.last_seen = now - 60_000;
        let old = DeviceEntry::new(info);
        let old_conn = old.conn_id;
        hub.register_device(old);

        let new = DeviceEntry::new(device_info("dev-1"));
        let new_conn = new.conn_id;
        hub.register_device(new);

        assert!(!hub.mark_offline_if("dev-1", old_conn));
        assert_eq!(hub.get_device("dev-1").unwrap().status, DeviceStatus::Idle);

        assert!(hub.mark_offline_if("dev-1", new_conn));
        assert_eq!(
            hub.get_device("dev-1").unwrap().status,
            DeviceStatus::Offline
        );
    }

    #[test]
    fn touch_refreshes_last_seen_for_current_connection() {
        let hub = Hub::new();
        let mut info = device_info("dev-1");
        info.last_seen = 1;
        let entry = DeviceEntry::new(info);
        let conn_id = entry.conn_id;
        hub.register_device(entry);

        assert!(hub.touch_device("dev-1", conn_id));
        assert!(hub.get_device("dev-1").unwrap().last_seen > 1);
        assert!(!hub.touch_device("dev-1", Uuid::new_v4()));
    }

    #[test]
    fn apply_telemetry_updates_device() {
        let hub = Hub::new();
        let entry = DeviceEntry::new(device_info("dev-1"));
        let conn_id = entry.conn_id;
        hub.register_device(entry);

        let payload = TelemetryPayload {
            device_id: "dev-1".into(),
            battery_level: Some(0.5),
            temperature_celsius: Some(31.0),
            fps_streaming: None,
        };
        assert!(hub.apply_telemetry(&payload, conn_id));
        let info = hub.get_device("dev-1").unwrap();
        assert!((info.battery_level.unwrap() - 0.5).abs() < 1e-6);
        assert!((info.temperature_celsius.unwrap() - 31.0).abs() < 1e-6);

        // Unknown device → false.
        let unknown = TelemetryPayload {
            device_id: "dev-404".into(),
            battery_level: Some(1.0),
            temperature_celsius: None,
            fps_streaming: None,
        };
        assert!(!hub.apply_telemetry(&unknown, conn_id));
    }

    #[test]
    fn logs_from_stale_connection_are_ignored() {
        let hub = Hub::new();
        let first = DeviceEntry::new(device_info("dev-1"));
        let stale_conn = first.conn_id;
        hub.register_device(first);
        let second = DeviceEntry::new(device_info("dev-1"));
        let current_conn = second.conn_id;
        hub.register_device(second);

        assert!(!hub.append_log("dev-1", stale_conn, "stale".into()));
        assert!(hub.append_log("dev-1", current_conn, "current".into()));
        let lease = hub.acquire_session("dev-1", "sess-1".into(), None).unwrap();
        assert_eq!(lease.cached_logs, vec!["current"]);
    }

    #[test]
    fn telemetry_from_stale_connection_is_ignored() {
        let hub = Hub::new();
        let first = DeviceEntry::new(device_info("dev-1"));
        let stale_conn = first.conn_id;
        hub.register_device(first);
        hub.register_device(DeviceEntry::new(device_info("dev-1")));

        let payload = TelemetryPayload {
            device_id: "dev-1".into(),
            battery_level: Some(0.1),
            temperature_celsius: Some(50.0),
            fps_streaming: None,
        };
        assert!(!hub.apply_telemetry(&payload, stale_conn));
        let info = hub.get_device("dev-1").unwrap();
        assert!(info.battery_level.is_none());
        assert!(info.temperature_celsius.is_none());
    }
}
