//! iOS backend: one [`IosBackend`] per USB device, driven through
//! [`IosTransport`].
//!
//! Discovery connects to usbmuxd, lists USB devices, and reads each device's
//! metadata from lockdown. Sessions emit `StreamInfo`, app and device logs,
//! and battery telemetry; app launch/terminate commands are forwarded to the
//! CoreDevice app service. Pointer, key, and text frames are translated by
//! [`IosInput`] over a HID session shared with the running display. LAN control
//! viewers start opening it on acquisition, other callers on first input.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use device_farm_protocol::{
    ControlMsg, Frame, Platform, StreamInfo,
    frame::is_valid_bundle_id,
    types::{AppAction, InputKind, ViewerStats},
};
use device_log_util::{LOG_LINES_PER_SECOND, LogRateLimiter, sanitize_log_line};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    AgentError, DeviceBackend, DeviceDescriptor, DeviceSession,
    abr::{ABR_ENV, AbrController, abr_enabled},
    cap_discovered,
    doctor::with_doctor_hint,
    h264::ScreenGeometry,
    ios::{
        input::IosInput,
        legacy::{
            GoIosRunnerHost, LEGACY_MIN_MAJOR, LegacyConfig, LegacyIosBackend, RunnerHost,
            assign_legacy_port, legacy_availability,
        },
        transport::{
            DdiStatus, IosBattery, IosDeviceEntry, IosDeviceInfo, IosDeviceSource, IosDisplay,
            IosHidSession, IosTransport, TransportFuture, UsbmuxdSource,
        },
        video::{
            DEFAULT_BITRATE_BPS, TARGET_FPS, VIDEO_QUEUE_CAPACITY, VideoPipeline, VideoQueue,
            hevc_passthrough_enabled, stream_codec,
        },
    },
};

/// Outbound device → viewer frame queue capacity.
const OUTBOUND_QUEUE_CAPACITY: usize = 128;
/// Inbound viewer → device frame queue capacity.
const INBOUND_QUEUE_CAPACITY: usize = 64;
/// How often battery telemetry is polled.
const TELEMETRY_INTERVAL_SECS: u64 = 10;
/// Upper bound for one app command (launch/terminate can take seconds).
const APP_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
/// Keep temporary capture restrictions separate from service discovery.
fn capture_failure(error: &AgentError, attempt: u32) -> (String, Duration) {
    if let AgentError::IosDdi(reason) = error {
        return ((*reason).into(), Duration::from_secs(30));
    }
    if let AgentError::IosDisplayUnavailable(status) = error {
        let hint = match status {
            DdiStatus::Listed { .. } => {
                "iOS lists a Developer Disk Image (DDI) but no display service. Unlock the iPhone and retry. If this persists, restart the phone."
            }
            DdiStatus::NotListed => {
                "Developer Disk Image (DDI) not mounted. Check Developer Mode, unlock the phone and retry."
            }
            DdiStatus::Unknown => {
                "iOS display service missing. Could not check the Developer Disk Image (DDI). Verify Developer Mode and DDI compatibility."
            }
        };
        return (hint.into(), Duration::from_secs(20));
    }
    let error = error.to_string();
    let lower = error.to_ascii_lowercase();
    // CoreDevice uses 9022 for several restrictions. Prefer its explicit reason.
    let restriction = if lower.contains("microphone or camera") {
        Some(
            "iOS paused capture because the microphone or camera is in use (9022). Stop using it to resume.",
        )
    } else if lower.contains("phone or voip call") {
        Some(
            "iOS paused screen capture during a phone or VoIP call (9022). End the call to resume.",
        )
    } else if error
        .split(|c: char| !c.is_ascii_digit())
        .any(|code| code == "9022")
    {
        Some(
            "iOS blocked screen capture (9022). Check for a phone or VoIP call, or an app using the camera or microphone.",
        )
    } else {
        None
    };
    if let Some(message) = restriction {
        return (message.into(), Duration::from_secs(5));
    }
    // Give transient tunnel failures two quick retries, then keep polling.
    let delay = if attempt < 3 {
        Duration::from_millis(800)
    } else {
        Duration::from_secs(10)
    };
    let detail: String = error
        .chars()
        .filter(|c| !c.is_control())
        .take(180)
        .collect();
    (format!("iOS screen capture failed. {detail}"), delay)
}

/// After a viewer input, the screen is expected to change. If no video frame
/// is sent within this window the capture is considered dead (display asleep
/// or the stream stuck after lock/unlock) and the session ends.
const VIDEO_STALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after the input before we ask the device for a fresh IDR.
const VIDEO_STALL_KEYFRAME_AFTER: Duration = Duration::from_secs(3);
/// Capabilities advertised by the iOS backend.
pub const IOS_CAPABILITIES: &[&str] = &[
    "screen",
    "input",
    "keys",
    "text",
    "apps",
    "logs",
    "telemetry",
];

/// Host-side iOS backend configuration.
#[derive(Debug, Clone, Default)]
pub struct IosConfig {
    /// Overrides the usbmuxd address (socket path, or `host:port` on every
    /// platform). Defaults to `USBMUXD_SOCKET_ADDRESS` or the platform default.
    pub usbmuxd_addr: Option<String>,
    /// Connection label sent to device services.
    pub label: Option<String>,
}

/// Per-device iOS backend attached through the usbmuxd/CoreDevice transport.
pub struct IosBackend {
    transport: Arc<dyn IosTransport>,
    descriptor: DeviceDescriptor,
}

impl IosBackend {
    /// Builds a backend for `transport`, reading its metadata once.
    pub async fn new(transport: Arc<dyn IosTransport>) -> Result<Self, AgentError> {
        let info = transport.device_info().await?;
        Ok(Self::from_info(transport, info))
    }

    /// Builds a backend from already-read lockdown metadata.
    pub fn from_info(transport: Arc<dyn IosTransport>, info: IosDeviceInfo) -> Self {
        Self {
            transport,
            descriptor: descriptor_for(&info),
        }
    }

