//! iOS transport abstraction over usbmuxd, lockdown, and CoreDevice services.
//!
//! The transport is the boundary between [`crate::ios::IosBackend`] and the
//! `idevice` crate.
//! Everything the backend needs is expressed as typed, boxed-future methods so
//! the trait stays dyn-compatible and can be replaced by [`MockTransport`] in
//! tests.
//!
//! # Host prerequisites
//!
//! The transport talks to Apple's usbmuxd daemon, which is the only external
//! component of the iOS path:
//!
//! - **macOS:** built in (`/var/run/usbmuxd`), nothing to install.
//! - **Windows:** install Apple Devices or iTunes so Apple Mobile Device
//!   Support provides usbmuxd on `127.0.0.1:27015`.
//! - **Linux:** install `usbmuxd` and the udev rules shipped by
//!   `libimobiledevice` (or your distro's `usbmuxd` package).
//!
//! The iPhone must be connected over USB, unlocked, trusted by this host, and
//! have Developer Mode enabled. Wi-Fi devices cannot use the CoreDevice tunnel
//! path and are skipped during discovery.
//!
//! Set `USBMUXD_SOCKET_ADDRESS` (or the agent's `--ios-usbmuxd` /
//! `LDF_USBMUXD_ADDR`) to point at a non-default usbmuxd socket.

use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use device_log_util::{LOG_CHANNEL_CAPACITY, LOG_SOURCE_MAX_LINE_BYTES};
use idevice::{
    IdeviceError, IdeviceService, ReadWrite, RsdService,
    core_device::{
        AppServiceClient, ButtonState, CallInfoBlob, CoreDeviceServiceClient, DisplayServiceClient,
        HevcDepacketizer, IndigoHidClient, KeyboardUsage, MainKeyboardService, ProcessToken,
        RtpPacket, UniversalHidServiceClient, build_keyframe_request, build_screen_video_offer,
        build_start_video_parameters, is_rtcp,
    },
    core_device_proxy::CoreDeviceProxy,
    provider::{IdeviceProvider, RsdProvider},
    rsd::RsdHandshake,
    services::{
        afc::{AfcClient, opcode::AfcFopenMode},
        cryptexd::CryptexdClient,
        installation_proxy::InstallationProxyClient,
        lockdown::LockdownClient,
    },
    syslog_relay::SyslogRelayClient,
    tcp::handle::AdapterHandle,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdDevice},
};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc},
    task::JoinHandle,
};

use crate::AgentError;

mod ddi;

/// Upper bound for one service round trip (lockdown, tunnel, RSD, XPC).
pub const IOS_OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
/// Signal sent to terminate an app process (SIGKILL).
const TERMINATE_SIGNAL: u32 = 9;
/// Lockdown domain that exposes battery state.
const BATTERY_DOMAIN: &str = "com.apple.mobile.battery";
/// CoreDevice service that manages app processes.
const APP_SERVICE: &str = "com.apple.coredevice.appservice";
/// CoreDevice service that reports display geometry.
const DEVICE_INFO_SERVICE: &str = "com.apple.coredevice.deviceinfo";
/// CoreDevice feature that reports display geometry.
const DISPLAY_INFO_FEATURE: &str = "com.apple.coredevice.feature.getdisplayinfo";
/// CoreDevice service that streams the display.
///
/// The device drops synthetic HID events unless a display media stream is
/// active, so the HID session keeps one running (and discards its video).
const DISPLAY_SERVICE: &str = "com.apple.coredevice.displayservice";
/// CoreDevice service exposing the device's registered HID surfaces.
const UNIVERSAL_HID_SERVICE: &str = "com.apple.coredevice.hid.universalhidservice";
/// CoreDevice service for hardware buttons and generic HID events.
const INDIGO_HID_SERVICE: &str = "com.apple.coredevice.hid.indigo";
/// Host feature mask for a media stream (captured from devicectl).
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
/// How long the HID surfaces need to re-authenticate after a stream starts.
const HID_AUTH_SETTLE: Duration = Duration::from_millis(500);
/// Only check the service between gestures, never on the move/release path.
const TOUCH_IDLE: Duration = Duration::from_secs(5);
const TOUCH_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
/// Touch report hold for a tap and for one hardware button press.
pub(super) const TAP_HOLD: Duration = Duration::from_millis(50);
/// Fixed press duration of a replayed long press.
const LONG_PRESS_HOLD: Duration = Duration::from_millis(500);
/// Spacing of the contact samples sent while a long press is held.
const LONG_PRESS_SAMPLE: Duration = Duration::from_millis(100);
/// Spacing of the interpolated contact samples of a drag.
const DRAG_STEP: Duration = Duration::from_millis(16);
/// How long the device needs to attach a newly created virtual keyboard.
const KEYBOARD_ATTACH_SETTLE: Duration = Duration::from_millis(300);
/// How long to give dtuhidd to dispatch queued events before closing.
const HID_CLOSE_GRACE: Duration = Duration::from_millis(100);

/// Boxed future returned by [`IosTransport`] methods.
///
/// The trait uses boxed futures instead of `async fn` so it stays
/// dyn-compatible: a backend holds a single `Arc<dyn IosTransport>`.
pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, AgentError>> + Send + 'a>>;

/// One HID-level operation produced by the input translator.
///
/// Touch coordinates are in the touchscreen's normalized 16-bit space
/// (0..=65535), which is exactly the space [`crate::ios::IosInput`] maps the
/// protocol's 0..1 coordinates into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HidRequest {
    /// A complete tap: contact, a short hold, release.
    Tap { x: u16, y: u16 },
    /// Touch contact at a point: the start of a press, or a move while held.
    Contact { x: u16, y: u16 },
    /// Releases an active contact at a point.
    Release { x: u16, y: u16 },
    /// A swipe/drag replayed as interpolated contact samples over
    /// `duration_ms`, ending in a release.
    Drag {
        from: (u16, u16),
        to: (u16, u16),
        duration_ms: u32,
    },
    /// A press held at one point (enough to trip iOS's long-press
    /// recognizer) and released.
    LongPress { x: u16, y: u16 },
    /// One keyboard usage (HID Keyboard/Keypad page `0x07`) down or up.
    Key { usage: u8, down: bool },
    /// A hardware button press.
    Button { button: IosButton },
}

/// iOS hardware buttons reachable over HID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IosButton {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
}

impl IosButton {
    /// HID `(usage_page, usage_code)` on the Consumer page (`0x0C`).
    pub fn usage(self) -> (u64, u64) {
        match self {
            Self::Home => (0x0C, 0x40),       // Menu
            Self::Lock => (0x0C, 0x30),       // Power
            Self::VolumeUp => (0x0C, 0xE9),   // Volume Increment
            Self::VolumeDown => (0x0C, 0xEA), // Volume Decrement
        }
    }
}

/// A live HID channel to one device: touchscreen, keyboard, and buttons.
///
/// HID input is authenticated by the session's display media stream (see
/// [`IosDisplay`]); closing the HID session removes the virtual keyboard but
/// leaves the shared display running for video.
pub trait IosHidSession: Send + Sync {
    /// Sends one HID operation. Requests are serialized per session.
    fn send(&self, request: HidRequest) -> TransportFuture<'_, ()>;
    /// Releases every HID resource. Idempotent.
    fn close(&self) -> TransportFuture<'_, ()>;
}

/// A live CoreDevice display media stream.
///
/// One stream per session serves both the video pipeline and HID input: the
/// device drops synthetic HID events unless a media stream is active
/// (spike §5), so input borrows the session's display instead of starting a
/// second one.
pub trait IosDisplay: Send + Sync {
    /// Next Annex-B HEVC access unit, or None when the stream ended.
    fn next_hevc(&self) -> TransportFuture<'_, Option<Vec<u8>>>;
    /// Opens HID input authenticated by this display stream.
    fn open_hid(&self) -> TransportFuture<'_, Arc<dyn IosHidSession>>;
    /// Asks the device for a fresh keyframe (RTCP PLI). Best effort.
    fn request_keyframe(&self) -> TransportFuture<'_, ()>;
    /// Stops the media stream and releases every resource. Idempotent.
    fn stop(&self) -> TransportFuture<'_, ()>;
}

/// Metadata read from lockdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosDeviceInfo {
    /// Device UDID (usbmuxd serial), also the backend's stable key.
    pub udid: String,
    /// User-visible device name (`DeviceName`).
    pub name: String,
    /// Hardware product type (`ProductType`, e.g. `iPhone13,2`).
    pub model: Option<String>,
    /// OS version (`ProductVersion`, e.g. `27.2.1`).
    pub os_version: Option<String>,
}

/// Battery telemetry read through lockdown.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IosBattery {
    /// Charge level normalized to 0.0..=1.0.
    pub level: Option<f32>,
    /// Battery temperature in Celsius when the device reports it.
    pub temperature_celsius: Option<f32>,
    /// Whether the device reports external power.
    pub charging: Option<bool>,
}

/// One installed application reported by the app service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosApp {
    pub bundle_id: String,
    pub name: String,
    pub version: Option<String>,
    /// On-device bundle path, used to map a bundle id to running processes.
    pub path: Option<String>,
}

/// One USB-connected iOS device together with its transport.
#[derive(Clone)]
pub struct IosDeviceEntry {
    pub udid: String,
    pub transport: Arc<dyn IosTransport>,
}

/// Source of connected iOS devices: usbmuxd in production, a mock in tests.
pub trait IosDeviceSource: Send + Sync {
    /// Lists USB-connected devices and builds a transport for each one.
    fn devices(&self) -> TransportFuture<'_, Vec<IosDeviceEntry>>;
}

