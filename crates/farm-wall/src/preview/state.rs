//! Tile state, the shared hub and the wake/throttle rules.

use super::*;

/// One tile: its connection state and the surface decoded video is pushed into.
#[derive(Clone, Default)]
pub struct TilePreview {
    /// LAN connection or relay session: a tile is never both.
    pub session: TileSession,
    pub state: PreviewState,
    /// Present when the platform has a video decoder.
    pub surface: Option<NativeSurface>,
}

/// What a tile is attached to. Keeping this in one enum means a relay phase
/// can never exist on a LAN tile (and vice versa).
#[derive(Clone, Debug, PartialEq)]
pub enum TileSession {
    /// A `/ws/preview` or `/ws/stream` connection to a farm server.
    Lan { control: ControlState },
    /// A paired relay session.
    Relay {
        phase: RelayPhase,
        control: ControlState,
    },
}

impl Default for TileSession {
    fn default() -> Self {
        Self::Lan {
            control: ControlState::default(),
        }
    }
}

impl TilePreview {
    pub fn control(&self) -> &ControlState {
        match &self.session {
            TileSession::Lan { control } | TileSession::Relay { control, .. } => control,
        }
    }

    pub fn control_mut(&mut self) -> &mut ControlState {
        match &mut self.session {
            TileSession::Lan { control } | TileSession::Relay { control, .. } => control,
        }
    }

    /// The relay phase, `None` for a LAN tile.
    pub fn relay(&self) -> Option<&RelayPhase> {
        match &self.session {
            TileSession::Relay { phase, .. } => Some(phase),
            TileSession::Lan { .. } => None,
        }
    }

    pub fn relay_mut(&mut self) -> Option<&mut RelayPhase> {
        match &mut self.session {
            TileSession::Relay { phase, .. } => Some(phase),
            TileSession::Lan { .. } => None,
        }
    }
}

/// The relay session phase of one tile, reported to the wall.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RelayPhase {
    /// Not a relay tile.
    #[default]
    None,
    /// Opening `/ws/client` and sending the claim.
    Connecting,
    /// The relay accepted the pairing code.
    Claimed,
    /// Exchanging keys and proofs with the agent.
    Handshaking,
    /// The encrypted channel is up; frames are flowing.
    Active,
    /// The session ended; a new code is required (codes are single use).
    Ended(String),
}

/// Maximum device log lines retained per tile for the focus-mode Logs pane.
pub const MAX_TILE_LOGS: usize = 200;

/// Recent decoder output (not packet counts) and local processing time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamSample {
    pub at: Instant,
    pub fps: f64,
    pub mbps: f64,
    pub delay_ms: f64,
}

/// What the wall shows for one tile's preview connection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewState {
    pub status: PreviewStatus,
    /// Screen size from `StreamInfo`, in device pixels.
    pub screen: Option<(u32, u32)>,
    /// Coded video frame size reported by the decoder (may include small
    /// right/bottom encoder macroblock padding relative to `screen`).
    pub coded: Option<(u32, u32)>,
    /// Video NALs received on the current stream.
    pub frames: u64,
    /// Frames the decoder handed to the surface.
    pub decoded: u64,
    pub sample: Option<StreamSample>,
    /// The last decode error, if any.
    pub decode_error: Option<String>,
    /// The last device log line forwarded by the agent (warnings, capture errors).
    pub last_log: Option<String>,
    /// Bounded recent device log lines for the focus-mode Logs tab.
    pub logs: VecDeque<String>,
    /// Input frames a relay session dropped (view scope or a dead channel).
    pub dropped_input: u64,
    /// Active remote data transport (`Relay` E2EE WS vs `DirectP2p` QUIC).
    pub transport: RelayTransport,
    /// Human-readable device name learned from an encrypted P2P/DHT offer.
    pub remote_name: Option<String>,
    /// Developer-settings values and the last agent answer.
    pub dev: DevState,
    /// Last ABR target reported by the agent (control sessions only).
    pub hint: Option<EncoderHint>,
    /// Benchmark-only: a magenta border marks the moment the autotap was
    /// queued so a screen recording can measure the feedback delay.
    pub autotap_flash: bool,
}