    /// Transport shared by every session of this backend.
    pub fn transport(&self) -> &Arc<dyn IosTransport> {
        &self.transport
    }
}

impl std::fmt::Debug for IosBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IosBackend")
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}

impl DeviceBackend for IosBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        self.descriptor.clone()
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE_CAPACITY);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        tokio::spawn(run_session(
            self.transport.clone(),
            self.descriptor
                .os_version
                .as_deref()
                .and_then(parse_ios_major)
                .is_some_and(|major| major >= CORE_DEVICE_MIN_MAJOR),
            device_id.to_string(),
            session_id.to_string(),
            outbound_tx,
            inbound_rx,
            cancel_rx,
        ));
        DeviceSession {
            outbound: outbound_rx,
            inbound: inbound_tx,
            cancel: cancel_tx,
        }
    }
}

/// Builds a descriptor from lockdown metadata.
pub fn descriptor_for(info: &IosDeviceInfo) -> DeviceDescriptor {
    DeviceDescriptor {
        stable_key: info.udid.clone(),
        name: info.name.clone(),
        platform: Platform::Ios,
        model: info.model.clone(),
        os_version: info.os_version.clone(),
        capabilities: IOS_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_string())
            .collect(),
    }
}

/// Discovers iOS devices through usbmuxd.
///
/// Returns one backend per USB-connected device. Devices whose metadata
/// cannot be read are skipped with a warning rather than failing discovery.
pub async fn discover(config: IosConfig) -> Result<Vec<Arc<IosBackend>>, AgentError> {
    let source = UsbmuxdSource::new(
        config.usbmuxd_addr.as_deref(),
        config.label.as_deref().unwrap_or("device-farm-agent"),
    )
    .map_err(with_doctor_hint)?;
    discover_from(&source).await.map_err(with_doctor_hint)
}

/// Oldest iOS release served by CoreDevice developer services.
pub const CORE_DEVICE_MIN_MAJOR: u16 = 27;

/// Which iOS backend path serves one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IosPath {
    /// iOS 27+: CoreDevice developer services, no signing.
    CoreDevice,
    /// iOS 15-26: signed DeviceKit/XCUITest runner.
    Legacy,
    /// The device needs the legacy runner, but it is missing or invalid.
    LegacyUnavailable { reasons: Vec<String> },
}

/// Parses the major version from a lockdown `ProductVersion`.
pub fn parse_ios_major(version: &str) -> Option<u16> {
    version.trim().split('.').next()?.parse().ok()
}

/// Selects the backend path for one device from its OS version and the
/// configured legacy runner.
///
/// Unknown versions keep the existing CoreDevice attempt; a legacy device
/// without a usable runner reports why instead of silently failing.
pub fn select_ios_path(os_version: Option<&str>, legacy: Option<&LegacyConfig>) -> IosPath {
    let Some(major) = os_version.and_then(parse_ios_major) else {
        return IosPath::CoreDevice;
    };
    if major >= CORE_DEVICE_MIN_MAJOR {
        return IosPath::CoreDevice;
    }
    if major < LEGACY_MIN_MAJOR {
        return IosPath::LegacyUnavailable {
            reasons: vec![format!(
                "iOS {major} is older than the minimum supported version {LEGACY_MIN_MAJOR}; update the device"
            )],
        };
    }
    let availability = legacy_availability(legacy);
    if availability.available {
        IosPath::Legacy
    } else {
        IosPath::LegacyUnavailable {
            reasons: availability.issues,
        }
    }
}

/// Discovers iOS devices and routes each one to CoreDevice or the legacy
/// runner.
pub async fn discover_with_legacy(
    config: IosConfig,
    legacy: Option<LegacyConfig>,
) -> Result<Vec<Arc<dyn DeviceBackend>>, AgentError> {
    let source = UsbmuxdSource::new(
        config.usbmuxd_addr.as_deref(),
        config.label.as_deref().unwrap_or("device-farm-agent"),
    )
    .map_err(with_doctor_hint)?;
    discover_from_with_legacy(&source, legacy.as_ref())
        .await
        .map_err(with_doctor_hint)
}

/// Testable routing core: lists devices from any [`IosDeviceSource`] and
/// builds the backend each one needs.
///
/// Legacy devices whose runner is not configured are skipped with an
/// actionable error per missing asset.
pub async fn discover_from_with_legacy(
    source: &dyn IosDeviceSource,
    legacy: Option<&LegacyConfig>,
) -> Result<Vec<Arc<dyn DeviceBackend>>, AgentError> {
    let routes = route_ios_devices(source, legacy).await?;
    Ok(routes
        .into_iter()
        .filter_map(|route| match route {
            IosBackendRoute::CoreDevice(backend) => Some(backend as Arc<dyn DeviceBackend>),
            IosBackendRoute::Legacy(backend) => Some(backend as Arc<dyn DeviceBackend>),
            IosBackendRoute::Skipped { .. } => None,
        })
        .collect())
}

/// One discovered iOS device with the backend chosen for it.
///
/// Kept separate from [`discover_from_with_legacy`] so tests can inspect the
/// per-device runner port assignment (the `dyn DeviceBackend` erases it).
pub enum IosBackendRoute {
    CoreDevice(Arc<IosBackend>),
    Legacy(Arc<LegacyIosBackend>),
    Skipped { udid: String, reasons: Vec<String> },
}