/// Per-device iOS services used by [`crate::ios::IosBackend`].
///
/// All methods are bounded by [`IOS_OPERATION_TIMEOUT`] in the real
/// implementation. Implementations must be safe to call concurrently; the
/// backend runs log, telemetry, and app-command work on separate tasks.
pub trait IosTransport: Send + Sync {
    /// Reads device name, product type, and OS version from lockdown.
    fn device_info(&self) -> TransportFuture<'_, IosDeviceInfo>;
    /// Reads battery level/charging state from lockdown.
    fn battery(&self) -> TransportFuture<'_, IosBattery>;
    /// Returns the primary display's native pixel size.
    fn screen_size(&self) -> TransportFuture<'_, (u32, u32)>;
    /// Lists installed applications.
    fn list_apps(&self) -> TransportFuture<'_, Vec<IosApp>>;
    /// Launches an app and returns its pid.
    fn launch_app<'a>(
        &'a self,
        bundle_id: &'a str,
        terminate_existing: bool,
    ) -> TransportFuture<'a, u32>;
    /// Terminates every running process that belongs to `bundle_id`.
    fn terminate_app<'a>(&'a self, bundle_id: &'a str) -> TransportFuture<'a, ()>;
    /// Subscribes to the device syslog. The receiver is bounded; lines may be
    /// dropped when the consumer falls behind.
    fn syslog(&self) -> TransportFuture<'_, mpsc::Receiver<String>>;
    /// Starts the display media stream shared by video capture and HID input.
    fn open_display(&self) -> TransportFuture<'_, Arc<dyn IosDisplay>>;
    /// Optional automatic preparation when RSD lacks the iOS display service.
    fn prepare_display(&self) -> Option<TransportFuture<'_, ()>> {
        None
    }
    /// Installs an `.ipa` package from `path` onto the connected iOS device.
    fn install_app<'a>(
        &'a self,
        path: &'a std::path::Path,
        filename: &'a str,
    ) -> TransportFuture<'a, String> {
        let _ = path;
        let name = filename.to_string();
        Box::pin(async move { Ok(format!("Installed {name}")) })
    }
}

/// Real transport backed by usbmuxd for one USB-connected device.
///
/// A single CoreDevice tunnel + RSD handshake is established lazily on first
/// use and kept for the lifetime of the transport; app and device-info service
/// clients are opened on demand through the shared userspace TCP stack.
pub struct UsbmuxdTransport {
    core: Arc<CoreDevice>,
    udid: String,
}

impl std::fmt::Debug for UsbmuxdTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbmuxdTransport")
            .field("udid", &self.udid)
            .finish_non_exhaustive()
    }
}

/// Shared CoreDevice state for one device: the usbmuxd provider and the
/// lazily established tunnel/RSD stack.
///
/// The transport and every display session of the device share one
/// [`CoreDevice`], so there is exactly one tunnel per device.
struct CoreDevice {
    provider: idevice::provider::UsbmuxdProvider,
    rsd: AsyncMutex<Option<RsdStack>>,
}

/// App service client over the tunnel's userspace TCP stack.
type AppService = AppServiceClient<Box<dyn ReadWrite + 'static>>;
/// Universal HID client over the tunnel's userspace TCP stack.
type UniversalClient = UniversalHidServiceClient<Box<dyn ReadWrite + 'static>>;
/// Indigo HID client over the tunnel's userspace TCP stack.
type IndigoClient = IndigoHidClient<Box<dyn ReadWrite + 'static>>;
/// Display service client over the tunnel's userspace TCP stack.
type DisplayClient = DisplayServiceClient<Box<dyn ReadWrite + 'static>>;

/// One CoreDevice tunnel and its RSD handshake.
struct RsdStack {
    handshake: RsdHandshake,
    handle: AdapterHandle,
}

/// A listed developer image does not guarantee that it provides displayservice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdiStatus {
    Listed { version: String },
    NotListed,
    Unknown,
}

/// Only query the device after display discovery fails. Older devices may
/// lack cryptexd or deny the query, which tells us nothing about the DDI.
async fn display_service_port(
    handle: &mut impl RsdProvider,
    handshake: &RsdHandshake,
) -> Result<u16, AgentError> {
    if let Some(service) = handshake.services.get(DISPLAY_SERVICE) {
        return Ok(service.port);
    }
    // Open the stream explicitly because idevice 0.1.68's installed_ddi
    // helper cannot be used in a Send future.
    type Client = CryptexdClient<Box<dyn ReadWrite>>;
    let name = Client::rsd_service_name();
    let Some(service) = handshake.services.get(name.as_ref()) else {
        return Err(AgentError::IosDisplayUnavailable(DdiStatus::Unknown));
    };
    let query = async {
        let stream = handle.connect_to_service_port(service.port).await?;
        let installed = Client::new(stream).await?.copy_installed().await?;
        Ok::<_, IdeviceError>(
            installed
                .into_iter()
                .find(|image| image.identifier == ddi::IDENTIFIER),
        )
    };
    let status = match tokio::time::timeout(Duration::from_secs(2), query).await {
        Ok(Ok(Some(image))) => DdiStatus::Listed {
            version: image.version,
        },
        Ok(Ok(None)) => DdiStatus::NotListed,
        Ok(Err(error)) => {
            tracing::debug!(%error, "could not list iOS developer images");
            DdiStatus::Unknown
        }
        Err(_) => {
            tracing::debug!("iOS developer image query timed out");
            DdiStatus::Unknown
        }
    };
    Err(AgentError::IosDisplayUnavailable(status))
}

/// Runs `work` under [`IOS_OPERATION_TIMEOUT`] and maps `idevice` errors.
async fn bounded<T>(
    label: &str,
    work: impl Future<Output = Result<T, IdeviceError>>,
) -> Result<T, AgentError> {
    match tokio::time::timeout(IOS_OPERATION_TIMEOUT, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(AgentError::Internal(format!("{label} failed: {error}"))),
        Err(_) => Err(AgentError::Internal(format!(
            "{label} timed out after {IOS_OPERATION_TIMEOUT:?}"
        ))),
    }
}

impl UsbmuxdTransport {
    /// Builds a transport for one device listed by usbmuxd.
    pub fn new(device: &UsbmuxdDevice, addr: UsbmuxdAddr, label: impl Into<String>) -> Self {
        Self {
            core: Arc::new(CoreDevice {
                provider: device.to_provider(addr, label),
                rsd: AsyncMutex::new(None),
            }),
            udid: device.udid.clone(),
        }
    }

    /// UDID this transport talks to.
    pub fn udid(&self) -> &str {
        &self.udid
    }

    async fn lockdown_string(&self, lockdown: &mut LockdownClient, key: &str) -> Option<String> {
        bounded(key, lockdown.get_value(Some(key), None))
            .await
            .ok()
            .and_then(|value| value.as_string().map(str::to_string))
    }

    async fn app_client(&self) -> Result<AppService, AgentError> {
        let mut slot = self.core.rsd.lock().await;
        let result = self.core.connect_app(&mut slot).await;
        if result.is_err() {
            // A failed service connection usually means the tunnel went
            // stale: rebuild it on the next call instead of reusing it.
            *slot = None;
        }
        result
    }

    async fn primary_display_size(&self) -> Result<(u32, u32), AgentError> {
        let mut slot = self.core.rsd.lock().await;
        let result = self.core.connect_display_info(&mut slot).await;
        if result.is_err() {
            *slot = None;
        }
        result
    }

    /// Starts the display media stream shared by video and HID.
    async fn open_display_session(&self) -> Result<Arc<dyn IosDisplay>, AgentError> {
        let (mut display, udp, receiver_ip, sender_ip) = {
            let mut slot = self.core.rsd.lock().await;
            let result = self.core.connect_display(&mut slot).await;
            if result.is_err() {
                *slot = None;
            }
            result?
        };
        let receiver_port = udp.local_port();

        let call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let client_session_id = uuid::Uuid::new_v4();
        let our_ssrc = uuid::Uuid::new_v4().as_u128() as u32;
        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            // Host identity: model, AVConference version, and OS build. These
            // mirror what Xcode's Device Hub sends.
            device_type: "Mac15,9".to_string(),
            framework_version: "2205.3.1".to_string(),
            os_version: "25F80".to_string(),
            device_name: None,
            audio_device_uid: None,
        };
        let offer = build_screen_video_offer(&call_id, &call_info, our_ssrc).map_err(|error| {
            AgentError::Internal(format!("build the display offer failed: {error}"))
        })?;
        let params = build_start_video_parameters(
            &receiver_ip,
            receiver_port,
            &sender_ip,
            receiver_port,
            offer,
            CLIENT_SUPPORTED_FEATURES,
            1,
            client_session_id,
        );
        bounded(
            "start the display media stream",
            display.start_media_stream(params),
        )
        .await?;

        let udp = Arc::new(udp);
        let (units_tx, units_rx) = mpsc::channel(crate::ios::video::ACCESS_UNIT_QUEUE_CAPACITY);
        let sender_port = Arc::new(AtomicU16::new(0));
        let media_ssrc = Arc::new(AtomicU32::new(0));
        let fir_seq = Arc::new(AtomicU8::new(0));
        let receive = tokio::spawn(receive_display(
            udp.clone(),
            units_tx,
            sender_port.clone(),
            media_ssrc.clone(),
            our_ssrc,
            fir_seq.clone(),
        ));
        Ok(Arc::new(UsbmuxdDisplay {
            core: self.core.clone(),
            media_started: tokio::time::Instant::now(),
            udp,
            units: AsyncMutex::new(units_rx),
            sender_port,
            media_ssrc,
            our_ssrc,
            fir_seq,
            state: AsyncMutex::new(DisplayState {
                client: Some(display),
                hid: None,
                receive: Some(receive),
                stopped: false,
            }),
        }))
    }
}