/// What the wall knows about a tile's developer settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevState {
    /// Latest value per catalog key (`None` = unreadable/unsupported).
    pub values: BTreeMap<String, Option<String>>,
    /// Last result message from the agent.
    pub message: Option<String>,
    /// Whether that result succeeded.
    pub ok: Option<bool>,
    /// The last request id sent to the agent; an older answer is ignored.
    pub requested: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PreviewStatus {
    /// No connection yet, or retrying after `err`.
    Connecting(Option<String>),
    /// Connected, `StreamInfo` received, waiting for the first video NAL.
    Waiting,
    /// The agent is setting up the iOS developer image.
    PreparingDisplay,
    /// The connection is healthy but the agent could not open the display.
    CaptureUnavailable(String),
    /// Video NALs are flowing.
    Live,
    /// A relay session ended; it does not reconnect because its code is used up.
    Ended(String),
}

impl Default for PreviewStatus {
    fn default() -> Self {
        PreviewStatus::Connecting(None)
    }
}

/// The control session of one tile.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ControlState {
    /// Read-only preview.
    #[default]
    Off,
    /// Control requested; the stream connection is not open yet.
    Connecting,
    /// Connected to `/ws/stream`; input is sent to the device.
    Active,
    /// The device was busy (WS 1013); the tile is back on preview.
    Rejected(String),
}

impl ControlState {
    /// Whether the tile is in (or entering) control mode.
    pub fn is_on(&self) -> bool {
        matches!(self, ControlState::Connecting | ControlState::Active)
    }
}

/// Shared handle to the preview/control runtime.
#[derive(Clone, Default)]
pub struct PreviewHub {
    inner: Arc<HubInner>,
}

#[derive(Default)]
pub(super) struct HubInner {
    states: Mutex<HashMap<String, TilePreview>>,
    tasks: Mutex<HashMap<String, DeviceTask>>,
    /// Relay sessions by device id. They survive device-list syncs and only
    /// [`PreviewHub::stop_relay`] removes them.
    relays: Mutex<HashMap<String, RelayTask>>,
    /// Per-tile capture hooks (instant screenshot slot + optional Annex-B recorder).
    captures: Mutex<HashMap<String, CaptureHooks>>,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    waker: Mutex<Option<Waker>>,
    last_wake: Mutex<Option<Instant>>,
    /// When each tile's decode counters were last pushed into its state.
    last_counter: Mutex<HashMap<String, Instant>>,
    dirty: AtomicBool,
    /// Ids whose tile state changed since the last `take_updates`.
    dirty_ids: Mutex<HashSet<String>>,
    /// Ids removed since the last `take_updates`.
    removed_ids: Mutex<HashSet<String>>,
}

/// Cached H.264 SPS/PPS parameter sets for mid-stream recording startup.
pub(super) type H264ParamsCache = Arc<Mutex<(Option<Vec<u8>>, Option<Vec<u8>>)>>;

/// Per-tile screenshot and video recording handles shared with the decode thread.
#[derive(Clone)]
pub(super) struct CaptureHooks {
    snapshot: FrameSnapshotSlot,
    codec: Arc<AtomicU8>,
    recording_active: Arc<AtomicBool>,
    recorder: Arc<Mutex<Option<ActiveRecorder>>>,
    h264_params: H264ParamsCache,
}

impl HubInner {
    pub(super) fn register_capture_hooks(
        &self,
        device_id: &str,
        snapshot: FrameSnapshotSlot,
        codec: Arc<AtomicU8>,
        recording_active: Arc<AtomicBool>,
        recorder: Arc<Mutex<Option<ActiveRecorder>>>,
        h264_params: H264ParamsCache,
    ) {
        self.captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                device_id.to_string(),
                CaptureHooks {
                    snapshot,
                    codec,
                    recording_active,
                    recorder,
                    h264_params,
                },
            );
    }
}

/// One device's background connection and its input/control channels.
struct DeviceTask {
    /// Server this connection belongs to; a device that moves servers is
    /// reconnected against the new one.
    base_url: String,
    abort: tokio::task::AbortHandle,
    input: mpsc::Sender<Frame>,
    /// `true` while the tile wants `/ws/stream` instead of `/ws/preview`.
    mode: watch::Sender<bool>,
}