/// Routes each discovered device to CoreDevice or the legacy runner.
///
/// Every legacy backend gets its own runner host port: the first one keeps
/// the configured port, later ones get a free ephemeral port. Sharing one
/// port would silently misroute input, apps, and video between devices.
pub async fn route_ios_devices(
    source: &dyn IosDeviceSource,
    legacy: Option<&LegacyConfig>,
) -> Result<Vec<IosBackendRoute>, AgentError> {
    let entries = source.devices().await?;
    let entries = cap_discovered(entries, "iOS");
    let mut routes = Vec::with_capacity(entries.len());
    let mut legacy_ports: Vec<u16> = Vec::new();
    for IosDeviceEntry { udid, transport } in entries {
        let info = match transport.device_info().await {
            Ok(info) => info,
            Err(error) => {
                tracing::warn!(
                    udid = %udid,
                    error = %error,
                    "skipping iOS device: failed to read its metadata"
                );
                continue;
            }
        };
        match select_ios_path(info.os_version.as_deref(), legacy) {
            IosPath::CoreDevice => {
                routes.push(IosBackendRoute::CoreDevice(Arc::new(
                    IosBackend::from_info(transport, info),
                )));
            }
            IosPath::Legacy => {
                let mut config = legacy
                    .expect("Legacy is only selected when a config is available")
                    .clone();
                match assign_legacy_port(&mut legacy_ports, config.host_port) {
                    Ok(port) => {
                        if port != config.host_port {
                            tracing::warn!(
                                udid = %udid,
                                preferred = config.host_port,
                                assigned = port,
                                "another legacy device already uses the configured runner port; assigning a free port"
                            );
                        }
                        config.host_port = port;
                        let host: Arc<dyn RunnerHost> =
                            Arc::new(GoIosRunnerHost::new(config.clone()));
                        routes.push(IosBackendRoute::Legacy(Arc::new(
                            LegacyIosBackend::from_info(transport, info, config, host),
                        )));
                    }
                    Err(error) => {
                        tracing::error!(udid = %udid, %error, "skipping legacy iOS device");
                        routes.push(IosBackendRoute::Skipped {
                            udid,
                            reasons: vec![error.to_string()],
                        });
                    }
                }
            }
            IosPath::LegacyUnavailable { reasons } => {
                for reason in &reasons {
                    tracing::error!(udid = %udid, "{reason}");
                }
                routes.push(IosBackendRoute::Skipped { udid, reasons });
            }
        }
    }
    Ok(routes)
}

/// Testable discovery core: lists devices from any [`IosDeviceSource`].
pub async fn discover_from(
    source: &dyn IosDeviceSource,
) -> Result<Vec<Arc<IosBackend>>, AgentError> {
    let entries = source.devices().await?;
    let entries = cap_discovered(entries, "iOS");
    let mut backends = Vec::with_capacity(entries.len());
    for IosDeviceEntry { udid, transport } in entries {
        match IosBackend::new(transport).await {
            Ok(backend) => backends.push(Arc::new(backend)),
            Err(error) => tracing::warn!(
                udid = %udid,
                error = %error,
                "skipping iOS device: failed to read its metadata"
            ),
        }
    }
    Ok(backends)
}

/// Tasks owned by one running session.
#[derive(Default)]
struct SessionResources {
    log_task: Option<JoinHandle<()>>,
    telemetry_task: Option<JoinHandle<()>>,
    video_task: Option<JoinHandle<()>>,
    /// Signals the video pipeline that the viewer asked for a keyframe.
    keyframe_tx: Option<mpsc::Sender<()>>,
    /// Latest viewer media stats; the video task owns the ABR controller.
    stats_tx: Option<mpsc::Sender<ViewerStats>>,
}

impl SessionResources {
    fn start_video(
        &mut self,
        display: Arc<dyn IosDisplay>,
        outbound: &mpsc::Sender<Frame>,
        video_frames: &Arc<AtomicU64>,
        info: &StreamInfo,
        geometry: &ScreenGeometry,
    ) {
        let (keyframe_tx, keyframe_rx) = mpsc::channel(1);
        self.keyframe_tx = Some(keyframe_tx);
        let (stats_tx, stats_rx) = mpsc::channel(1);
        self.stats_tx = Some(stats_tx);
        self.video_task = Some(tokio::spawn(run_video(
            display,
            outbound.clone(),
            keyframe_rx,
            stats_rx,
            video_frames.clone(),
            info.device_id.clone(),
            info.session_id.clone(),
            geometry.clone(),
        )));
    }

    async fn stop_video(&mut self, display: &mut Option<Arc<dyn IosDisplay>>) {
        if let Some(task) = self.video_task.take() {
            task.abort();
            let _ = task.await;
        }
        self.keyframe_tx = None;
        self.stats_tx = None;
        if let Some(stream) = display.take() {
            let _ = tokio::time::timeout(APP_COMMAND_TIMEOUT, stream.stop()).await;
        }
    }
}

impl Drop for SessionResources {
    fn drop(&mut self) {
        for task in [
            self.log_task.take(),
            self.telemetry_task.take(),
            self.video_task.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
    }
}

/// Lazily opened HID input channel for one session.
///
/// HID input needs the session's display media stream (the device drops
/// events without one), so the channel is opened through the shared
/// [`IosDisplay`]. After a failed input request, input is disabled
/// for the rest of the session instead of retrying (and warning) on every
/// frame.
#[derive(Default)]
struct SessionInput {
    hid: Option<IosInput>,
    opening: Option<TransportFuture<'static, Arc<dyn IosHidSession>>>,
    control_viewer: bool,
    disabled: bool,
}

impl SessionInput {
    fn prepare(&mut self, display: &Arc<dyn IosDisplay>) {
        if self.disabled || self.hid.is_some() || self.opening.is_some() {
            return;
        }
        let display = display.clone();
        self.opening = Some(Box::pin(async move { display.open_hid().await }));
    }

    // Poll the same future across select iterations and early clicks. No detached
    // task can keep the display lock alive after cancellation or a capture restart.
    async fn finish_preparing(&mut self, geometry: &ScreenGeometry) {
        let Some(opening) = self.opening.as_mut() else {
            return;
        };
        let result = opening.await;
        self.opening = None;
        match result {
            Ok(hid) => {
                self.hid = Some(IosInput::new(hid).with_geometry(geometry.clone()));
                tracing::info!("iOS control channel prepared");
            }
            // A speculative failure must not disable the normal on-demand path.
            Err(error) => tracing::warn!(%error, "could not prepare iOS control channel"),
        }
    }