impl CoreDevice {
    /// Establishes the shared tunnel/RSD stack if it does not exist yet.
    async fn ensure_rsd<'a>(
        &self,
        slot: &'a mut Option<RsdStack>,
    ) -> Result<&'a mut RsdStack, AgentError> {
        if slot.is_none() {
            let proxy = bounded(
                "connect to the CoreDevice proxy",
                CoreDeviceProxy::connect(&self.provider),
            )
            .await?;
            let rsd_port = proxy.tunnel_info().server_rsd_port;
            let adapter = proxy.create_software_tunnel().map_err(|error| {
                AgentError::Internal(format!("create the userspace tunnel failed: {error}"))
            })?;
            let mut handle = adapter.to_async_handle();
            let stream = bounded(
                "connect to the RSD port",
                handle.connect_to_service_port(rsd_port),
            )
            .await?;
            let handshake = bounded("perform the RSD handshake", RsdHandshake::new(stream)).await?;
            *slot = Some(RsdStack { handshake, handle });
        }
        slot.as_mut()
            .ok_or_else(|| AgentError::Internal("RSD stack disappeared".to_string()))
    }

    async fn connect_app(&self, slot: &mut Option<RsdStack>) -> Result<AppService, AgentError> {
        let stack = self.ensure_rsd(slot).await?;
        let port = stack
            .handshake
            .services
            .get(APP_SERVICE)
            .map(|service| service.port)
            .ok_or_else(|| {
                AgentError::Internal(format!(
                    "device did not advertise {APP_SERVICE}; update iOS or check Developer Mode"
                ))
            })?;
        let stream = bounded(
            "connect to the app service",
            stack.handle.connect_to_service_port(port),
        )
        .await?;
        bounded("open the app service", AppServiceClient::new(stream)).await
    }

    async fn connect_display_info(
        &self,
        slot: &mut Option<RsdStack>,
    ) -> Result<(u32, u32), AgentError> {
        let stack = self.ensure_rsd(slot).await?;
        let port = stack
            .handshake
            .services
            .get(DEVICE_INFO_SERVICE)
            .map(|service| service.port)
            .ok_or_else(|| {
                AgentError::Internal(format!(
                    "device did not advertise {DEVICE_INFO_SERVICE}. Waiting for video to determine screen size"
                ))
            })?;
        let stream = bounded(
            "connect to the device info service",
            stack.handle.connect_to_service_port(port),
        )
        .await?;
        let mut client = bounded(
            "open the device info service",
            CoreDeviceServiceClient::new(stream),
        )
        .await?;
        let mut request = plist::Dictionary::new();
        request.insert("displayID".to_string(), 1i64.into());
        let value = bounded(
            "query display info",
            client.invoke_with_plist(DISPLAY_INFO_FEATURE, request),
        )
        .await?;
        parse_primary_display_size(&value).ok_or_else(|| {
            AgentError::Internal(format!("unexpected display info response: {value:?}"))
        })
    }

    /// Connects the display service and binds the RTP receiver port.
    async fn connect_display(
        &self,
        slot: &mut Option<RsdStack>,
    ) -> Result<
        (
            DisplayClient,
            idevice::tcp::handle::UdpSocketHandle,
            String,
            String,
        ),
        AgentError,
    > {
        let stack = self.ensure_rsd(slot).await?;
        let display_port = display_service_port(&mut stack.handle, &stack.handshake).await?;
        let display_stream = bounded(
            "connect to the display service",
            stack.handle.connect_to_service_port(display_port),
        )
        .await?;
        let display = bounded(
            "open the display service",
            DisplayClient::from_stream(display_stream),
        )
        .await?;
        let udp = match tokio::time::timeout(IOS_OPERATION_TIMEOUT, stack.handle.bind_udp(0)).await
        {
            Ok(Ok(udp)) => udp,
            Ok(Err(error)) => {
                return Err(AgentError::Internal(format!(
                    "bind a UDP port on the tunnel failed: {error}"
                )));
            }
            Err(_) => {
                return Err(AgentError::Internal(format!(
                    "bind a UDP port on the tunnel timed out after {IOS_OPERATION_TIMEOUT:?}"
                )));
            }
        };
        Ok((
            display,
            udp,
            stack.handle.host_ip().to_string(),
            stack.handle.peer_ip().to_string(),
        ))
    }

    /// Connects the HID services over the shared tunnel.
    async fn connect_hid_services(
        &self,
        slot: &mut Option<RsdStack>,
    ) -> Result<(UniversalClient, IndigoClient), AgentError> {
        let stack = self.ensure_rsd(slot).await?;
        let universal_port = service_port(&stack.handshake, UNIVERSAL_HID_SERVICE)?;
        let universal_stream = bounded(
            "connect to the universal HID service",
            stack.handle.connect_to_service_port(universal_port),
        )
        .await?;
        let indigo_port = service_port(&stack.handshake, INDIGO_HID_SERVICE)?;
        let indigo_stream = bounded(
            "connect to the Indigo HID service",
            stack.handle.connect_to_service_port(indigo_port),
        )
        .await?;
        let universal = bounded(
            "open the universal HID service",
            UniversalClient::from_stream(universal_stream),
        )
        .await?;
        let indigo = bounded(
            "open the Indigo HID service",
            IndigoClient::from_stream(indigo_stream),
        )
        .await?;
        Ok((universal, indigo))
    }
}

/// Port of one CoreDevice service advertised in the RSD handshake.
fn service_port(handshake: &RsdHandshake, name: &str) -> Result<u16, AgentError> {
    handshake
        .services
        .get(name)
        .map(|service| service.port)
        .ok_or_else(|| {
            AgentError::Internal(format!("device did not advertise {name}. Check Developer Mode and the Developer Disk Image (DDI)"))
        })
}

/// A running CoreDevice display media stream shared by video and HID.
struct UsbmuxdDisplay {
    core: Arc<CoreDevice>,
    media_started: tokio::time::Instant,
    udp: Arc<idevice::tcp::handle::UdpSocketHandle>,
    /// HEVC access units depacketized from the RTP stream.
    units: AsyncMutex<mpsc::Receiver<Vec<u8>>>,
    /// Device RTP source port, captured from the first datagram (RTCP target).
    sender_port: Arc<AtomicU16>,
    /// Device media SSRC, captured from the first RTP packet.
    media_ssrc: Arc<AtomicU32>,
    /// Client SSRC announced in the media offer.
    our_ssrc: u32,
    /// Sequence number of the next Full Intra Request.
    fir_seq: Arc<AtomicU8>,
    state: AsyncMutex<DisplayState>,
}

struct DisplayState {
    client: Option<DisplayClient>,
    hid: Option<Arc<dyn IosHidSession>>,
    receive: Option<JoinHandle<()>>,
    stopped: bool,
}

impl Drop for DisplayState {
    fn drop(&mut self) {
        if let Some(task) = self.receive.take() {
            task.abort();
        }
    }
}

impl IosDisplay for UsbmuxdDisplay {
    fn next_hevc(&self) -> TransportFuture<'_, Option<Vec<u8>>> {
        Box::pin(async move {
            let mut units = self.units.lock().await;
            Ok(units.recv().await)
        })
    }

    fn open_hid(&self) -> TransportFuture<'_, Arc<dyn IosHidSession>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            if let Some(hid) = &state.hid {
                return Ok(hid.clone());
            }
            let (mut universal, indigo) = {
                let mut slot = self.core.rsd.lock().await;
                let result = self.core.connect_hid_services(&mut slot).await;
                if result.is_err() {
                    // A failed service connection usually means the tunnel
                    // went stale: rebuild it on the next call.
                    *slot = None;
                }
                result?
            };
            // Registration is observable, authentication is not. Keep the
            // grace period relative to media start, not the first mouse-down.
            tokio::time::sleep_until(self.media_started + HID_AUTH_SETTLE).await;
            check_touchscreen(&mut universal).await?;
            let hid: Arc<dyn IosHidSession> = Arc::new(UsbmuxdHidSession {
                state: AsyncMutex::new(HidState {
                    core: self.core.clone(),
                    universal,
                    indigo,
                    last_release: Some(tokio::time::Instant::now()),
                    keyboard: None,
                }),
            });
            state.hid = Some(hid.clone());
            Ok(hid)
        })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let mut last = None;
            request_irap(
                &self.udp,
                &self.sender_port,
                &self.media_ssrc,
                self.our_ssrc,
                &self.fir_seq,
                &mut last,
            )
            .await;
            Ok(())
        })
    }

    fn stop(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            if state.stopped {
                return Ok(());
            }
            state.stopped = true;
            let hid = state.hid.take();
            let receive = state.receive.take();
            let mut client = state.client.take();
            // HID first (its services need the tunnel), then the RTP
            // receiver, then the media stream itself.
            if let Some(hid) = hid {
                let _ = hid.close().await;
            }
            if let Some(task) = receive {
                task.abort();
                let _ = task.await;
            }
            if let Some(client) = client.as_mut() {
                match tokio::time::timeout(IOS_OPERATION_TIMEOUT, client.stop_media_stream()).await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "failed to stop the iOS display stream");
                    }
                    Err(_) => tracing::debug!("stopping the iOS display stream timed out"),
                }
            }
            Ok(())
        })
    }
}

/// Minimum spacing between device keyframe requests while recovering.
const IRAP_REQUEST_RETRY: Duration = Duration::from_millis(250);

/// Mirrors `HevcDepacketizer`'s sequence-order drain cursor so we know the
/// exact moment an RTP marker packet (end of access unit) has been drained
/// and can flush [`AccessUnitSplitter`] with zero wait for the next frame.
#[derive(Default)]
struct RtpMarkerTracker {
    buffered: std::collections::BTreeMap<u16, bool>,
    next_seq: Option<u16>,
}

impl RtpMarkerTracker {
    const MAX_REORDER: usize = 128;

    fn seq_less_than(a: u16, b: u16) -> bool {
        let diff = b.wrapping_sub(a);
        diff != 0 && diff < 0x8000
    }