/// A relay tile's background tasks: the session, its event pump and the input
/// queue the wall's control UI feeds.
struct RelayTask {
    session: tokio::task::AbortHandle,
    pump: tokio::task::AbortHandle,
    input: mpsc::Sender<Frame>,
}

impl PreviewHub {
    /// Starts the runtime thread that owns every connection. Safe to call
    /// more than once (later calls do nothing); normally called from
    /// `App::on_ready`.
    pub fn start(&self) {
        // rustls needs an explicit process-wide provider before the first
        // `wss://` dial (tokio-tungstenite enables rustls without one).
        #[allow(deprecated)] // rustls 0.23.49 deprecates the non-PQ ring provider.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut slot = self.inner.runtime.lock().expect("runtime lock");
        if slot.is_some() {
            return;
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
            .expect("build the preview runtime");
        *slot = Some(runtime.handle().clone());
        drop(slot);
        std::thread::Builder::new()
            .name("farm-wall-previews".into())
            .spawn(move || runtime.block_on(std::future::pending::<()>()))
            .expect("spawn the preview runtime thread");
    }

    /// Installs the UI waker (called from `AppSpec::setup`).
    pub fn set_waker(&self, waker: Waker) {
        *self.inner.waker.lock().expect("waker lock") = Some(waker.clone());
        let surfaces: Vec<NativeSurface> = self
            .inner
            .states
            .lock()
            .expect("states lock")
            .values()
            .filter_map(|tile| tile.surface.clone())
            .collect();
        for surface in surfaces {
            surface.set_waker(waker.clone());
        }
    }

    /// Keeps exactly one connection per device id: aborts the rest, starts the
    /// new ones. `targets` are `(device id, server base URL)` pairs, so every
    /// tile talks to the server that listed its device; a device that moved
    /// servers reconnects against the new one. Relay tiles are not touched:
    /// their ids stay alive across the sync no matter what the LAN device list
    /// says. Call it whenever the device list changes.
    pub fn sync(&self, targets: &[(String, String)]) {
        let runtime = self
            .inner
            .runtime
            .lock()
            .expect("runtime lock")
            .clone()
            .expect("preview runtime started");
        let relay_ids: Vec<String> = self
            .inner
            .relays
            .lock()
            .expect("relays lock")
            .keys()
            .cloned()
            .collect();
        let mut tasks = self.inner.tasks.lock().expect("tasks lock");
        let mut changed = false;
        let before = tasks.len();
        tasks.retain(|id, task| {
            let keep = targets
                .iter()
                .any(|(target_id, base)| target_id == id && base == &task.base_url);
            if !keep {
                task.abort.abort();
            }
            keep
        });
        changed |= tasks.len() != before;
        for (id, base_url) in targets {
            // A relay owns this id: a second connection would fight over the tile.
            if relay_ids.contains(id) || tasks.contains_key(id) {
                continue;
            }
            let surface = VideoDecoder::is_supported().then(NativeSurface::new);
            if let Some(surface) = &surface
                && let Some(waker) = self.inner.waker.lock().expect("waker lock").clone()
            {
                surface.set_waker(waker);
            }
            self.inner.states.lock().expect("states lock").insert(
                id.clone(),
                TilePreview {
                    surface: surface.clone(),
                    ..TilePreview::default()
                },
            );
            self.inner
                .dirty_ids
                .lock()
                .expect("dirty lock")
                .insert(id.clone());
            let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
            let (mode_tx, mode_rx) = watch::channel(false);
            let inner = Arc::clone(&self.inner);
            let task = runtime.spawn(run_connection(
                base_url.clone(),
                id.clone(),
                surface,
                inner,
                input_rx,
                mode_rx,
                mode_tx.clone(),
            ));
            tasks.insert(
                id.clone(),
                DeviceTask {
                    base_url: base_url.clone(),
                    abort: task.abort_handle(),
                    input: input_tx,
                    mode: mode_tx,
                },
            );
            changed = true;
        }
        let wanted: Vec<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
        {
            let mut states = self.inner.states.lock().expect("states lock");
            let mut removed = Vec::new();
            states.retain(|id, _| {
                let keep = wanted.contains(&id.as_str()) || relay_ids.contains(id);
                if !keep {
                    removed.push(id.clone());
                }
                keep
            });
            if !removed.is_empty() {
                changed = true;
                let mut removed_ids = self.inner.removed_ids.lock().expect("removed lock");
                for id in removed {
                    removed_ids.insert(id);
                }
            }
        }
        drop(tasks);
        if changed {
            self.inner.dirty.store(true, Ordering::SeqCst);
            wake(&self.inner, true);
        }
    }

    /// Starts a relay viewer session for `target` and adds its tile. Returns
    /// `false` when a relay session for the same device id is already running.
    /// The tile survives device-list syncs until [`PreviewHub::stop_relay`];
    /// unlike LAN tiles it never reconnects, because its code is single use.
    pub fn start_relay(&self, target: RelayTarget) -> bool {
        let runtime = self
            .inner
            .runtime
            .lock()
            .expect("runtime lock")
            .clone()
            .expect("preview runtime started");
        let device_id = target.device_id.clone();
        let mut relays = self.inner.relays.lock().expect("relays lock");
        if relays.contains_key(&device_id) {
            return false;
        }
        // A LAN connection for the same id would fight over the tile state.
        if let Some(task) = self
            .inner
            .tasks
            .lock()
            .expect("tasks lock")
            .remove(&device_id)
        {
            task.abort.abort();
        }
        let surface = VideoDecoder::is_supported().then(NativeSurface::new);
        if let Some(surface) = &surface
            && let Some(waker) = self.inner.waker.lock().expect("waker lock").clone()
        {
            surface.set_waker(waker);
        }
        self.inner.states.lock().expect("states lock").insert(
            device_id.clone(),
            TilePreview {
                state: PreviewState::default(),
                session: TileSession::Relay {
                    phase: RelayPhase::Connecting,
                    control: ControlState::default(),
                },
                surface: surface.clone(),
            },
        );

        let (events_tx, mut events_rx) = mpsc::channel(relay::EVENT_QUEUE);
        let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
        let autotap_input = input_tx.clone();
        let stats = RelayStats::default();
        let metrics = MediaMetrics::default();
        let decode = spawn_decoder(
            surface,
            Arc::clone(&self.inner),
            device_id.clone(),
            metrics.clone(),
        );
        let video_sink = relay::VideoSink::new(
            {
                let decode = decode.clone();
                move |info: &StreamInfo| decode.announce(info)
            },
            {
                let decode = decode.clone();
                let inner = Arc::clone(&self.inner);
                let live_id = device_id.clone();
                move |nal: &VideoNal| {
                    let accepted = decode.push(nal);
                    update_if(&inner, &live_id, live_once);
                    accepted
                }
            },
        );
        let session = runtime.spawn(relay::run_with_video_sink(
            target,
            events_tx,
            input_rx,
            stats.clone(),
            metrics.clone(),
            Some(video_sink),
        ));
        let inner = Arc::clone(&self.inner);
        let pump_id = device_id.clone();
        let pump = runtime.spawn(async move {
            // Keep the decode feed alive until the relay pump exits.
            let _keep_decode = decode;
            while let Some(event) = events_rx.recv().await {
                match event {
                    RelayEvent::Status(status) => {
                        let (phase, mapped, control) = relay_status(status);
                        let dropped = stats.dropped_input();
                        update(
                            &inner,
                            &pump_id,
                            move |tile| {
                                if let Some(current) = tile.relay_mut() {
                                    *current = phase;
                                }
                                tile.state.status = mapped;
                                tile.state.dropped_input = dropped;
                                if let Some(control) = control {
                                    *tile.control_mut() = control;
                                }
                            },
                            true,
                        );
                    }
                    RelayEvent::Transport(transport) => {
                        update(
                            &inner,
                            &pump_id,
                            move |tile| {
                                tile.state.transport = transport;
                            },
                            true,
                        );
                    }
                    RelayEvent::DeviceName(name) => {
                        update(
                            &inner,
                            &pump_id,
                            move |tile| {
                                tile.state.remote_name = Some(name);
                            },
                            true,
                        );
                    }
                    RelayEvent::Frame(frame) => {
                        let force_wake =
                            matches!(frame, Frame::StreamInfo(_) | Frame::ControlFrame(_));
                        update(
                            &inner,
                            &pump_id,
                            |tile| apply(&mut tile.state, frame),
                            force_wake,
                        );
                    }
                }
            }
        });
        // Benchmark hook: once the relay tile is active and `delay_ms` has
        // elapsed, inject one center tap and print a wall-clock marker so a
        // screen recording can be matched to it. Off unless the env is set.
        if let Some(delay_ms) = std::env::var("FARM_WALL_AUTOTAP_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            let input = autotap_input;
            let inner = Arc::clone(&self.inner);
            let id = device_id.clone();
            runtime.spawn(async move {
                loop {
                    let active = inner
                        .states
                        .lock()
                        .expect("states lock")
                        .get(&id)
                        .is_some_and(|tile| tile.relay() == Some(&RelayPhase::Active));
                    if active {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis())
                    .unwrap_or(0);
                eprintln!("farm-wall autotap at {at_ms}");
                update(&inner, &id, |tile| tile.state.autotap_flash = true, true);
                let key = std::env::var("FARM_WALL_AUTOKEY").ok();
                if let Some(name) = key {
                    if std::env::var("FARM_WALL_AUTOPRE_TAP").is_ok_and(|value| value == "1") {
                        // Give the key something to navigate back from.
                        let _ = input.send(Frame::tap(0.5, 0.5)).await;
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                    }
                    let frame = match name.as_str() {
                        "back" => Frame::key(device_farm_protocol::Key::Back),
                        "recents" => Frame::key(device_farm_protocol::Key::Recents),
                        "home" => Frame::key(device_farm_protocol::Key::Home),
                        other => {
                            eprintln!("farm-wall: unknown autokey {other}");
                            return;
                        }
                    };
                    eprintln!("farm-wall autokey {name} at {at_ms}");
                    let _ = input.send(frame).await;
                } else {
                    let _ = input.send(Frame::tap(0.5, 0.5)).await;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                update(&inner, &id, |tile| tile.state.autotap_flash = false, true);
            });
        }
        self.inner
            .dirty_ids
            .lock()
            .expect("dirty lock")
            .insert(device_id.clone());
        relays.insert(
            device_id,
            RelayTask {
                session: session.abort_handle(),
                pump: pump.abort_handle(),
                input: input_tx,
            },
        );
        drop(relays);
        self.inner.dirty.store(true, Ordering::SeqCst);
        wake(&self.inner, true);
        true
    }

    /// Clears buffered device log lines for one tile.
    pub fn clear_logs(&self, device_id: &str) {
        update(
            &self.inner,
            device_id,
            |tile| {
                tile.state.logs.clear();
                tile.state.last_log = None;
            },
            true,
        );
    }

    /// Captures the most recently decoded frame of `device_id` as cropped RGBA8.
    pub fn snapshot_rgba(
        &self,
        device_id: &str,
        crop: Option<(u32, u32)>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let slot = self
            .inner
            .captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(device_id)
            .map(|h| h.snapshot.clone())?;
        slot.snapshot_rgba(crop)
    }

    /// Starts client-side Annex-B video recording for `device_id` (works for
    /// local USB, LAN, Relay, and Direct P2P streams alike).
    pub fn start_recording(&self, device_id: &str, device_name: &str) -> Result<(), String> {
        let hooks = self
            .inner
            .captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(device_id)
            .cloned()
            .ok_or_else(|| "no active video stream to record".to_string())?;
        let codec = VideoCodec::from_u8(hooks.codec.load(Ordering::Relaxed));
        let mut rec = ActiveRecorder::start(device_name, codec)?;
        if matches!(codec, VideoCodec::H264) {
            let (sps, pps) = hooks
                .h264_params
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            rec.seed_h264_params(sps, pps);
        }
        *hooks
            .recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rec);
        hooks.recording_active.store(true, Ordering::Relaxed);
        let _ = self.send_input(device_id, Frame::KeyframeReq);
        Ok(())
    }

    /// Hand full recorders to the same background finalizer as the Stop button.
    pub fn take_stopped_recorders(&self) -> Vec<ActiveRecorder> {
        let captures = self
            .inner
            .captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        captures
            .values()
            .filter_map(|hooks| {
                if !hooks.recording_active.load(Ordering::Relaxed) {
                    return None;
                }
                let mut slot = hooks.recorder.try_lock().ok()?;
                if !slot.as_ref()?.stopped() {
                    return None;
                }
                hooks.recording_active.store(false, Ordering::Relaxed);
                slot.take()
            })
            .collect()
    }

    /// Stops client-side recording for `device_id` and returns the active
    /// recorder so the caller can finalize/remux it on a background thread.
    pub fn take_recorder(&self, device_id: &str) -> Option<ActiveRecorder> {
        let hooks = self
            .inner
            .captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(device_id)
            .cloned()?;
        hooks.recording_active.store(false, Ordering::Relaxed);
        hooks
            .recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// When an active client-side recording started for `device_id`, if any.
    pub fn recording_started_at(&self, device_id: &str) -> Option<Instant> {
        let hooks = self
            .inner
            .captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(device_id)
            .cloned()?;
        if !hooks.recording_active.load(Ordering::Relaxed) {
            return None;
        }
        hooks
            .recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(ActiveRecorder::started_at)
    }

    /// Stops one relay session and removes its tile (the wall's Disconnect
    /// action). Returns `false` when no relay session has that device id.
    pub fn stop_relay(&self, device_id: &str) -> bool {
        let Some(task) = self
            .inner
            .relays
            .lock()
            .expect("relays lock")
            .remove(device_id)
        else {
            return false;
        };
        task.session.abort();
        task.pump.abort();
        self.inner
            .states
            .lock()
            .expect("states lock")
            .remove(device_id);
        self.inner
            .removed_ids
            .lock()
            .expect("removed lock")
            .insert(device_id.to_string());
        self.inner.dirty.store(true, Ordering::SeqCst);
        wake(&self.inner, true);
        true
    }

    /// Switches one tile between read-only preview and an exclusive control
    /// stream. Returns `false` when the device has no connection to switch.
    pub fn set_control(&self, device_id: &str, enabled: bool) -> bool {
        let mode = {
            let tasks = self.inner.tasks.lock().expect("tasks lock");
            tasks.get(device_id).map(|task| task.mode.clone())
        };
        let Some(mode) = mode else { return false };
        update(
            &self.inner,
            device_id,
            |tile| {
                *tile.control_mut() = if enabled {
                    ControlState::Connecting
                } else {
                    ControlState::Off
                };
                if !enabled {
                    // Dev values belong to the control session that read them.
                    tile.state.dev = DevState::default();
                }
            },
            true,
        );
        let _ = mode.send(enabled);
        true
    }

    /// A control stream can request a fresh picture directly. A read-only
    /// preview reconnects so the server requests one without acquiring control.
    pub fn retry_capture(&self, device_id: &str) {
        if self.send_input(device_id, Frame::KeyframeReq) {
            return;
        }
        let tasks = self.inner.tasks.lock().expect("tasks lock");
        if let Some(task) = tasks.get(device_id) {
            task.mode.send_modify(|_| {});
        }
    }

    /// Queues one input frame on the device's connection (LAN control stream
    /// or relay control session). Returns `false` when the tile is not
    /// controlling, has no connection, or its queue is full.
    pub fn send_input(&self, device_id: &str, frame: Frame) -> bool {
        {
            let relays = self.inner.relays.lock().expect("relays lock");
            if let Some(task) = relays.get(device_id) {
                // Lock order is relays -> states everywhere (see start_relay).
                let controlling = self
                    .inner
                    .states
                    .lock()
                    .expect("states lock")
                    .get(device_id)
                    .is_some_and(|tile| tile.control().is_on());
                return controlling && task.input.try_send(frame).is_ok();
            }
        }
        let tasks = self.inner.tasks.lock().expect("tasks lock");
        tasks
            .get(device_id)
            .is_some_and(|task| *task.mode.borrow() && task.input.try_send(frame).is_ok())
    }

    /// Queues one control message (developer settings) on the device's
    /// exclusive connection. Same rules as [`Self::send_input`].
    pub fn send_control(&self, device_id: &str, msg: ControlMsg) -> bool {
        if let ControlMsg::DevSettingRequest { request_id, action } = &msg {
            // Remember what we asked for so an older answer can be dropped,
            // and mirror single-key Set optimistically into hub state so
            // background video ticks never snap a toggle back mid-flight.
            let mut states = self.inner.states.lock().expect("states lock");
            if let Some(tile) = states.get_mut(device_id) {
                tile.state.dev.requested = Some(*request_id);
                if let device_farm_protocol::DevSettingAction::Set { key, value } = action {
                    tile.state
                        .dev
                        .values
                        .insert(key.clone(), Some(value.clone()));
                }
            }
        }
        self.send_input(device_id, Frame::control(msg))
    }

    /// The tiles that changed since the last call, and the ids that went away.
    /// Deltas stop a video stream from cloning the whole wall every 500 ms.
    pub fn take_updates(&self) -> Option<(HashMap<String, TilePreview>, Vec<String>)> {
        if !self.inner.dirty.swap(false, Ordering::SeqCst) {
            return None;
        }
        let ids: Vec<String> = self
            .inner
            .dirty_ids
            .lock()
            .expect("dirty lock")
            .drain()
            .collect();
        let removed: Vec<String> = self
            .inner
            .removed_ids
            .lock()
            .expect("removed lock")
            .drain()
            .collect();
        let states = self.inner.states.lock().expect("states lock");
        let changed = ids
            .into_iter()
            .filter_map(|id| states.get(&id).map(|tile| (id, tile.clone())))
            .collect();
        Some((changed, removed))
    }
}

/// Whether the decode counters may be pushed into the tile states now: at
/// most once per [`FRAME_WAKE_INTERVAL`], so video never rebuilds the view
/// once per NAL.
pub(super) fn counter_update_due(inner: &HubInner, device_id: &str) -> bool {
    let mut last = inner.last_counter.lock().expect("counter lock");
    let now = Instant::now();
    match last.get(device_id) {
        Some(at) if now.duration_since(*at) < FRAME_WAKE_INTERVAL => false,
        _ => {
            last.insert(device_id.to_string(), now);
            true
        }
    }
}

/// Applies `f` and marks the hub dirty only when it reports a visible change,
/// so high-rate updates (video) never rebuild the view per frame.
pub(super) fn update_if(
    inner: &HubInner,
    device_id: &str,
    f: impl FnOnce(&mut TilePreview) -> bool,
) {
    let visible = {
        let mut states = inner.states.lock().expect("states lock");
        let Some(tile) = states.get_mut(device_id) else {
            return;
        };
        f(tile)
    };
    if visible {
        inner
            .dirty_ids
            .lock()
            .expect("dirty lock")
            .insert(device_id.to_string());
        inner.dirty.store(true, Ordering::SeqCst);
        wake(inner, false);
    }
}

/// Counts a video NAL and marks the tile live; true only on the first one.
pub(super) fn live_once(tile: &mut TilePreview) -> bool {
    tile.state.frames += 1;
    let first = tile.state.status != PreviewStatus::Live;
    tile.state.status = PreviewStatus::Live;
    first
}

pub(super) fn update(
    inner: &HubInner,
    device_id: &str,
    f: impl FnOnce(&mut TilePreview),
    force_wake: bool,
) {
    {
        let mut states = inner.states.lock().expect("states lock");
        let Some(state) = states.get_mut(device_id) else {
            return;
        };
        f(state);
    }
    inner
        .dirty_ids
        .lock()
        .expect("dirty lock")
        .insert(device_id.to_string());
    inner.dirty.store(true, Ordering::SeqCst);
    wake(inner, force_wake);
}

fn wake(inner: &HubInner, force: bool) {
    let mut last = inner.last_wake.lock().expect("wake lock");
    if !force && last.is_some_and(|at| at.elapsed() < FRAME_WAKE_INTERVAL) {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    let waker = inner.waker.lock().expect("waker lock").clone();
    if let Some(waker) = waker {
        waker();
    }
}