    /// Opens the HID channel through the shared display if needed.
    ///
    /// Returns false (after warning once) when input is unavailable.
    async fn ensure(
        &mut self,
        display: Option<&Arc<dyn IosDisplay>>,
        outbound: &mpsc::Sender<Frame>,
        geometry: &ScreenGeometry,
    ) -> bool {
        if self.disabled {
            return false;
        }
        self.finish_preparing(geometry).await;
        if self.hid.is_some() {
            return true;
        }
        let Some(display) = display else {
            self.disabled = true;
            warn(
                outbound,
                "input is unavailable for this session: screen capture did not start".to_string(),
            );
            return false;
        };
        match display.open_hid().await {
            Ok(hid) => {
                self.hid = Some(IosInput::new(hid).with_geometry(geometry.clone()));
                true
            }
            Err(error) => {
                self.disabled = true;
                warn(
                    outbound,
                    format!("input is unavailable for this session: {error}"),
                );
                false
            }
        }
    }

    /// Closes the HID session if one was opened.
    async fn close(&mut self) {
        self.opening = None;
        if let Some(input) = self.hid.take() {
            input.close().await;
        }
    }
}

async fn run_session(
    transport: Arc<dyn IosTransport>,
    allow_ddi: bool,
    device_id: String,
    session_id: String,
    outbound: mpsc::Sender<Frame>,
    mut inbound: mpsc::Receiver<Frame>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let mut resources = SessionResources::default();
    let mut input = SessionInput::default();
    let idr_on_touch = std::env::var("LDF_IOS_IDR_ON_TOUCH").is_ok_and(|value| value.trim() == "1");
    // Counts video frames handed to the relay; the watchdog uses it to tell a
    // static screen from a dead capture after viewer input.
    let video_frames = Arc::new(AtomicU64::new(0));
    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut expected_change: Option<(Instant, u64, bool)> = None;
    let mut display: Option<Arc<dyn IosDisplay>> = None;

    {
        let size = tokio::select! {
            _ = &mut cancel_rx => return,
            result = tokio::time::timeout(APP_COMMAND_TIMEOUT, transport.screen_size()) => result,
        };
        let (screen_width, screen_height) = match size {
            Ok(Ok(size)) => size,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "failed to read the iOS screen size");
                (0, 0)
            }
            Err(_) => {
                tracing::warn!("timed out reading the iOS screen size");
                (0, 0)
            }
        };
        let stream_info = StreamInfo {
            device_id: device_id.clone(),
            session_id: session_id.clone(),
            screen_width,
            screen_height,
            codec: stream_codec(hevc_passthrough_enabled()),
        };
        // Shared with the video task (writes on rotation) and the input
        // worker (reads for coordinate mapping).
        let geometry = ScreenGeometry::new(screen_width, screen_height);
        if outbound
            .send(Frame::StreamInfo(stream_info.clone()))
            .await
            .is_err()
        {
            return;
        }

        let mut retry_at = tokio::time::Instant::now();
        let mut earliest_retry = retry_at;
        let mut prepared = false;
        let mut attempt = 0u32;
        let mut first_frame_deadline = None;