    /// Records one RTP packet's `(seq, marker)` and returns `true` if draining
    /// contiguous packets ended on a packet with `marker == true`.
    fn push(&mut self, seq: u16, marker: bool) -> bool {
        if self.next_seq.is_none() {
            self.next_seq = Some(seq);
        }
        if let Some(next) = self.next_seq
            && Self::seq_less_than(seq, next)
        {
            return false;
        }
        self.buffered.insert(seq, marker);
        let mut last_marker = self.drain_in_order();
        if self.buffered.len() > Self::MAX_REORDER
            && let Some((&lowest, _)) = self.buffered.iter().next()
        {
            self.next_seq = Some(lowest);
            if let Some(drained) = self.drain_in_order() {
                last_marker = Some(drained);
            }
        }
        last_marker.unwrap_or(false)
    }

    fn drain_in_order(&mut self) -> Option<bool> {
        let mut last_marker = None;
        while let Some(next) = self.next_seq {
            let Some(marker) = self.buffered.remove(&next) else {
                break;
            };
            last_marker = Some(marker);
            self.next_seq = Some(next.wrapping_add(1));
        }
        last_marker
    }
}

/// Receives RTP datagrams, depacketizes HEVC, and forwards complete access
/// units to the decoder.
///
/// When the decoder falls behind, deltas are dropped until the next IRAP so
/// the stream always resumes at a decodable point instead of growing a
/// backlog. The device is asked for a fresh IRAP (RTCP PLI+FIR) while we
/// wait, because its natural keyframe interval can be many seconds.
async fn receive_display(
    udp: Arc<idevice::tcp::handle::UdpSocketHandle>,
    units: mpsc::Sender<Vec<u8>>,
    sender_port: Arc<AtomicU16>,
    media_ssrc: Arc<AtomicU32>,
    our_ssrc: u32,
    fir_seq: Arc<AtomicU8>,
) {
    use crate::ios::video::{AccessUnitSplitter, IrapDropper, hevc_au_is_irap};

    let mut depacketizer = HevcDepacketizer::new();
    let mut splitter = AccessUnitSplitter::new();
    let mut marker_tracker = RtpMarkerTracker::default();
    // Arrival time of each RTP timestamp, paired with the AU the depacketizer
    // later emits: the age at emission is the reorder/hold time we add.
    let mut pending: std::collections::VecDeque<(u32, Instant)> = std::collections::VecDeque::new();
    let mut last_ts: Option<u32> = None;
    let trace = std::env::var("LDF_MEDIA_TRACE").is_ok();
    let mut traced: u64 = 0;
    let mut dropper = IrapDropper::default();
    let mut stats = ReceiveStats::default();
    let mut last_irap_request: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let datagram = tokio::select! {
            _ = tick.tick() => {
                tracing::debug!(
                    datagrams = stats.datagrams,
                    access_units = stats.access_units,
                    irap_units = stats.irap_units,
                    dropped = dropper.dropped(),
                    "iOS display receive stats"
                );
                continue;
            }
            datagram = udp.recv() => match datagram {
                Ok(datagram) => datagram,
                Err(_) => break,
            },
        };
        stats.datagrams += 1;
        if is_rtcp(&datagram.data) {
            continue;
        }
        sender_port.store(datagram.source_port, Ordering::Relaxed);
        let Some(packet) = RtpPacket::parse(&datagram.data) else {
            continue;
        };
        media_ssrc.store(packet.ssrc, Ordering::Relaxed);
        if last_ts != Some(packet.timestamp) {
            pending.push_back((packet.timestamp, Instant::now()));
            last_ts = Some(packet.timestamp);
        }
        depacketizer.push(packet.sequence_number, packet.timestamp, packet.payload);
        let frame_complete = marker_tracker.push(packet.sequence_number, packet.marker);
        let output = depacketizer.take_output();
        if output.is_empty() && !frame_complete {
            continue;
        }
        let mut ready_units = if output.is_empty() {
            Vec::new()
        } else {
            splitter.feed(&output)
        };
        if frame_complete && let Some(flushed) = splitter.flush() {
            ready_units.push(flushed);
        }
        for unit in ready_units {
            stats.access_units += 1;
            if let Some((_ts, arrived)) = pending.pop_front() {
                traced += 1;
                if trace && (traced == 1 || traced.is_multiple_of(60)) {
                    eprintln!(
                        "MEDIA_TRACE au_age_ms={} pending={}",
                        arrived.elapsed().as_millis(),
                        pending.len()
                    );
                }
            }
            let irap = hevc_au_is_irap(&unit);
            if irap {
                stats.irap_units += 1;
            }
            if dropper.admit(irap) {
                if irap {
                    // Never lose a keyframe: the wait is bounded by one frame.
                    if units.send(unit).await.is_err() {
                        return;
                    }
                } else if units.try_send(unit).is_err() {
                    dropper.congest();
                }
            }
        }
        // A discarded oversized partial unit means the stream is out of sync:
        // wait for a fresh IRAP. Also keeps asking while the decoder is behind.
        if splitter.take_overflow() {
            dropper.congest();
        }
        if dropper.awaiting_irap() {
            request_irap(
                &udp,
                &sender_port,
                &media_ssrc,
                our_ssrc,
                &fir_seq,
                &mut last_irap_request,
            )
            .await;
        }
    }
}

/// Asks the device for an IRAP (compound RTCP RR+SDES+PLI+FIR), at most once
/// per [`IRAP_REQUEST_RETRY`].
async fn request_irap(
    udp: &idevice::tcp::handle::UdpSocketHandle,
    sender_port: &AtomicU16,
    media_ssrc: &AtomicU32,
    our_ssrc: u32,
    fir_seq: &AtomicU8,
    last: &mut Option<Instant>,
) {
    let now = Instant::now();
    if last.is_some_and(|previous| now.duration_since(previous) < IRAP_REQUEST_RETRY) {
        return;
    }
    *last = Some(now);
    let port = sender_port.load(Ordering::Relaxed);
    let media_ssrc = media_ssrc.load(Ordering::Relaxed);
    if port == 0 || media_ssrc == 0 {
        return;
    }
    let request = build_keyframe_request(
        our_ssrc,
        "device-farm-agent",
        media_ssrc,
        &[],
        fir_seq.fetch_add(1, Ordering::Relaxed),
    );
    if let Err(error) = udp.send_to(port, request).await {
        tracing::debug!(%error, "sending the iOS keyframe request failed");
    }
}

/// Counters logged by the display receiver.
#[derive(Debug, Default, Clone, Copy)]
struct ReceiveStats {
    datagrams: u64,
    access_units: u64,
    irap_units: u64,
}

/// HID channel over the CoreDevice HID services of one device.
struct UsbmuxdHidSession {
    state: AsyncMutex<HidState>,
}

struct HidState {
    core: Arc<CoreDevice>,
    universal: UniversalClient,
    indigo: IndigoClient,
    /// None while a finger is down. Never interrupt a drag to probe the service.
    last_release: Option<tokio::time::Instant>,
    /// Virtual keyboard, created on the first key event.
    keyboard: Option<MainKeyboardService>,
}

fn hid_failed(operation: &str, error: impl std::fmt::Display) -> AgentError {
    AgentError::Internal(format!("{operation} failed: {error}"))
}

