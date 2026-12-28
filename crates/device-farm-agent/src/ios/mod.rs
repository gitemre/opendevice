//! iOS device backend for the remote farm.
//!
//! The transport is the pure-Rust [`idevice`](https://crates.io/crates/idevice)
//! crate, as decided in the transport spike. One
//! [`IosBackend`] per USB-connected iPhone/iPad implements
//! [`DeviceBackend`](crate::DeviceBackend) over an [`IosTransport`], with a
//! mock transport for hardware-free tests.
//!
//! # Prerequisites
//!
//! - iPhone/iPad connected over USB, unlocked, trusted by this host, with
//!   Developer Mode enabled (Settings > Privacy & Security > Developer Mode).
//! - A usbmuxd endpoint. macOS ships it; Windows gets it from Apple Devices or
//!   iTunes (Apple Mobile Device Support, TCP `127.0.0.1:27015`); Linux needs
//!   the `usbmuxd` package plus its udev rules.
//! - iOS 27+ capture needs a compatible Developer Disk Image on the device.
//!   OpenDevice prepares it automatically if the display service is absent.
//!
//! Set `USBMUXD_SOCKET_ADDRESS` (or `--ios-usbmuxd` / `LDF_USBMUXD_ADDR`) when
//! usbmuxd is not at the platform default location.
//!
//! # What this implements
//!
//! Discovery and descriptors, `StreamInfo`, syslog forwarding through the
//! bounded log pipeline, battery telemetry, app launch/terminate commands,
//! HID input (touch gestures, hardware keys, text), and screen capture. One
//! CoreDevice display media stream per session is shared by the HEVC → H.264
//! video pipeline ([`video`]) and HID input (the device drops HID events
//! without an active stream). `KeyframeReq` forces an encoder IDR and asks
//! the device for a fresh IRAP.
//!
//! iOS 15-26 devices have no CoreDevice developer services and are served by
//! the signed DeviceKit runner instead ([`legacy`]): go-ios signs, installs,
//! and launches the runner, and its JSON-RPC/HTTP endpoints provide input,
//! app commands, and the H.264 screen stream (with an MJPEG fallback). The
//! backend is selected per device by [`select_ios_path`].

mod backend;
mod input;
mod legacy;
mod transport;
mod video;

pub use backend::{
    CORE_DEVICE_MIN_MAJOR, IOS_CAPABILITIES, IosBackend, IosBackendRoute, IosConfig, IosPath,
    descriptor_for, discover, discover_from, discover_from_with_legacy, discover_with_legacy,
    parse_ios_major, route_ios_devices, select_ios_path,
};
pub use input::{
    GESTURE_TIMEOUT, IosInput, KEY_LEFT_SHIFT, MAX_IGNORED_POINTERS, MIN_CONTACT, ascii_to_hid,
    normalized_to_hid, normalized_to_hid_in, text_key_events,
};
pub use legacy::{
    DEFAULT_BUNDLE_ID, DEFAULT_HOST_PORT, GoIosRunnerHost, GoiosCommand, LEGACY_MIN_MAJOR,
    LegacyAsset, LegacyAssetIssue, LegacyAvailability, LegacyConfig, LegacyConfigError,
    LegacyIosBackend, MockRunnerHost, ProfileInfo, RUNNER_READY_POLL, RUNNER_READY_TIMEOUT,
    RUNNER_RPC_TIMEOUT, RunnerButton, RunnerClient, RunnerHost, RunnerHostCall, RunnerRpc,
    SecretString, assign_legacy_port, legacy_availability, parse_profile, port_available,
    read_secret_file, reserve_free_port,
};
pub use transport::{
    DdiStatus, HidRequest, IOS_OPERATION_TIMEOUT, IosApp, IosBattery, IosButton, IosCall,
    IosDeviceEntry, IosDeviceInfo, IosDeviceSource, IosDisplay, IosHidSession, IosTransport,
    MockDisplay, MockTransport, TransportFuture, UsbmuxdSource, UsbmuxdTransport,
    parse_primary_display_size, parse_usbmuxd_addr, plist_number, process_belongs_to_app,
    usbmuxd_unavailable,
};
pub use video::{
    ACCESS_UNIT_QUEUE_CAPACITY, AccessUnitSplitter, DEFAULT_BITRATE_BPS, GeometryMatch, HEVC_CODEC,
    HevcPassthrough, I420Frame, INTRA_PERIOD_FRAMES, IosVideo, IosVideoEncoder, IrapDropper,
    MAX_ENCODE_HEIGHT, MAX_ENCODE_WIDTH, MAX_PENDING_BYTES, PASSTHROUGH_ENV, TARGET_FPS,
    VIDEO_QUEUE_CAPACITY, VideoPipeline, VideoQueue, VideoStats, classify_geometry, frame_interval,
    h264_nal_type, hevc_au_is_irap, hevc_nal_type, hevc_passthrough, hevc_passthrough_enabled,
    is_h264_keyframe, scale_plan, should_encode, split_annexb_units, stream_codec,
    strip_start_code,
};