        let log_transport = transport.clone();
        let log_outbound = outbound.clone();
        resources.log_task = Some(tokio::spawn(async move {
            match log_transport.syslog().await {
                Ok(lines) => {
                    forward_logs(lines, log_outbound).await;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "iOS syslog is unavailable for this session");
                }
            }
        }));
        resources.telemetry_task = Some(tokio::spawn(poll_telemetry(
            transport.clone(),
            device_id.clone(),
            outbound.clone(),
        )));
        let install_lock = Arc::new(tokio::sync::Mutex::new(()));

        loop {
            enum Wake {
                Frame(Frame),
                OpenDisplay,
                Watchdog,
                EdgeHold,
            }
            let edge_hold_deadline = input.hid.as_ref().and_then(IosInput::edge_hold_deadline);
            let wake = if display.is_none() && tokio::time::Instant::now() >= retry_at {
                Wake::OpenDisplay
            } else {
                tokio::select! {
                    _ = input.finish_preparing(&geometry), if input.opening.is_some() => continue,
                    _ = tokio::time::sleep_until(retry_at), if display.is_none() => Wake::OpenDisplay,
                    _ = &mut cancel_rx => break,
                    _ = watchdog.tick() => Wake::Watchdog,
                    _ = async {
                        match edge_hold_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => Wake::EdgeHold,
                    frame = inbound.recv() => match frame {
                        Some(frame) => Wake::Frame(frame),
                        None => break,
                    },
                }
            };
            match wake {
                Wake::OpenDisplay => {
                    attempt = attempt.saturating_add(1);
                    let result = tokio::select! {
                        _ = &mut cancel_rx => break,
                        result = tokio::time::timeout(APP_COMMAND_TIMEOUT, transport.open_display()) => result,
                    };
                    let error = match result {
                        Ok(Ok(opened)) => {
                            display = Some(opened.clone());
                            prepared = false;
                            attempt = 0;
                            // A capture restart replaces the HID channel but
                            // retains the current LAN viewer's lease.
                            input.disabled = false;
                            if input.control_viewer {
                                input.prepare(&opened);
                            }
                            let (w, h) = geometry.get();
                            if (w == 0 || h == 0)
                                && let Ok(Ok((width, height))) = tokio::time::timeout(
                                    APP_COMMAND_TIMEOUT,
                                    transport.screen_size(),
                                )
                                .await
                                && width > 0
                                && height > 0
                            {
                                geometry.set(width, height);
                                let corrected = StreamInfo {
                                    screen_width: width,
                                    screen_height: height,
                                    ..stream_info.clone()
                                };
                                if outbound.send(Frame::StreamInfo(corrected)).await.is_err() {
                                    break;
                                }
                            }
                            resources.start_video(
                                opened,
                                &outbound,
                                &video_frames,
                                &stream_info,
                                &geometry,
                            );
                            // A delayed first tick must not tear down a new display
                            // before the viewer has received its queued frames.
                            watchdog.reset();
                            first_frame_deadline = Some(Instant::now() + VIDEO_STALL_TIMEOUT);
                            continue;
                        }
                        Ok(Err(error)) => error,
                        Err(_) => AgentError::Internal("Opening the display timed out.".into()),
                    };
                    // A working display (including an iOS call restriction) never
                    // enters setup. Do not re-install while services are starting.
                    let error = if allow_ddi
                        && !prepared
                        && matches!(
                            error,
                            AgentError::IosDisplayUnavailable(
                                DdiStatus::NotListed | DdiStatus::Listed { .. }
                            )
                        )
                        && let Some(setup) = transport.prepare_display()
                    {
                        if outbound
                            .send(Frame::control(ControlMsg::PreparingDisplay))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        match tokio::select! {
                            _ = &mut cancel_rx => break,
                            result = setup => result,
                        } {
                            Ok(()) => {
                                prepared = true;
                                attempt = 0;
                                retry_at = tokio::time::Instant::now() + Duration::from_secs(1);
                                continue;
                            }
                            Err(error) => error,
                        }
                    } else {
                        error
                    };
                    let (message, delay) = capture_failure(&error, attempt);
                    tracing::warn!(%device_id, attempt, %error, ?delay, "iOS capture start failed");
                    let warning = format!("screen capture is unavailable: {message}");
                    if outbound
                        .send(Frame::control(ControlMsg::CaptureUnavailable { message }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    warn(&outbound, warning);
                    let now = tokio::time::Instant::now();
                    retry_at = now + delay;
                    earliest_retry = now + Duration::from_secs(2);
                }
                Wake::EdgeHold => {
                    if let Some(ios_input) = input.hid.as_mut() {
                        let warning = ios_input.poll_edge_hold().await;
                        let failed = ios_input.failed();
                        if let Some(warning) = warning {
                            warn(&outbound, warning);
                        }
                        if failed {
                            if let Some(ios_input) = input.hid.take() {
                                ios_input.close().await;
                            }
                            input.disabled = true;
                            warn(
                                &outbound,
                                "input disabled for this session after a HID failure".to_string(),
                            );
                        } else {
                            expected_change =
                                Some((Instant::now(), video_frames.load(Ordering::Relaxed), false));
                        }
                    }
                }
                Wake::Watchdog => {
                    if video_frames.load(Ordering::Relaxed) > 0 {
                        first_frame_deadline = None;
                    }
                    if resources
                        .video_task
                        .as_ref()
                        .is_some_and(JoinHandle::is_finished)
                        || first_frame_deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        input.close().await;
                        resources.stop_video(&mut display).await;
                        video_frames.store(0, Ordering::Relaxed);
                        first_frame_deadline = None;
                        expected_change = None;
                        let message = "The iOS display stopped sending video. Unlock the device and check USB.".to_owned();
                        tracing::warn!(%device_id, %message);
                        if outbound
                            .send(Frame::control(ControlMsg::CaptureUnavailable { message }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        earliest_retry = tokio::time::Instant::now();
                        retry_at = earliest_retry + Duration::from_secs(5);
                    }
                    if let Some((at, seen, asked)) = expected_change {
                        if video_frames.load(Ordering::Relaxed) > seen {
                            // The screen changed: the capture is alive again.
                            expected_change = None;
                        } else if at.elapsed() >= VIDEO_STALL_TIMEOUT {
                            tracing::warn!(
                                device_id = %device_id,
                                "no video after viewer input; ending the session"
                            );
                            break;
                        } else if !asked && at.elapsed() >= VIDEO_STALL_KEYFRAME_AFTER {
                            if let Some(tx) = resources.keyframe_tx.as_ref() {
                                let _ = tx.try_send(());
                            }
                            expected_change = Some((at, seen, true));
                        }
                    }
                }
                Wake::Frame(frame) => {
                    // A viewer can ask for a fresh picture before a display exists.
                    // Coalesce requests from multiple viewers and the stall watchdog.
                    if display.is_none() && matches!(frame, Frame::KeyframeReq) {
                        retry_at = retry_at.min(earliest_retry.max(tokio::time::Instant::now()));
                        continue;
                    }
                    let is_input = matches!(
                        &frame,
                        Frame::InputEvent(_) | Frame::KeyEvent(_) | Frame::TextInput(_)
                    );
                    handle_inbound(
                        &transport,
                        &mut input,
                        display.as_ref(),
                        resources.keyframe_tx.as_ref(),
                        resources.stats_tx.as_ref(),
                        idr_on_touch,
                        &geometry,
                        frame,
                        &outbound,
                        &install_lock,
                    )
                    .await;
                    if is_input && display.is_some() {
                        expected_change =
                            Some((Instant::now(), video_frames.load(Ordering::Relaxed), false));
                    }
                }
            }
        }
    }

    input.close().await;
    resources.stop_video(&mut display).await;
    if let Some(task) = resources.log_task.take() {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = resources.telemetry_task.take() {
        task.abort();
        let _ = task.await;
    }
}

/// Streams syslog lines as bounded, rate-limited `DeviceLog` frames.
pub(crate) async fn forward_logs(mut lines: mpsc::Receiver<String>, outbound: mpsc::Sender<Frame>) {
    let mut limiter = LogRateLimiter::new(LOG_LINES_PER_SECOND);
    while let Some(raw) = lines.recv().await {
        let Some(line) = sanitize_log_line(&raw) else {
            continue;
        };
        if !limiter.allow() {
            continue;
        }
        match outbound.try_send(Frame::DeviceLog(line)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

pub(crate) async fn poll_telemetry(
    transport: Arc<dyn IosTransport>,
    device_id: String,
    outbound: mpsc::Sender<Frame>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(TELEMETRY_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let battery: IosBattery =
            match tokio::time::timeout(APP_COMMAND_TIMEOUT, transport.battery()).await {
                Ok(Ok(battery)) => battery,
                Ok(Err(error)) => {
                    tracing::debug!(error = %error, "iOS battery poll failed");
                    continue;
                }
                Err(_) => {
                    tracing::debug!("iOS battery poll timed out");
                    continue;
                }
            };
        let frame = Frame::telemetry(
            device_id.clone(),
            battery.level,
            battery.temperature_celsius,
            None,
        );
        if outbound.send(frame).await.is_err() {
            break;
        }
    }
}

/// Streams the display's HEVC access units through the normalization
/// pipeline into the outbound channel.
///
/// The encoded-NAL queue is bounded and drops deltas after congestion until
/// the next keyframe; a dropped run asks the encoder for an IDR so the viewer
/// recovers at the next frame instead of waiting for the natural GOP.
#[allow(clippy::too_many_arguments)]
async fn run_video(
    display: Arc<dyn IosDisplay>,
    outbound: mpsc::Sender<Frame>,
    keyframe_rx: mpsc::Receiver<()>,
    stats_rx: mpsc::Receiver<ViewerStats>,
    video_frames: Arc<AtomicU64>,
    device_id: String,
    session_id: String,
    geometry: ScreenGeometry,
) {
    run_video_with(
        display,
        outbound,
        keyframe_rx,
        stats_rx,
        video_frames,
        device_id,
        session_id,
        geometry,
        VideoPipeline::new(DEFAULT_BITRATE_BPS),
    )
    .await
}

/// Runs the video loop with an already-constructed pipeline result.
///
/// A pipeline that failed to initialize is reported to the viewer (not just
/// the host log) so a black canvas always comes with an explanation.
#[allow(clippy::too_many_arguments)]
async fn run_video_with(
    display: Arc<dyn IosDisplay>,
    outbound: mpsc::Sender<Frame>,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stats_rx: mpsc::Receiver<ViewerStats>,
    video_frames: Arc<AtomicU64>,
    device_id: String,
    session_id: String,
    geometry: ScreenGeometry,
    pipeline: Result<VideoPipeline, String>,
) {
    let mut pipeline = match pipeline {
        Ok(pipeline) => pipeline,
        Err(error) => {
            warn(&outbound, format!("screen capture is unavailable: {error}"));
            return;
        }
    };
    let (width, height) = geometry.get();
    pipeline.set_advertised_geometry(width, height);
    let mut queue = VideoQueue::new(VIDEO_QUEUE_CAPACITY);
    let mut keyframe_open = true;
    let mut stats_open = true;
    let mut abr = AbrController::new(DEFAULT_BITRATE_BPS, TARGET_FPS as u16);
    let abr_enabled = abr_enabled(std::env::var(ABR_ENV).ok().as_deref());
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        // Flush whatever fits into the outbound channel.
        let mut outbound_closed = false;
        while outbound.capacity() > 0 {
            let Some(nal) = queue.pop() else { break };
            match outbound.try_send(Frame::video(nal.data, nal.pts_us, nal.is_keyframe)) {
                Ok(()) => {
                    video_frames.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Another producer took the slot: treat it as congestion
                    // and resume at the next keyframe.
                    queue.congest();
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    outbound_closed = true;
                    break;
                }
            }
        }
        if outbound_closed {
            tracing::debug!("iOS video outbound channel closed");
            break;
        }
        if queue.needs_keyframe() {
            pipeline.request_keyframe();
            // Passthrough cannot re-encode: only a fresh IRAP from the device
            // reopens the queue.
            if pipeline.is_passthrough() {
                let _ = display.request_keyframe().await;
            }
        }
        tokio::select! {
            _ = tick.tick() => {
                let stats = pipeline.stats();
                tracing::debug!(
                    decoded = stats.decoded,
                    encoded = stats.encoded,
                    skipped = stats.skipped,
                    decode_errors = stats.decode_errors,
                    encode_errors = stats.encode_errors,
                    encode_dropped = stats.encode_dropped,
                    geometry_changes = stats.geometry_changes,
                    queued = queue.len(),
                    dropped = queue.dropped(),
                    awaiting_keyframe = queue.needs_keyframe(),
                    outbound_capacity = outbound.capacity(),
                    "iOS video pipeline stats"
                );
            }
            request = keyframe_rx.recv(), if keyframe_open => {
                if request.is_none() {
                    keyframe_open = false;
                }
                pipeline.request_keyframe();
                let _ = display.request_keyframe().await;
            }
            sample = stats_rx.recv(), if stats_open => {
                if sample.is_none() {
                    stats_open = false;
                }
                if let Some(sample) = sample {
                    if !abr_enabled {
                        tracing::debug!(
                            viewer_decode_queue = sample.decode_queue,
                            viewer_delay_ms = sample.queue_delay_ms,
                            viewer_dropped = sample.dropped_frames,
                            "viewer stats; ABR disabled (LDF_ABR)"
                        );
                    } else if let Some(decision) = abr.observe(&sample, Instant::now()) {
                        let fps_applied = !pipeline.is_passthrough();
                        if fps_applied {
                            pipeline.set_target_fps(decision.max_fps);
                        }
                        let bitrate_applied = pipeline.set_bitrate(decision.target_bitrate_bps);
                        if decision.force_idr {
                            pipeline.request_keyframe();
                            if pipeline.is_passthrough() {
                                let _ = display.request_keyframe().await;
                            }
                        }
                        let hint = decision.hint(fps_applied, bitrate_applied);
                        // Best effort: an ABR hint must never block the video loop.
                        let _ = outbound.try_send(Frame::control(ControlMsg::EncoderHint(hint)));
                        tracing::debug!(
                            target_bitrate_bps = decision.target_bitrate_bps,
                            max_fps = decision.max_fps,
                            force_idr = decision.force_idr,
                            fps_applied,
                            bitrate_applied,
                            reason = ?decision.reason,
                            viewer_decode_queue = sample.decode_queue,
                            viewer_delay_ms = sample.queue_delay_ms,
                            viewer_dropped = sample.dropped_frames,
                            viewer_fps_x100 = sample.rendered_fps_x100,
                            "iOS ABR update"
                        );
                    }
                }
            }
            unit = display.next_hevc() => match unit {
                Ok(Some(unit)) => {
                    let nals = pipeline.push_hevc(&unit, Instant::now());
                    if !re_advertise_geometry(
                        &mut pipeline,
                        &mut queue,
                        &geometry,
                        &outbound,
                        &device_id,
                        &session_id,
                    )
                    .await
                    {
                        break;
                    }
                    for nal in nals {
                        if !queue.push(nal) && queue.needs_keyframe() {
                            pipeline.request_keyframe();
                            if pipeline.is_passthrough() {
                                let _ = display.request_keyframe().await;
                            }
                        }
                    }
                }
                Ok(None) => {
                    tracing::debug!("iOS display stream ended");
                    // Drain the decoder so the last picture is not lost, then
                    // push what is ready before ending the session.
                    let nals = pipeline.flush(Instant::now());
                    if !re_advertise_geometry(
                        &mut pipeline,
                        &mut queue,
                        &geometry,
                        &outbound,
                        &device_id,
                        &session_id,
                    )
                    .await
                    {
                        break;
                    }
                    for nal in nals {
                        queue.push(nal);
                    }
                    while outbound.capacity() > 0 {
                        let Some(nal) = queue.pop() else { break };
                        if outbound
                            .try_send(Frame::video(nal.data, nal.pts_us, nal.is_keyframe))
                            .is_err()
                        {
                            break;
                        }
                    }
                    break;
                }
                Err(error) => {
                    tracing::warn!(%error, "iOS display stream failed");
                    break;
                }
            },
        }
    }
    let stats = pipeline.stats();
    tracing::debug!(
        decoded = stats.decoded,
        encoded = stats.encoded,
        skipped = stats.skipped,
        decode_errors = stats.decode_errors,
        encode_errors = stats.encode_errors,
        encode_dropped = stats.encode_dropped,
        geometry_changes = stats.geometry_changes,
        dropped = queue.dropped(),
        "iOS video pipeline stopped"
    );
}

/// Re-advertises a geometry change detected by the pipeline.
///
/// Queued units for the old size are undecodable after the viewer resets;
/// the new parameter sets and IDR must be the first frames it sees.
/// Returns false when the outbound channel closed.
async fn re_advertise_geometry(
    pipeline: &mut VideoPipeline,
    queue: &mut VideoQueue,
    geometry: &ScreenGeometry,
    outbound: &mpsc::Sender<Frame>,
    device_id: &str,
    session_id: &str,
) -> bool {
    let Some((width, height)) = pipeline.take_geometry_change() else {
        return true;
    };
    geometry.set(width, height);
    queue.clear();
    tracing::debug!(width, height, "iOS screen geometry changed; re-advertising");
    let info = StreamInfo {
        device_id: device_id.to_string(),
        session_id: session_id.to_string(),
        screen_width: width,
        screen_height: height,
        codec: pipeline.codec(),
    };
    outbound.send(Frame::StreamInfo(info)).await.is_ok()
}

#[allow(clippy::too_many_arguments)]
async fn handle_inbound(
    transport: &Arc<dyn IosTransport>,
    input: &mut SessionInput,
    display: Option<&Arc<dyn IosDisplay>>,
    keyframe_tx: Option<&mpsc::Sender<()>>,
    stats_tx: Option<&mpsc::Sender<ViewerStats>>,
    idr_on_touch: bool,
    geometry: &ScreenGeometry,
    frame: Frame,
    outbound: &mpsc::Sender<Frame>,
    install_lock: &Arc<tokio::sync::Mutex<()>>,
) {
    match frame {
        Frame::AppCommand { action, bundle_id } => {
            if !is_valid_bundle_id(&bundle_id) {
                warn(
                    outbound,
                    format!("app command ignored: invalid bundle id {bundle_id:?}"),
                );
                return;
            }
            let command = async {
                match action {
                    AppAction::Launch => transport
                        .launch_app(&bundle_id, true)
                        .await
                        .map(|pid| format!("app launched {bundle_id} (pid {pid})")),
                    AppAction::Terminate => transport
                        .terminate_app(&bundle_id)
                        .await
                        .map(|()| format!("app terminated {bundle_id}")),
                }
            };
            let line = match tokio::time::timeout(APP_COMMAND_TIMEOUT, command).await {
                Ok(Ok(line)) => line,
                Ok(Err(error)) => format!("warning: app command failed: {error}"),
                Err(_) => "warning: app command timed out".to_string(),
            };
            send_log(outbound, line).await;
        }
        Frame::KeyframeReq => {
            // The video task forces an IDR on the encoder and asks the device
            // for a fresh IRAP; both are best effort.
            if let Some(tx) = keyframe_tx {
                let _ = tx.try_send(());
            }
        }
        control @ Frame::ControlFrame(_) => match control.decode_control() {
            Some(ControlMsg::Acquire { .. }) => {
                input.control_viewer = true;
                if let Some(display) = display {
                    input.prepare(display);
                }
            }
            Some(ControlMsg::Release { .. }) => {
                input.control_viewer = false;
                input.opening = None;
            }
            Some(ControlMsg::ViewerStats(stats)) => {
                if let Some(tx) = stats_tx {
                    // Capacity one: the newest sample wins and a stale one is
                    // dropped rather than queued.
                    let _ = tx.try_send(stats);
                }
            }
            Some(ControlMsg::DevSettingRequest { request_id, .. }) => {
                let result = Frame::control(ControlMsg::DevSettingResult {
                    request_id,
                    ok: true,
                    message: "No editable system developer settings for iOS".into(),
                    values: Vec::new(),
                });
                let _ = outbound.try_send(result);
            }
            Some(ControlMsg::InstallAppRequest {
                request_id,
                path,
                filename,
            }) => {
                let transport = Arc::clone(transport);
                let out = outbound.clone();
                let lock = Arc::clone(install_lock);
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let (ok, message) = match transport
                        .install_app(std::path::Path::new(&path), &filename)
                        .await
                    {
                        Ok(msg) => (true, msg),
                        Err(err) => (false, format!("iOS install failed: {err}")),
                    };
                    let _ = out
                        .send(Frame::control(ControlMsg::InstallAppResult {
                            request_id,
                            ok,
                            message,
                        }))
                        .await;
                });
            }
            _ => {}
        },
        Frame::InputEvent(_) | Frame::KeyEvent(_) | Frame::TextInput(_) => {
            if idr_on_touch
                && matches!(
                    &frame,
                    Frame::InputEvent(event)
                        if matches!(event.kind, InputKind::Down | InputKind::Tap)
                )
                && let Some(tx) = keyframe_tx
            {
                // Experiment: a fresh IDR right at touch time may flush the
                // device's capture/encode pipeline sooner than the natural GOP.
                let _ = tx.try_send(());
            }
            if !input.ensure(display, outbound, geometry).await {
                return;
            }
            let ios_input = input
                .hid
                .as_mut()
                .expect("the HID session was opened above");
            let warning = ios_input.handle(&frame).await;
            let failed = ios_input.failed();
            if let Some(warning) = warning {
                warn(outbound, warning);
            }
            if failed {
                // A failed or timed-out HID request means the channel (or the
                // device behind it) is wedged: close it so the virtual
                // keyboard is released, and stop forwarding.
                if let Some(ios_input) = input.hid.take() {
                    ios_input.close().await;
                }
                input.disabled = true;
                warn(
                    outbound,
                    "input disabled for this session after a HID failure".to_string(),
                );
            }
        }
        Frame::VideoNal(_)
        | Frame::TelemetryFrame(_)
        | Frame::StreamInfo(_)
        | Frame::DeviceLog(_) => {}
    }
}

pub(crate) async fn send_log(outbound: &mpsc::Sender<Frame>, line: String) {
    if let Some(line) = sanitize_log_line(&line) {
        let _ = outbound.send(Frame::DeviceLog(line)).await;
    }
}

pub(crate) fn warn(outbound: &mpsc::Sender<Frame>, message: String) {
    if let Some(line) = sanitize_log_line(&format!("warning: {message}")) {
        let _ = outbound.try_send(Frame::DeviceLog(line));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ios::{transport::MockTransport, video::HevcPassthrough};

    /// One-frame HEVC access unit (x265 keyframe with parameter sets).
    const PASSTHROUGH_HEVC: &[u8] = include_bytes!("../../tests/fixtures/rotation-portrait.hevc");

    #[tokio::test]
    async fn descriptor_uses_udid_as_stable_key_and_all_capabilities() {
        let transport = MockTransport::new().with_device_info(IosDeviceInfo {
            udid: "00008101-0000000000000001".to_string(),
            name: "Test iPhone".to_string(),
            model: Some("iPhone13,2".to_string()),
            os_version: Some("27.2.1".to_string()),
        });
        let backend = IosBackend::new(Arc::new(transport)).await.unwrap();
        let descriptor = backend.descriptor();
        assert_eq!(descriptor.stable_key, "00008101-0000000000000001");
        assert_eq!(descriptor.name, "Test iPhone");
        assert_eq!(descriptor.platform, Platform::Ios);
        assert_eq!(descriptor.capabilities.len(), IOS_CAPABILITIES.len());
    }

    #[tokio::test]
    async fn failed_encoder_init_is_reported_to_the_viewer() {
        let mock = MockTransport::new();
        let display = mock.open_display().await.expect("mock display");
        let (outbound, mut outbound_rx) = mpsc::channel(8);
        let (_keyframe_tx, keyframe_rx) = mpsc::channel(1);
        let (_stats_tx, stats_rx) = mpsc::channel(1);
        run_video_with(
            display,
            outbound,
            keyframe_rx,
            stats_rx,
            Arc::new(AtomicU64::new(0)),
            "dev".to_string(),
            "sess".to_string(),
            ScreenGeometry::new(390, 844),
            Err("failed to initialize the H.264 encoder: boom".to_string()),
        )
        .await;
        match outbound_rx.try_recv() {
            Ok(Frame::DeviceLog(line)) => {
                assert!(line.contains("screen capture is unavailable"), "{line}");
                assert!(line.contains("boom"), "{line}");
            }
            other => panic!("expected a viewer warning, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn passthrough_forwards_display_units_without_transcoding() {
        let mock = MockTransport::new()
            .with_hevc_units(vec![PASSTHROUGH_HEVC.to_vec()])
            .with_hevc_stream_end();
        let display = mock.open_display().await.expect("mock display");
        let (outbound, mut outbound_rx) = mpsc::channel(8);
        let (_keyframe_tx, keyframe_rx) = mpsc::channel(1);
        let (_stats_tx, stats_rx) = mpsc::channel(1);
        run_video_with(
            display,
            outbound,
            keyframe_rx,
            stats_rx,
            Arc::new(AtomicU64::new(0)),
            "dev".to_string(),
            "sess".to_string(),
            ScreenGeometry::new(48, 64),
            Ok(VideoPipeline::Passthrough(HevcPassthrough::new(
                Instant::now(),
            ))),
        )
        .await;

        let mut nals = Vec::new();
        while let Ok(frame) = outbound_rx.try_recv() {
            if let Frame::VideoNal(nal) = frame {
                nals.push(nal);
            }
        }
        assert_eq!(nals.len(), 1, "one unit in, one unit out");
        assert_eq!(nals[0].data, PASSTHROUGH_HEVC, "forwarded unchanged");
        assert!(nals[0].is_keyframe);
    }
}