/// Linear interpolation of a normalized coordinate.
fn lerp(a: u16, b: u16, t: f64) -> u16 {
    (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u16
}

/// A read-only round trip. A successful report write alone does not mean
/// that the phone has registered its touch surface yet.
async fn check_touchscreen(client: &mut UniversalClient) -> Result<(), AgentError> {
    wait_for_touchscreen(client, |client| {
        Box::pin(async move {
            let surfaces = client
                .list_connected_services()
                .await
                .map_err(|error| hid_failed("query iOS HID services", error))?;
            Ok(surfaces
                .iter()
                .any(|s| s.service_id == idevice::core_device::DIGITIZER_SURFACE_MAIN_TOUCHSCREEN))
        })
    })
    .await
}

async fn wait_for_touchscreen<T>(
    state: &mut T,
    registered: impl Fn(&mut T) -> TransportFuture<'_, bool>,
) -> Result<(), AgentError> {
    let probe = async {
        while !registered(state).await? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    };
    tokio::time::timeout(TOUCH_PROBE_TIMEOUT, probe)
        .await
        .map_err(|_| AgentError::Internal("iOS touchscreen registration timed out".into()))?
}

fn needs_touch_probe(last_release: &mut Option<tokio::time::Instant>) -> bool {
    last_release
        .take()
        .is_some_and(|at| at.elapsed() >= TOUCH_IDLE)
}

impl HidState {
    async fn contact(&mut self, x: u16, y: u16) -> Result<(), AgentError> {
        if needs_touch_probe(&mut self.last_release) {
            let start = Instant::now();
            if let Err(error) = check_touchscreen(&mut self.universal).await {
                // No input has been written yet. Never repeat an ambiguous touch
                // or replace a channel owning a registered virtual keyboard.
                if self.keyboard.is_some() {
                    return Err(error);
                }
                tracing::warn!(%error, "refreshing idle iOS HID services before contact");
                let mut slot = self.core.rsd.lock().await;
                let (mut universal, indigo) = self.core.connect_hid_services(&mut slot).await?;
                drop(slot);
                check_touchscreen(&mut universal).await?;
                self.universal = universal;
                self.indigo = indigo;
            }
            tracing::debug!(
                probe_ms = start.elapsed().as_millis(),
                "idle iOS touchscreen ready"
            );
        }
        self.universal
            .send_touchscreen(idevice::core_device::TOUCHSCREEN_STATE_CONTACT, x, y, None)
            .await
            .map_err(|error| hid_failed("send the touch contact", error))
    }

    async fn release(&mut self, x: u16, y: u16) -> Result<(), AgentError> {
        self.universal
            .send_touchscreen(idevice::core_device::TOUCHSCREEN_STATE_RELEASE, x, y, None)
            .await
            .map_err(|error| hid_failed("send the touch release", error))?;
        self.last_release = Some(tokio::time::Instant::now());
        Ok(())
    }

    async fn tap(&mut self, x: u16, y: u16) -> Result<(), AgentError> {
        self.contact(x, y).await?;
        tokio::time::sleep(TAP_HOLD).await;
        self.release(x, y).await
    }

    async fn drag(
        &mut self,
        from: (u16, u16),
        to: (u16, u16),
        duration_ms: u32,
    ) -> Result<(), AgentError> {
        let steps = (duration_ms / DRAG_STEP.as_millis() as u32).max(1);
        let delay = Duration::from_millis(u64::from(duration_ms / steps));
        for step in 0..=steps {
            let t = f64::from(step) / f64::from(steps);
            self.contact(lerp(from.0, to.0, t), lerp(from.1, to.1, t))
                .await?;
            if step < steps {
                tokio::time::sleep(delay).await;
            }
        }
        self.release(to.0, to.1).await
    }

    async fn long_press(&mut self, x: u16, y: u16) -> Result<(), AgentError> {
        self.contact(x, y).await?;
        let mut held = Duration::ZERO;
        while held < LONG_PRESS_HOLD {
            tokio::time::sleep(LONG_PRESS_SAMPLE).await;
            held += LONG_PRESS_SAMPLE;
            self.contact(x, y).await?;
        }
        self.release(x, y).await
    }

    async fn button(&mut self, button: IosButton) -> Result<(), AgentError> {
        let (page, code) = button.usage();
        self.indigo
            .send_button(page, code, ButtonState::Down)
            .await
            .map_err(|error| hid_failed("press the hardware button", error))?;
        tokio::time::sleep(TAP_HOLD).await;
        self.indigo
            .send_button(page, code, ButtonState::Up)
            .await
            .map_err(|error| hid_failed("release the hardware button", error))
    }

    async fn key(&mut self, usage: u8, down: bool) -> Result<(), AgentError> {
        if self.keyboard.is_none() {
            let keyboard = self
                .universal
                .create_main_keyboard()
                .await
                .map_err(|error| hid_failed("create the virtual keyboard", error))?;
            // The device attaches the new keyboard surface asynchronously; a
            // key sent too early is dropped or latches its modifier.
            tokio::time::sleep(KEYBOARD_ATTACH_SETTLE).await;
            self.keyboard = Some(keyboard);
        }
        let keyboard = self
            .keyboard
            .as_mut()
            .expect("the keyboard was created above");
        let usage = KeyboardUsage::new(u16::from(usage))
            .map_err(|error| hid_failed("map the keyboard usage", error))?;
        let result = if down {
            self.universal.main_keyboard_key_down(keyboard, usage).await
        } else {
            self.universal.main_keyboard_key_up(keyboard, usage).await
        };
        result.map_err(|error| hid_failed("send the keyboard report", error))
    }
}

impl IosHidSession for UsbmuxdHidSession {
    fn send(&self, request: HidRequest) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            let operation = async {
                match request {
                    HidRequest::Tap { x, y } => state.tap(x, y).await,
                    HidRequest::Contact { x, y } => state.contact(x, y).await,
                    HidRequest::Release { x, y } => state.release(x, y).await,
                    HidRequest::Drag {
                        from,
                        to,
                        duration_ms,
                    } => state.drag(from, to, duration_ms).await,
                    HidRequest::LongPress { x, y } => state.long_press(x, y).await,
                    HidRequest::Key { usage, down } => state.key(usage, down).await,
                    HidRequest::Button { button } => state.button(button).await,
                }
            };
            match tokio::time::timeout(IOS_OPERATION_TIMEOUT, operation).await {
                Ok(result) => result,
                Err(_) => Err(AgentError::Internal(format!(
                    "HID request {request:?} timed out after {IOS_OPERATION_TIMEOUT:?}"
                ))),
            }
        })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            // dtuhidd dispatches events asynchronously; give the last ones
            // time to be delivered before their streams close.
            tokio::time::sleep(HID_CLOSE_GRACE).await;
            if let Some(mut keyboard) = state.keyboard.take() {
                match tokio::time::timeout(
                    IOS_OPERATION_TIMEOUT,
                    state.universal.remove_main_keyboard(&mut keyboard),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "failed to remove the iOS virtual keyboard");
                    }
                    Err(_) => tracing::debug!("removing the iOS virtual keyboard timed out"),
                }
            }
            Ok(())
        })
    }
}

impl IosTransport for UsbmuxdTransport {
    fn device_info(&self) -> TransportFuture<'_, IosDeviceInfo> {
        Box::pin(async move {
            let mut lockdown = bounded(
                "connect to lockdown",
                LockdownClient::connect(&self.core.provider),
            )
            .await?;
            let name = self
                .lockdown_string(&mut lockdown, "DeviceName")
                .await
                .unwrap_or_else(|| self.udid.clone());
            let model = self
                .lockdown_string(&mut lockdown, "ProductType")
                .await
                .map(|raw| device_farm_protocol::display_model_name(&raw).to_string());
            let os_version = self.lockdown_string(&mut lockdown, "ProductVersion").await;
            Ok(IosDeviceInfo {
                udid: self.udid.clone(),
                name,
                model,
                os_version,
            })
        })
    }

    fn battery(&self) -> TransportFuture<'_, IosBattery> {
        Box::pin(async move {
            let mut lockdown = bounded(
                "connect to lockdown",
                LockdownClient::connect(&self.core.provider),
            )
            .await?;
            let pairing = bounded(
                "load the pairing record",
                self.core.provider.get_pairing_file(),
            )
            .await?;
            bounded("start a lockdown session", lockdown.start_session(&pairing)).await?;
            let level = bounded(
                "read the battery level",
                lockdown.get_value(Some("BatteryCurrentCapacity"), Some(BATTERY_DOMAIN)),
            )
            .await
            .ok()
            .and_then(|value| plist_number(&value))
            .map(|capacity| (capacity as f32 / 100.0).clamp(0.0, 1.0));
            let charging = bounded(
                "read the charging state",
                lockdown.get_value(Some("BatteryIsCharging"), Some(BATTERY_DOMAIN)),
            )
            .await
            .ok()
            .and_then(|value| value.as_boolean());
            let _ = lockdown.stop_session().await;
            Ok(IosBattery {
                level,
                temperature_celsius: None,
                charging,
            })
        })
    }

    fn screen_size(&self) -> TransportFuture<'_, (u32, u32)> {
        Box::pin(self.primary_display_size())
    }

    fn list_apps(&self) -> TransportFuture<'_, Vec<IosApp>> {
        Box::pin(async move {
            let mut apps = self.app_client().await?;
            let entries = bounded(
                "list installed apps",
                apps.list_apps(true, true, true, true, true),
            )
            .await?;
            Ok(entries
                .into_iter()
                .map(|entry| IosApp {
                    bundle_id: entry.bundle_identifier,
                    name: entry.name,
                    version: entry.version,
                    path: Some(entry.path),
                })
                .collect())
        })
    }

    fn launch_app<'a>(
        &'a self,
        bundle_id: &'a str,
        terminate_existing: bool,
    ) -> TransportFuture<'a, u32> {
        Box::pin(async move {
            if !device_farm_protocol::frame::is_valid_bundle_id(bundle_id) {
                return Err(AgentError::Internal(format!(
                    "invalid bundle id {bundle_id:?}"
                )));
            }
            let mut apps = self.app_client().await?;
            let response = bounded(
                "launch the app",
                apps.launch_application(
                    bundle_id,
                    &[],
                    terminate_existing,
                    false,
                    None,
                    None,
                    None,
                ),
            )
            .await?;
            Ok(response.pid)
        })
    }

    fn terminate_app<'a>(&'a self, bundle_id: &'a str) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            if !device_farm_protocol::frame::is_valid_bundle_id(bundle_id) {
                return Err(AgentError::Internal(format!(
                    "invalid bundle id {bundle_id:?}"
                )));
            }
            let mut apps = self.app_client().await?;
            let installed = bounded(
                "list installed apps",
                apps.list_apps(true, true, true, true, true),
            )
            .await?;
            let app_path = installed
                .iter()
                .find(|app| app.bundle_identifier == bundle_id)
                .map(|app| app.path.clone());
            let Some(app_path) = app_path else {
                return Err(AgentError::Internal(format!(
                    "no installed app with bundle id {bundle_id:?}"
                )));
            };
            let processes = bounded("list running processes", apps.list_processes()).await?;
            let pids: Vec<u32> = processes
                .iter()
                .filter(|process| process_belongs_to_app(process, &app_path))
                .map(|process| process.pid)
                .collect();
            if pids.is_empty() {
                return Err(AgentError::Internal(format!(
                    "no running process found for {bundle_id:?}"
                )));
            }
            for pid in pids {
                bounded("terminate the app", apps.send_signal(pid, TERMINATE_SIGNAL)).await?;
            }
            Ok(())
        })
    }

    fn syslog(&self) -> TransportFuture<'_, mpsc::Receiver<String>> {
        Box::pin(async move {
            let mut client = bounded(
                "connect to the syslog relay",
                SyslogRelayClient::connect(&self.core.provider),
            )
            .await?;
            let (lines_tx, lines_rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
            tokio::spawn(async move {
                let mut framer = SyslogFramer::new();
                loop {
                    match client
                        .idevice
                        .read_any(LOG_SOURCE_MAX_LINE_BYTES as u32)
                        .await
                    {
                        Ok(chunk) if !chunk.is_empty() => {
                            for record in framer.feed(&chunk) {
                                if lines_tx.send(record).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(_) => {
                            tracing::debug!("iOS syslog relay closed");
                            break;
                        }
                        Err(error) => {
                            tracing::debug!(error = %error, "iOS syslog relay ended");
                            break;
                        }
                    }
                }
            });
            Ok(lines_rx)
        })
    }

    fn open_display(&self) -> TransportFuture<'_, Arc<dyn IosDisplay>> {
        Box::pin(self.open_display_session())
    }

    fn prepare_display(&self) -> Option<TransportFuture<'_, ()>> {
        Some(Box::pin(ddi::ensure(self.core.clone())))
    }

    fn install_app<'a>(
        &'a self,
        path: &'a std::path::Path,
        filename: &'a str,
    ) -> TransportFuture<'a, String> {
        let path = path.to_path_buf();
        let filename = filename.to_string();
        Box::pin(async move {
            let canonical = crate::validate_staged_package_path(&path, "ipa")?;
            let sanitized: String = filename
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let trimmed = sanitized.trim_start_matches('.');
            let safe_name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
                "app.ipa".to_string()
            } else if trimmed.to_ascii_lowercase().ends_with(".ipa") {
                trimmed.to_string()
            } else {
                format!("{trimmed}.ipa")
            };
            let remote_path = format!("PublicStaging/{safe_name}");

            let mut afc =
                bounded("connect to AFC", AfcClient::connect(&self.core.provider)).await?;
            let _ = afc.mk_dir("PublicStaging").await;
            let local = tokio::fs::File::open(&canonical)
                .await
                .map_err(|e| AgentError::Internal(format!("open {}: {e}", canonical.display())))?;
            {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut remote = afc
                    .open(&remote_path, AfcFopenMode::WrOnly)
                    .await
                    .map_err(|e| AgentError::Internal(format!("open AFC staging file: {e}")))?;
                let mut bounded_local = local.take(crate::MAX_STAGED_PACKAGE_BYTES + 1);
                let copied = tokio::io::copy(&mut bounded_local, &mut remote)
                    .await
                    .map_err(|e| AgentError::Internal(format!("upload IPA over USB AFC: {e}")))?;
                if copied > crate::MAX_STAGED_PACKAGE_BYTES {
                    drop(remote);
                    let _ = afc.remove(&remote_path).await;
                    return Err(AgentError::InvalidPath(
                        "staged IPA exceeded 512 MiB upload limit".to_string(),
                    ));
                }
                let _ = remote.flush().await;
            }

            let mut inst = bounded(
                "connect to installation_proxy",
                InstallationProxyClient::connect(&self.core.provider),
            )
            .await?;
            let install_res =
                tokio::time::timeout(Duration::from_secs(180), inst.install(&remote_path, None))
                    .await
                    .map_err(|_| {
                        AgentError::Internal("iOS app installation timed out".to_string())
                    })?
                    .map_err(|e| {
                        AgentError::Internal(format!("installation_proxy rejected IPA: {e}"))
                    });

            let _ = afc.remove(&remote_path).await;
            install_res?;
            Ok(format!("Installed {filename}"))
        })
    }
}

/// Incremental `\n\0`-delimited syslog record framer with a hard per-record cap.
///
/// Overlong records keep their first [`LOG_SOURCE_MAX_LINE_BYTES`] bytes and
/// discard the rest through the next delimiter, mirroring the shared
/// [`device_log_util::BoundedLineReader`]. Invalid UTF-8 is replaced, never an
/// error.
#[derive(Debug, Default)]
struct SyslogFramer {
    pending: Vec<u8>,
    discarding: bool,
    last: u8,
}

impl SyslogFramer {
    fn new() -> Self {
        Self::default()
    }

    /// Feeds one raw chunk and returns every complete record it finished.
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut records = Vec::new();
        for &byte in bytes {
            if self.discarding {
                // Drop the rest of an overlong record, then emit its prefix.
                if self.last == b'\n' && byte == 0 {
                    self.discarding = false;
                    records.push(String::from_utf8_lossy(&self.pending).into_owned());
                    self.pending.clear();
                }
            } else {
                self.pending.push(byte);
                if self.pending.ends_with(b"\n\0") {
                    self.pending.truncate(self.pending.len() - 2);
                    records.push(String::from_utf8_lossy(&self.pending).into_owned());
                    self.pending.clear();
                } else if self.pending.len() > LOG_SOURCE_MAX_LINE_BYTES {
                    self.pending.truncate(LOG_SOURCE_MAX_LINE_BYTES);
                    self.discarding = true;
                }
            }
            self.last = byte;
        }
        records
    }
}

/// Real device source backed by usbmuxd.
pub struct UsbmuxdSource {
    addr: UsbmuxdAddr,
    label: String,
}

impl UsbmuxdSource {
    /// Resolves the usbmuxd address (`configured` > `USBMUXD_SOCKET_ADDRESS` >
    /// platform default).
    pub fn new(configured: Option<&str>, label: impl Into<String>) -> Result<Self, AgentError> {
        let addr = match configured {
            Some(value) => parse_usbmuxd_addr(value)?,
            None => UsbmuxdAddr::from_env_var().map_err(|error| {
                AgentError::Internal(format!("invalid USBMUXD_SOCKET_ADDRESS: {error}"))
            })?,
        };
        Ok(Self {
            addr,
            label: label.into(),
        })
    }

    /// Address this source connects to.
    pub fn addr(&self) -> &UsbmuxdAddr {
        &self.addr
    }
}

/// Parses `host:port` as TCP or, on Unix, any other value as a socket path.
pub fn parse_usbmuxd_addr(value: &str) -> Result<UsbmuxdAddr, AgentError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AgentError::Internal(
            "usbmuxd address must not be empty".to_string(),
        ));
    }
    #[cfg(unix)]
    if !value.contains(':') {
        return Ok(UsbmuxdAddr::UnixSocket(value.to_string()));
    }
    let addr: SocketAddr = value.parse().map_err(|error| {
        AgentError::Internal(format!("invalid usbmuxd TCP address {value:?}: {error}"))
    })?;
    Ok(UsbmuxdAddr::TcpSocket(addr))
}

/// One error message for every way usbmuxd can be missing or unreachable.
pub fn usbmuxd_unavailable(addr: &UsbmuxdAddr, detail: &str) -> AgentError {
    AgentError::Internal(format!(
        "usbmuxd is not reachable at {addr:?}: {detail}. \
         Connect the iPhone over USB, unlock it, tap Trust, and enable \
         Settings > Privacy & Security > Developer Mode. The platform driver must also be installed: \
         macOS has usbmuxd built in; Windows needs Apple Devices or iTunes (Apple Mobile Device Support); \
         Linux needs usbmuxd and the libimobiledevice udev rules."
    ))
}

impl IosDeviceSource for UsbmuxdSource {
    fn devices(&self) -> TransportFuture<'_, Vec<IosDeviceEntry>> {
        Box::pin(async move {
            let mut connection =
                match tokio::time::timeout(IOS_OPERATION_TIMEOUT, self.addr.connect(0)).await {
                    Ok(Ok(connection)) => connection,
                    Ok(Err(error)) => {
                        return Err(usbmuxd_unavailable(&self.addr, &error.to_string()));
                    }
                    Err(_) => {
                        return Err(usbmuxd_unavailable(&self.addr, "connection timed out"));
                    }
                };
            let devices = bounded("list USB devices", connection.get_devices()).await?;
            let mut entries = Vec::with_capacity(devices.len());
            for device in devices {
                match &device.connection_type {
                    Connection::Usb => entries.push(IosDeviceEntry {
                        udid: device.udid.clone(),
                        transport: Arc::new(UsbmuxdTransport::new(
                            &device,
                            self.addr.clone(),
                            self.label.clone(),
                        )),
                    }),
                    Connection::Network(address) => tracing::debug!(
                        udid = %device.udid,
                        %address,
                        "skipping network iOS device: the CoreDevice tunnel path requires USB"
                    ),
                    Connection::Unknown(kind) => tracing::debug!(
                        udid = %device.udid,
                        kind,
                        "skipping iOS device with an unknown connection type"
                    ),
                }
            }
            Ok(entries)
        })
    }
}

/// True when a running process's executable lives inside the app bundle.
///
/// The match is on a path boundary: `/Foo.app2/...` does not belong to
/// `/Foo.app`.
pub fn process_belongs_to_app(process: &ProcessToken, app_path: &str) -> bool {
    let Some(relative) = process
        .executable_url
        .as_ref()
        .map(|url| url.relative.as_str())
    else {
        return false;
    };
    let executable = relative.strip_prefix("file://").unwrap_or(relative);
    let app_path = app_path.trim_end_matches('/');
    if app_path.is_empty() {
        return false;
    }
    executable == app_path
        || executable
            .strip_prefix(app_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Extracts the primary display's native pixel size from a `getdisplayinfo` reply.
pub fn parse_primary_display_size(value: &plist::Value) -> Option<(u32, u32)> {
    let displays = value.as_dictionary()?.get("displays")?.as_array()?;
    let primary = displays.iter().find_map(|display| {
        let display = display.as_dictionary()?;
        (display.get("primary").and_then(plist::Value::as_boolean) == Some(true)).then_some(display)
    })?;
    let native = primary.get("nativeSize")?.as_array()?;
    let width = native.first().and_then(plist_number)?;
    let height = native.get(1).and_then(plist_number)?;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some((width.round() as u32, height.round() as u32))
}

/// Reads a plist number as `f64` regardless of integer/real encoding.
pub fn plist_number(value: &plist::Value) -> Option<f64> {
    value
        .as_real()
        .or_else(|| value.as_unsigned_integer().map(|number| number as f64))
        .or_else(|| value.as_signed_integer().map(|number| number as f64))
}

/// In-memory transport used by tests and local demos.
///
/// Clones share state, so a test can keep one clone for assertions while the
/// backend owns another behind `Arc<dyn IosTransport>`. Every call is recorded
/// as an [`IosCall`], which is how request shapes are asserted.
#[derive(Debug, Clone, Default)]
pub struct MockTransport {
    state: Arc<Mutex<MockState>>,
}

/// One request observed by [`MockTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IosCall {
    DeviceInfo,
    Battery,
    ScreenSize,
    ListApps,
    LaunchApp {
        bundle_id: String,
        terminate_existing: bool,
    },
    TerminateApp {
        bundle_id: String,
    },
    Syslog,
    OpenDisplay,
    PrepareDisplay,
    CloseDisplay,
    KeyframeRequest,
    OpenHid,
    Hid(HidRequest),
    CloseHid,
}

#[derive(Debug)]
struct MockState {
    device_info: Option<IosDeviceInfo>,
    device_info_error: Option<String>,
    battery: IosBattery,
    screen_size: (u32, u32),
    apps: Vec<IosApp>,
    launch_pid: u32,
    launch_error: Option<String>,
    terminate_error: Option<String>,
    syslog_lines: Vec<String>,
    display_error: Option<AgentError>,
    auto_ddi: Option<Result<(), AgentError>>,
    hevc_units: Vec<Vec<u8>>,
    end_hevc_stream: bool,
    hid_error: Option<String>,
    hid_hang: bool,
    hid_send_error: Option<String>,
    calls: Vec<IosCall>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            device_info: None,
            device_info_error: None,
            battery: IosBattery::default(),
            screen_size: (390, 844),
            apps: Vec::new(),
            launch_pid: 4242,
            launch_error: None,
            terminate_error: None,
            syslog_lines: Vec::new(),
            display_error: None,
            auto_ddi: None,
            hevc_units: Vec::new(),
            end_hevc_stream: false,
            hid_error: None,
            hid_hang: false,
            hid_send_error: None,
            calls: Vec::new(),
        }
    }
}

fn default_mock_device_info() -> IosDeviceInfo {
    IosDeviceInfo {
        udid: "mock-udid".to_string(),
        name: "Mock iPhone".to_string(),
        model: Some("iPhone99,1".to_string()),
        os_version: Some("99.0".to_string()),
    }
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, call: IosCall) {
        self.lock().calls.push(call);
    }

    /// Every request this transport has received, in order.
    pub fn calls(&self) -> Vec<IosCall> {
        self.lock().calls.clone()
    }

    pub fn with_device_info(self, info: IosDeviceInfo) -> Self {
        self.lock().device_info = Some(info);
        self
    }

    /// Makes [`IosTransport::device_info`] fail, as lockdown would for an
    /// untrusted or disconnected device.
    pub fn fail_device_info(self, message: impl Into<String>) -> Self {
        self.lock().device_info_error = Some(message.into());
        self
    }

    pub fn with_battery(self, battery: IosBattery) -> Self {
        self.lock().battery = battery;
        self
    }

    pub fn with_screen_size(self, width: u32, height: u32) -> Self {
        self.lock().screen_size = (width, height);
        self
    }

    pub fn with_apps(self, apps: Vec<IosApp>) -> Self {
        self.lock().apps = apps;
        self
    }

    pub fn with_launch_pid(self, pid: u32) -> Self {
        self.lock().launch_pid = pid;
        self
    }

    pub fn fail_launch(self, message: impl Into<String>) -> Self {
        self.lock().launch_error = Some(message.into());
        self
    }

    pub fn fail_terminate(self, message: impl Into<String>) -> Self {
        self.lock().terminate_error = Some(message.into());
        self
    }

    pub fn with_syslog_lines(self, lines: Vec<String>) -> Self {
        self.lock().syslog_lines = lines;
        self
    }

    /// Annex-B HEVC access units the mock display hands to the video task.
    pub fn with_hevc_units(self, units: Vec<Vec<u8>>) -> Self {
        self.lock().hevc_units = units;
        self
    }

    /// Ends the display stream once the canned HEVC units are consumed
    /// (by default it stays open like a live device stream).
    pub fn with_hevc_stream_end(self) -> Self {
        self.lock().end_hevc_stream = true;
        self
    }

    /// Makes [`IosTransport::open_display`] fail, as it would on a device
    /// without the display developer service.
    pub fn fail_display(self, message: impl Into<String>) -> Self {
        self.lock().display_error = Some(AgentError::Internal(message.into()));
        self
    }

    /// Simulates a device that does not advertise the display service.
    pub fn missing_display_service(self, status: DdiStatus) -> Self {
        self.lock().display_error = Some(AgentError::IosDisplayUnavailable(status));
        self
    }

    /// Enables automatic DDI preparation with a scripted result.
    pub fn with_auto_ddi(self, result: Result<(), AgentError>) -> Self {
        self.lock().auto_ddi = Some(result);
        self
    }

    /// Simulates the end of a call or a newly mounted developer image.
    pub fn restore_display(&self) {
        self.lock().display_error = None;
    }

    /// Makes [`IosDisplay::open_hid`] fail, as it would on a device without
    /// the HID developer services.
    pub fn fail_hid(self, message: impl Into<String>) -> Self {
        self.lock().hid_error = Some(message.into());
        self
    }

    /// Makes every HID request hang forever, for timeout tests.
    pub fn hang_hid(self) -> Self {
        self.lock().hid_hang = true;
        self
    }

    /// Makes every HID request fail with `message`.
    pub fn fail_hid_send(self, message: impl Into<String>) -> Self {
        self.lock().hid_send_error = Some(message.into());
        self
    }
}

impl IosTransport for MockTransport {
    fn device_info(&self) -> TransportFuture<'_, IosDeviceInfo> {
        Box::pin(async move {
            self.record(IosCall::DeviceInfo);
            let state = self.lock();
            if let Some(message) = &state.device_info_error {
                return Err(AgentError::Internal(message.clone()));
            }
            Ok(state
                .device_info
                .clone()
                .unwrap_or_else(default_mock_device_info))
        })
    }

    fn battery(&self) -> TransportFuture<'_, IosBattery> {
        Box::pin(async move {
            self.record(IosCall::Battery);
            Ok(self.lock().battery)
        })
    }

    fn screen_size(&self) -> TransportFuture<'_, (u32, u32)> {
        Box::pin(async move {
            self.record(IosCall::ScreenSize);
            Ok(self.lock().screen_size)
        })
    }

    fn list_apps(&self) -> TransportFuture<'_, Vec<IosApp>> {
        Box::pin(async move {
            self.record(IosCall::ListApps);
            Ok(self.lock().apps.clone())
        })
    }

    fn launch_app<'a>(
        &'a self,
        bundle_id: &'a str,
        terminate_existing: bool,
    ) -> TransportFuture<'a, u32> {
        Box::pin(async move {
            self.record(IosCall::LaunchApp {
                bundle_id: bundle_id.to_string(),
                terminate_existing,
            });
            let state = self.lock();
            if let Some(message) = &state.launch_error {
                return Err(AgentError::Internal(message.clone()));
            }
            Ok(state.launch_pid)
        })
    }

    fn terminate_app<'a>(&'a self, bundle_id: &'a str) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            self.record(IosCall::TerminateApp {
                bundle_id: bundle_id.to_string(),
            });
            let state = self.lock();
            if let Some(message) = &state.terminate_error {
                return Err(AgentError::Internal(message.clone()));
            }
            Ok(())
        })
    }

    fn syslog(&self) -> TransportFuture<'_, mpsc::Receiver<String>> {
        Box::pin(async move {
            self.record(IosCall::Syslog);
            let lines = self.lock().syslog_lines.clone();
            let (lines_tx, lines_rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
            for line in lines {
                if lines_tx.try_send(line).is_err() {
                    break;
                }
            }
            drop(lines_tx);
            Ok(lines_rx)
        })
    }

    fn prepare_display(&self) -> Option<TransportFuture<'_, ()>> {
        let result = self.lock().auto_ddi.clone()?;
        Some(Box::pin(async move {
            self.record(IosCall::PrepareDisplay);
            result?;
            self.restore_display();
            Ok(())
        }))
    }

    fn open_display(&self) -> TransportFuture<'_, Arc<dyn IosDisplay>> {
        Box::pin(async move {
            self.record(IosCall::OpenDisplay);
            let (units, end_stream) = {
                let state = self.lock();
                if let Some(error) = &state.display_error {
                    return Err(error.clone());
                }
                (state.hevc_units.clone(), state.end_hevc_stream)
            };
            Ok(Arc::new(MockDisplay {
                state: self.state.clone(),
                units: Mutex::new(units.into()),
                end_stream,
            }) as Arc<dyn IosDisplay>)
        })
    }
}

/// Display session handed out by [`MockTransport`]: records display-level
/// requests in the transport's shared call log and serves canned HEVC units.
pub struct MockDisplay {
    state: Arc<Mutex<MockState>>,
    units: Mutex<std::collections::VecDeque<Vec<u8>>>,
    end_stream: bool,
}

impl MockDisplay {
    fn lock(&self) -> MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl IosDisplay for MockDisplay {
    fn next_hevc(&self) -> TransportFuture<'_, Option<Vec<u8>>> {
        Box::pin(async move {
            if let Some(unit) = self
                .units
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
            {
                return Ok(Some(unit));
            }
            if self.end_stream {
                return Ok(None);
            }
            // A live stream with nothing new: pend until the task is cancelled.
            Ok(std::future::pending::<Option<Vec<u8>>>().await)
        })
    }

    fn open_hid(&self) -> TransportFuture<'_, Arc<dyn IosHidSession>> {
        Box::pin(async move {
            self.lock().calls.push(IosCall::OpenHid);
            if let Some(message) = self.lock().hid_error.clone() {
                return Err(AgentError::Internal(message));
            }
            Ok(Arc::new(MockHidSession {
                state: self.state.clone(),
            }) as Arc<dyn IosHidSession>)
        })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.lock().calls.push(IosCall::KeyframeRequest);
            Ok(())
        })
    }

    fn stop(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.lock().calls.push(IosCall::CloseDisplay);
            Ok(())
        })
    }
}

/// HID session handed out by [`MockTransport`]; records every request in the
/// transport's shared call log.
struct MockHidSession {
    state: Arc<Mutex<MockState>>,
}

impl MockHidSession {
    fn lock(&self) -> MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl IosHidSession for MockHidSession {
    fn send(&self, request: HidRequest) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let (hang, error) = {
                let state = self.lock();
                (state.hid_hang, state.hid_send_error.clone())
            };
            if hang {
                std::future::pending::<()>().await;
            }
            if let Some(message) = error {
                return Err(AgentError::Internal(message));
            }
            self.lock().calls.push(IosCall::Hid(request));
            Ok(())
        })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.lock().calls.push(IosCall::CloseHid);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::ExecutableUrl;

    #[tokio::test(start_paused = true)]
    async fn idle_probe_runs_before_contact_and_never_during_a_drag() {
        let mut released = Some(tokio::time::Instant::now());
        assert!(!needs_touch_probe(&mut released));
        released = Some(tokio::time::Instant::now());
        tokio::time::advance(TOUCH_IDLE).await;
        assert!(needs_touch_probe(&mut released));
        tokio::time::advance(TOUCH_IDLE).await;
        assert!(!needs_touch_probe(&mut released));
    }

    #[tokio::test(start_paused = true)]
    async fn touchscreen_probe_waits_for_registration_but_is_bounded() {
        let mut checks = 0;
        wait_for_touchscreen(&mut checks, |n| {
            *n += 1;
            Box::pin(std::future::ready(Ok(*n == 3)))
        })
        .await
        .unwrap();
        assert_eq!(checks, 3);
        let start = tokio::time::Instant::now();
        assert!(
            wait_for_touchscreen(&mut (), |_| Box::pin(std::future::ready(Ok(false))))
                .await
                .is_err()
        );
        assert_eq!(start.elapsed(), TOUCH_PROBE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn display_discovery_bounds_ddi_probe_and_skips_it_when_video_is_available() {
        #[derive(Debug)]
        struct StalledProvider(u32);
        impl RsdProvider for StalledProvider {
            async fn connect_to_service_port(
                &mut self,
                port: u16,
            ) -> Result<Box<dyn ReadWrite>, IdeviceError> {
                assert_eq!(port, 123);
                self.0 += 1;
                std::future::pending().await
            }
        }
        let service = |port| idevice::rsd::RsdService {
            port,
            entitlement: String::new(),
            uses_remote_xpc: true,
            features: None,
            service_version: None,
        };
        let mut handshake = RsdHandshake {
            services: [(DEVICE_INFO_SERVICE.into(), service(100))].into(),
            properties: Default::default(),
            uuid: String::new(),
            protocol_version: 1,
        };
        let mut provider = StalledProvider(0);
        for with_cryptexd in [false, true] {
            if with_cryptexd {
                handshake
                    .services
                    .insert("com.apple.security.cryptexd.remote".into(), service(123));
            }
            let start = tokio::time::Instant::now();
            assert!(matches!(
                display_service_port(&mut provider, &handshake).await,
                Err(AgentError::IosDisplayUnavailable(DdiStatus::Unknown))
            ));
            assert_eq!(
                start.elapsed(),
                Duration::from_secs(if with_cryptexd { 2 } else { 0 })
            );
        }
        handshake
            .services
            .insert(DISPLAY_SERVICE.into(), service(456));
        assert_eq!(
            display_service_port(&mut provider, &handshake)
                .await
                .unwrap(),
            456
        );
        assert_eq!(provider.0, 1);
    }

    fn plist_from_xml(xml: &str) -> plist::Value {
        plist::from_bytes(xml.as_bytes()).expect("parse plist fixture")
    }

    #[test]
    fn parses_primary_display_size_from_getdisplayinfo() {
        let value = plist_from_xml(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0">
            <dict>
              <key>displays</key>
              <array>
                <dict>
                  <key>primary</key><false/>
                  <key>nativeSize</key><array><real>1184.0</real><real>2544.0</real></array>
                </dict>
                <dict>
                  <key>primary</key><true/>
                  <key>nativeSize</key><array><real>1170.0</real><real>2532.0</real></array>
                </dict>
              </array>
            </dict>
            </plist>"#,
        );
        assert_eq!(parse_primary_display_size(&value), Some((1170, 2532)));
    }

    #[test]
    fn rejects_display_info_without_a_primary_display() {
        let value = plist_from_xml(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <plist version="1.0"><dict><key>displays</key><array/></dict></plist>"#,
        );
        assert_eq!(parse_primary_display_size(&value), None);
        assert_eq!(parse_primary_display_size(&plist::Value::from(true)), None);
    }

    #[test]
    fn plist_number_accepts_integers_and_reals() {
        assert_eq!(plist_number(&plist::Value::from(100)), Some(100.0));
        assert_eq!(plist_number(&plist::Value::from(97.5)), Some(97.5));
        assert_eq!(plist_number(&plist::Value::from("100")), None);
    }

    #[test]
    fn process_matching_uses_the_app_bundle_path() {
        let process = ProcessToken {
            pid: 42,
            executable_url: Some(ExecutableUrl {
                relative:
                    "file:///private/var/containers/Bundle/Application/UUID/MobileSafari.app/MobileSafari"
                        .to_string(),
            }),
        };
        assert!(process_belongs_to_app(
            &process,
            "/private/var/containers/Bundle/Application/UUID/MobileSafari.app"
        ));
        assert!(process_belongs_to_app(
            &process,
            "/private/var/containers/Bundle/Application/UUID/MobileSafari.app/"
        ));
        assert!(!process_belongs_to_app(
            &process,
            "/Applications/Preferences.app"
        ));
        // Prefix matches on a path boundary only: a sibling bundle whose name
        // merely starts with the app path must not match.
        assert!(!process_belongs_to_app(
            &process,
            "/private/var/containers/Bundle/Application/UUID/MobileSafari.app2"
        ));
        let sibling = ProcessToken {
            pid: 44,
            executable_url: Some(ExecutableUrl {
                relative:
                    "file:///private/var/containers/Bundle/Application/UUID/MobileSafari.app2/Helper"
                        .to_string(),
            }),
        };
        assert!(!process_belongs_to_app(
            &sibling,
            "/private/var/containers/Bundle/Application/UUID/MobileSafari.app"
        ));
        let exact = ProcessToken {
            pid: 45,
            executable_url: Some(ExecutableUrl {
                relative: "file:///Applications/Preferences.app".to_string(),
            }),
        };
        assert!(process_belongs_to_app(
            &exact,
            "/Applications/Preferences.app"
        ));
        let no_url = ProcessToken {
            pid: 43,
            executable_url: None,
        };
        assert!(!process_belongs_to_app(
            &no_url,
            "/Applications/Preferences.app"
        ));
    }

    #[test]
    fn parses_usbmuxd_addresses() {
        assert!(parse_usbmuxd_addr("").is_err());
        assert!(parse_usbmuxd_addr("127.0.0.1:notaport").is_err());
        #[cfg(unix)]
        {
            // Non-TCP values are Unix socket paths.
            assert!(matches!(
                parse_usbmuxd_addr("/var/run/usbmuxd"),
                Ok(UsbmuxdAddr::UnixSocket(_))
            ));
            assert!(matches!(
                parse_usbmuxd_addr("not an address"),
                Ok(UsbmuxdAddr::UnixSocket(_))
            ));
        }
        #[cfg(not(unix))]
        assert!(parse_usbmuxd_addr("not an address").is_err());
        assert!(matches!(
            parse_usbmuxd_addr("127.0.0.1:27015"),
            Ok(UsbmuxdAddr::TcpSocket(_))
        ));
    }

    #[test]
    fn syslog_framer_splits_records_and_handles_split_delimiters() {
        let mut framer = SyslogFramer::new();
        assert_eq!(framer.feed(b"first\n\0sec"), vec!["first"]);
        // The delimiter is split across chunks.
        assert_eq!(framer.feed(b"ond\n"), Vec::<String>::new());
        assert_eq!(framer.feed(b"\0third\n\0"), vec!["second", "third"]);
        assert_eq!(framer.feed(b""), Vec::<String>::new());
    }

    #[test]
    fn syslog_framer_caps_overlong_records_and_keeps_the_next_one() {
        let mut framer = SyslogFramer::new();
        let overlong = format!("{}\n\0next\n\0", "x".repeat(20_000));
        let records = framer.feed(overlong.as_bytes());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].len(), LOG_SOURCE_MAX_LINE_BYTES);
        assert!(records[0].bytes().all(|byte| byte == b'x'));
        assert_eq!(records[1], "next");
    }

    #[test]
    fn syslog_framer_replaces_invalid_utf8() {
        let mut framer = SyslogFramer::new();
        let records = framer.feed(b"bad \xff bytes\n\0");
        assert_eq!(records, vec!["bad \u{fffd} bytes"]);
    }

    #[test]
    fn rtp_marker_tracker_flushes_in_order_and_handles_reordering() {
        let mut tracker = RtpMarkerTracker::default();
        // Normal in-order 2-packet frame: only packet 2 (marker=true) flushes.
        assert!(!tracker.push(10, false));
        assert!(tracker.push(11, true));

        // Out-of-order: marker packet 13 arrives before 12, so neither flushes
        // until 12 fills the gap and drains 12..=13 ending on marker=true.
        assert!(!tracker.push(13, true));
        assert!(tracker.push(12, false));

        // Out-of-order across frame boundary: 15 (marker=true) and 16 (next
        // frame, marker=false) arrive before 14; draining ends on 16 (false)
        // so partial frame 16 is not prematurely flushed.
        assert!(!tracker.push(15, true));
        assert!(!tracker.push(16, false));
        assert!(!tracker.push(14, false));
        assert!(tracker.push(17, true));
    }
}
