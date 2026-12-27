//! Legacy iOS backend (iOS 15-26): signed DeviceKit/XCUITest runner.
//!
//! Devices older than iOS 27 have no CoreDevice developer services, so the
//! screen, input, and app commands come from a signed XCTest runner
//! (DeviceKit) that go-ios signs, installs, launches, and forwards to a local
//! HTTP port. This module owns:
//!
//! - [`LegacyConfig`]: helper/runner/signing-asset paths with strict
//!   validation, redacted `Debug`, and a zeroized p12 password.
//! - [`RunnerHost`]: the go-ios process manager ([`GoIosRunnerHost`]) and a
//!   recording mock for tests.
//! - [`RunnerClient`]: the DeviceKit JSON-RPC client, the H.264 stream reader
//!   (bounded [`NalSplitter`]), and the MJPEG fallback normalized to H.264
//!   through [`IosVideoEncoder`].
//! - [`LegacyIosBackend`]: [`DeviceBackend`] implementation wiring the runner
//!   into a session (video, input, app commands, logs, telemetry).
//!
//! Prerequisites (operator-provided): a `go-ios` binary, a DeviceKit runner
//! `.app`, and for signing a development `.p12` plus provisioning profile.
//! The CLI flags are documented by `--help`; the hardware matrix remains
//! partially unverified.

use std::{
    collections::VecDeque,
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use device_farm_protocol::{
    Frame, StreamInfo,
    frame::{MAX_TEXT_INPUT_BYTES, VideoNal, is_valid_bundle_id},
    types::{AppAction, InputKind, Key},
};
use device_log_util::{NalSplitter, NalUnit, sanitize_log_line};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use zeroize::Zeroize;

use crate::{
    AgentError, DeviceBackend, DeviceDescriptor, DeviceSession,
    ios::{
        backend::{descriptor_for, forward_logs, poll_telemetry, send_log, warn},
        transport::{IosDeviceInfo, IosTransport},
        video::{
            DEFAULT_BITRATE_BPS, I420Frame, IosVideoEncoder, VIDEO_QUEUE_CAPACITY, VideoQueue,
            frame_interval, should_encode,
        },
    },
};

/// Default go-ios port forward for the DeviceKit HTTP server.
pub const DEFAULT_HOST_PORT: u16 = 12004;
/// Default logical screen size (points) of legacy iPhones.
pub const DEFAULT_SCREEN: (u32, u32) = (390, 844);
/// Largest accepted side of the logical screen size.
pub const MAX_SCREEN_SIDE: u32 = 8192;
/// Default DeviceKit runner bundle id.
pub const DEFAULT_BUNDLE_ID: &str = "com.deviceboxhq.goios.devicekit.runner";
/// Oldest iOS release served by the legacy runner.
pub const LEGACY_MIN_MAJOR: u16 = 15;
/// How long the runner has to answer `/health` after go-ios starts it.
pub const RUNNER_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Poll interval for `/health` while waiting for the runner.
pub const RUNNER_READY_POLL: Duration = Duration::from_millis(250);
/// Upper bound for one runner RPC round trip.
pub const RUNNER_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for one go-ios helper invocation (sign/install).
const GOIOS_HELPER_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound for HTTP response headers from the runner.
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
/// Bound for one JSON-RPC response body.
const MAX_RPC_RESPONSE_BYTES: usize = 1024 * 1024;
/// Bound for buffered stream bytes before the reader resynchronizes.
const MAX_STREAM_BUFFER_BYTES: usize = 8 * 1024 * 1024;
/// Bound for one MJPEG frame (a full-resolution JPEG screenshot).
pub const MAX_MJPEG_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Lowest FPS the MJPEG fallback is encoded at; the H.264 path is untouched.
const MJPEG_FPS: u32 = 10;
/// H.264 stream query: native scale, capped at the 4 Mbps browser contract.
const H264_STREAM_PATH: &str = "/h264?fps=30&bitrate=4000000&quality=60&scale=50";
/// MJPEG multipart boundary used by go-ios's screenshot stream.
const MJPEG_BOUNDARY: &str = "--BoundaryString";
/// A gesture that never saw Up is abandoned after this long.
const GESTURE_TIMEOUT: Duration = Duration::from_secs(5);
/// Movement below this many screen points is a tap, not a drag.
const TAP_SLOP_PX: u32 = 8;
/// A stationary press held at least this long is a long press.
const LONG_PRESS_THRESHOLD: Duration = Duration::from_millis(500);
/// Replayed duration of a drag and of the back edge swipe.
const SWIPE_DURATION_SECS: f64 = 0.12;
/// Back navigation uses an iOS-style left-edge swipe.
const BACK_SWIPE_DURATION_SECS: f64 = 0.25;
/// Upper bound on tracked ignored secondary pointers.
const MAX_IGNORED_POINTERS: usize = 5;

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

/// A password that never appears in logs and is zeroized on drop.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a secret value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrows the secret for the one call that needs it (never log this).
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// True for an explicitly empty secret.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(***)")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

// ---------------------------------------------------------------------------
// Configuration and signing-asset validation
// ---------------------------------------------------------------------------

/// One asset that legacy-mode validation inspects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyAsset {
    Goios,
    RunnerApp,
    P12,
    Profile,
    Password,
    HostPort,
    BundleId,
    ScreenSize,
}

impl LegacyAsset {
    fn label(self) -> &'static str {
        match self {
            Self::Goios => "go-ios helper",
            Self::RunnerApp => "DeviceKit runner",
            Self::P12 => "signing certificate",
            Self::Profile => "provisioning profile",
            Self::Password => "p12 password file",
            Self::HostPort => "runner host port",
            Self::BundleId => "runner bundle id",
            Self::ScreenSize => "screen size",
        }
    }
}

/// One actionable validation problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAssetIssue {
    pub asset: LegacyAsset,
    pub message: String,
}

/// Every validation problem of one [`LegacyConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyConfigError {
    issues: Vec<LegacyAssetIssue>,
}

impl LegacyConfigError {
    fn new(issues: Vec<LegacyAssetIssue>) -> Self {
        Self { issues }
    }

    /// The individual problems.
    pub fn issues(&self) -> &[LegacyAssetIssue] {
        &self.issues
    }
}

impl fmt::Display for LegacyConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, issue) in self.issues.iter().enumerate() {
            if index > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{}: {}", issue.asset.label(), issue.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for LegacyConfigError {}

/// Parsed provisioning-profile metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    pub name: Option<String>,
    pub uuid: Option<String>,
    pub expires_at: Option<SystemTime>,
}

impl ProfileInfo {
    /// True when the profile has an expiry date that is already in the past.
    pub fn is_expired(&self, now: SystemTime) -> bool {
        self.expires_at.is_some_and(|expires| expires <= now)
    }
}

/// Validated legacy configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyAssets {
    /// Metadata of the provisioning profile, when signing assets are set.
    pub profile: Option<ProfileInfo>,
}

/// Legacy iOS runner configuration, loaded from CLI flags/environment.
#[derive(Clone)]
pub struct LegacyConfig {
    /// Path to the go-ios binary.
    pub goios: PathBuf,
    /// Path to the DeviceKit runner `.app` (signed or to be signed).
    pub runner_app: PathBuf,
    /// Signing certificate (`.p12`), operator-provided.
    pub p12: Option<PathBuf>,
    /// Provisioning profile, operator-provided.
    pub profile: Option<PathBuf>,
    /// Password of the `.p12`; never logged, zeroized on drop.
    pub p12_password: Option<SecretString>,
    /// Local port go-ios forwards the DeviceKit HTTP server to.
    pub host_port: u16,
    /// DeviceKit runner bundle id.
    pub bundle_id: String,
    /// Optional go-ios MJPEG screenshot-stream port for the screen fallback.
    pub mjpeg_port: Option<u16>,
    /// Logical screen size in points, used for `StreamInfo` and input
    /// mapping. DeviceKit works in points, not the CoreDevice pixel size.
    pub screen: (u32, u32),
}

impl LegacyConfig {
    /// Builds a config with defaults (`host_port` 12004, DeviceKit bundle id,
    /// 390x844 logical screen).
    pub fn new(goios: impl Into<PathBuf>, runner_app: impl Into<PathBuf>) -> Self {
        Self {
            goios: goios.into(),
            runner_app: runner_app.into(),
            p12: None,
            profile: None,
            p12_password: None,
            host_port: DEFAULT_HOST_PORT,
            bundle_id: DEFAULT_BUNDLE_ID.to_string(),
            mjpeg_port: None,
            screen: DEFAULT_SCREEN,
        }
    }

    /// True when both signing assets are configured.
    pub fn has_signing_assets(&self) -> bool {
        self.p12.is_some() && self.profile.is_some()
    }

    /// Where `go-ios sign app` writes the signed runner for `udid`.
    ///
    /// The device is part of the bundle name so concurrent legacy sessions
    /// (each with its own runner port) never race on one signed output.
    pub fn signed_runner_path(&self, udid: &str) -> PathBuf {
        let name = self
            .runner_app
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "runner".to_string());
        self.runner_app
            .with_file_name(format!("{name}-signed-{}.app", safe_file_token(udid)))
    }

    /// The app to install for `udid`: the signed copy when signing is
    /// configured.
    pub fn install_path(&self, udid: &str) -> PathBuf {
        if self.has_signing_assets() {
            self.signed_runner_path(udid)
        } else {
            self.runner_app.clone()
        }
    }

    /// Validates every asset: existence, executable bit, secret-file
    /// permissions, profile expiry, and the p12/profile pairing.
    pub fn validate(&self) -> Result<LegacyAssets, LegacyConfigError> {
        let mut issues = Vec::new();

        if let Some(metadata) = validate_regular_file(&self.goios, LegacyAsset::Goios, &mut issues)
            && !is_executable(&metadata)
        {
            issues.push(LegacyAssetIssue {
                asset: LegacyAsset::Goios,
                message: format!(
                    "{} is not executable; run `chmod +x {}`",
                    self.goios.display(),
                    self.goios.display()
                ),
            });
        }

        if self.runner_app.as_os_str().is_empty() {
            issues.push(LegacyAssetIssue {
                asset: LegacyAsset::RunnerApp,
                message: "no runner app path is configured; pass --ios-runner <DeviceKit.app>"
                    .to_string(),
            });
        } else if std::fs::metadata(&self.runner_app).is_err() {
            issues.push(LegacyAssetIssue {
                asset: LegacyAsset::RunnerApp,
                message: format!(
                    "{} is missing; download DeviceKit with `go-ios ui download devicekit` or build it",
                    self.runner_app.display()
                ),
            });
        }

        if self.host_port == 0 {
            issues.push(LegacyAssetIssue {
                asset: LegacyAsset::HostPort,
                message:
                    "host port 0 is not a usable runner endpoint; pick a free port (default 12004)"
                        .to_string(),
            });
        }

        if !is_valid_bundle_id(&self.bundle_id) {
            issues.push(LegacyAssetIssue {
                asset: LegacyAsset::BundleId,
                message: format!("{:?} is not a valid bundle id", self.bundle_id),
            });
        }

        if self.screen.0 == 0
            || self.screen.1 == 0
            || self.screen.0 > MAX_SCREEN_SIDE
            || self.screen.1 > MAX_SCREEN_SIDE
        {
            issues.push(LegacyAssetIssue {
                asset: LegacyAsset::ScreenSize,
                message: format!(
                    "screen size {}x{} is invalid; each side must be 1..={MAX_SCREEN_SIDE} (for example 390x844)",
                    self.screen.0, self.screen.1
                ),
            });
        }

        let mut profile_info = None;
        match (&self.p12, &self.profile) {
            (Some(p12), Some(profile)) => {
                validate_regular_file(p12, LegacyAsset::P12, &mut issues);
                validate_secret_permissions(p12, LegacyAsset::P12, &mut issues);
                if validate_regular_file(profile, LegacyAsset::Profile, &mut issues).is_some() {
                    validate_secret_permissions(profile, LegacyAsset::Profile, &mut issues);
                    match std::fs::read(profile) {
                        Ok(bytes) => match parse_profile(&bytes) {
                            Some(info) => {
                                if info.is_expired(SystemTime::now()) {
                                    issues.push(LegacyAssetIssue {
                                        asset: LegacyAsset::Profile,
                                        message: format!(
                                            "{} is expired (ExpirationDate {}); re-sign the runner with a fresh profile from the developer portal",
                                            profile.display(),
                                            info.expires_at
                                                .map(format_system_time)
                                                .unwrap_or_else(|| "unknown".to_string())
                                        ),
                                    });
                                }
                                profile_info = Some(info);
                            }
                            None => issues.push(LegacyAssetIssue {
                                asset: LegacyAsset::Profile,
                                message: format!(
                                    "{} is not a readable provisioning profile (no embedded plist); re-download it from the developer portal",
                                    profile.display()
                                ),
                            }),
                        },
                        Err(error) => issues.push(LegacyAssetIssue {
                            asset: LegacyAsset::Profile,
                            message: format!("{} is unreadable: {error}", profile.display()),
                        }),
                    }
                }
            }
            (Some(_), None) => issues.push(LegacyAssetIssue {
                asset: LegacyAsset::Profile,
                message:
                    "--ios-p12 and --ios-profile must be provided together (signing needs both)"
                        .to_string(),
            }),
            (None, Some(_)) => issues.push(LegacyAssetIssue {
                asset: LegacyAsset::P12,
                message:
                    "--ios-p12 and --ios-profile must be provided together (signing needs both)"
                        .to_string(),
            }),
            (None, None) => {}
        }

        if issues.is_empty() {
            Ok(LegacyAssets {
                profile: profile_info,
            })
        } else {
            Err(LegacyConfigError::new(issues))
        }
    }
}

impl fmt::Debug for LegacyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LegacyConfig")
            .field("goios", &self.goios)
            .field("runner_app", &self.runner_app)
            .field("p12", &self.p12)
            .field("profile", &self.profile)
            .field("p12_password", &self.p12_password)
            .field("host_port", &self.host_port)
            .field("bundle_id", &self.bundle_id)
            .field("mjpeg_port", &self.mjpeg_port)
            .field("screen", &self.screen)
            .finish()
    }
}

fn validate_regular_file(
    path: &Path,
    asset: LegacyAsset,
    issues: &mut Vec<LegacyAssetIssue>,
) -> Option<std::fs::Metadata> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) => {
            issues.push(LegacyAssetIssue {
                asset,
                message: format!("{} is not a regular file", path.display()),
            });
            None
        }
        Err(error) => {
            issues.push(LegacyAssetIssue {
                asset,
                message: format!("{} is missing or unreadable: {error}", path.display()),
            });
            None
        }
    }
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn validate_secret_permissions(
    path: &Path,
    asset: LegacyAsset,
    issues: &mut Vec<LegacyAssetIssue>,
) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        issues.push(LegacyAssetIssue {
            asset,
            message: format!(
                "{} is accessible by group/other (mode {mode:04o}); restrict it with `chmod 600 {}`",
                path.display(),
                path.display()
            ),
        });
    }
}

#[cfg(not(unix))]
fn validate_secret_permissions(
    _path: &Path,
    _asset: LegacyAsset,
    _issues: &mut Vec<LegacyAssetIssue>,
) {
}

/// Extracts the plist embedded in a CMS-wrapped `.mobileprovision`.
///
/// Returns None when no plist could be found or parsed.
pub fn parse_profile(bytes: &[u8]) -> Option<ProfileInfo> {
    let start = bytes.windows(5).position(|window| window == b"<?xml")?;
    let tail = &bytes[start..];
    let end = tail.windows(7).position(|window| window == b"</plist")?;
    let close = tail[end..].iter().position(|byte| *byte == b'>')?;
    let document = &tail[..end + close + 1];
    let value: plist::Value = plist::from_bytes(document).ok()?;
    let dict = value.as_dictionary()?;
    Some(ProfileInfo {
        name: dict
            .get("Name")
            .and_then(plist::Value::as_string)
            .map(str::to_string),
        uuid: dict
            .get("UUID")
            .and_then(plist::Value::as_string)
            .map(str::to_string),
        expires_at: dict
            .get("ExpirationDate")
            .and_then(plist::Value::as_date)
            .map(SystemTime::from),
    })
}

fn format_system_time(time: SystemTime) -> String {
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format!("{seconds}s since the Unix epoch")
}

/// File-name-safe rendering of a UDID (or any device token).
fn safe_file_token(value: &str) -> String {
    let token: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if token.is_empty() {
        "device".to_string()
    } else {
        token
    }
}

/// First offset of `needle` in `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// First CRLF starting at `from`.
fn find_crlf(data: &[u8], from: usize) -> Option<usize> {
    if from >= data.len() {
        return None;
    }
    data[from..]
        .windows(2)
        .position(|window| window == b"\r\n")
        .map(|position| from + position)
}

/// Availability of the legacy path, with actionable diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAvailability {
    pub available: bool,
    pub issues: Vec<String>,
}

/// Validates the legacy assets (or explains what is missing).
pub fn legacy_availability(config: Option<&LegacyConfig>) -> LegacyAvailability {
    match config {
        None => LegacyAvailability {
            available: false,
            issues: vec![
                "the legacy iOS runner is not configured: pass --ios-runner <DeviceKit.app> and --ios-goios <go-ios> (add --ios-p12/--ios-profile to sign it, or install a pre-signed runner)"
                    .to_string(),
            ],
        },
        Some(config) => match config.validate() {
            Ok(_) => LegacyAvailability {
                available: true,
                issues: Vec::new(),
            },
            Err(error) => LegacyAvailability {
                available: false,
                issues: error
                    .issues()
                    .iter()
                    .map(|issue| format!("{}: {}", issue.asset.label(), issue.message))
                    .collect(),
            },
        },
    }
}

// ---------------------------------------------------------------------------
// Runner host: go-ios process management
// ---------------------------------------------------------------------------

/// True when `127.0.0.1:port` can be bound right now.
pub fn port_available(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Reserves an ephemeral loopback port and returns it.
///
/// The listener is dropped immediately, so the caller must re-check (and
/// treat a bind failure as fatal) just before the runner starts.
pub fn reserve_free_port() -> Result<u16, AgentError> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|error| {
        AgentError::Internal(format!("failed to reserve a runner host port: {error}"))
    })?;
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|error| AgentError::Internal(format!("failed to read a reserved port: {error}")))
}

/// Picks the runner host port for one legacy backend.
///
/// The first backend keeps `preferred` when it is free (an occupied port is a
/// clear error, never a silent talk to another process). Every later backend
/// gets a fresh ephemeral port, so two legacy iPhones can never share a
/// forward and misroute input, apps, or video.
pub fn assign_legacy_port(used: &mut Vec<u16>, preferred: u16) -> Result<u16, AgentError> {
    if used.is_empty() {
        if port_available(preferred) {
            used.push(preferred);
            return Ok(preferred);
        }
        return Err(AgentError::Internal(format!(
            "runner host port {preferred} on 127.0.0.1 is already in use; free it or pass --ios-host-port <free port>"
        )));
    }
    for _ in 0..16 {
        let port = reserve_free_port()?;
        if !used.contains(&port) {
            used.push(port);
            return Ok(port);
        }
    }
    Err(AgentError::Internal(
        "failed to find a free runner host port".to_string(),
    ))
}

/// Reads a secret (the p12 password) from `path`.
///
/// Rejects group/world-readable files like the p12/profile themselves and
/// zeroizes the intermediate contents buffer.
pub fn read_secret_file(path: &Path) -> Result<SecretString, LegacyConfigError> {
    let mut issues = Vec::new();
    validate_secret_permissions(path, LegacyAsset::Password, &mut issues);
    if !issues.is_empty() {
        return Err(LegacyConfigError::new(issues));
    }
    let mut contents = std::fs::read_to_string(path).map_err(|error| {
        LegacyConfigError::new(vec![LegacyAssetIssue {
            asset: LegacyAsset::Password,
            message: format!("{} is unreadable: {error}", path.display()),
        }])
    })?;
    let secret = SecretString::new(contents.trim_end_matches(['\r', '\n']).to_string());
    contents.zeroize();
    Ok(secret)
}

/// Boxed future returned by [`RunnerHost`] methods.
pub type RunnerFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, AgentError>> + Send + 'a>>;

/// Manages the signed runner on the device: sign/install/launch and stop.
///
/// Readiness is separate ([`RunnerClient::wait_ready`]) because it is an HTTP
/// concern, not a process concern.
pub trait RunnerHost: Send + Sync {
    /// Signs (when signing assets are configured), installs, and launches
    /// the DeviceKit runner for `udid`.
    fn start<'a>(&'a self, udid: &'a str) -> RunnerFuture<'a, ()>;
    /// Stops the runner and its port forward. Idempotent.
    fn stop(&self) -> RunnerFuture<'_, ()>;
}

/// One go-ios invocation, kept as an argv array (never a shell string).
///
/// `args` may contain the p12 password, so the manual `Debug` redacts it and
/// `Drop` zeroizes it; there is deliberately no `Clone`.
pub struct GoiosCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl fmt::Debug for GoiosCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoiosCommand")
            .field("program", &self.program)
            .field("args", &self.redacted_args())
            .finish()
    }
}

impl GoiosCommand {
    /// The argv with any p12 password replaced by `***`.
    pub fn redacted_args(&self) -> Vec<String> {
        let mut redacted = Vec::with_capacity(self.args.len());
        let mut hide_next = false;
        for arg in &self.args {
            if hide_next {
                redacted.push("***".to_string());
                hide_next = false;
            } else if arg == "--p12password" {
                redacted.push(arg.clone());
                hide_next = true;
            } else if let Some((flag, _)) = arg.split_once('=')
                && flag == "--p12password"
            {
                redacted.push(format!("{flag}=***"));
            } else {
                redacted.push(arg.clone());
            }
        }
        redacted
    }

    /// One-line display of the redacted command.
    pub fn redacted_display(&self) -> String {
        format!(
            "{} {}",
            self.program.display(),
            self.redacted_args().join(" ")
        )
    }
}

impl Drop for GoiosCommand {
    fn drop(&mut self) {
        // The argv may hold the p12 password: wipe it when the plan dies.
        for arg in &mut self.args {
            arg.zeroize();
        }
    }
}

/// Runs go-ios over argv arrays to serve one legacy device.
pub struct GoIosRunnerHost {
    config: LegacyConfig,
    child: tokio::sync::Mutex<Option<RunnerChild>>,
}

struct RunnerChild {
    child: tokio::process::Child,
    log_path: PathBuf,
}

impl GoIosRunnerHost {
    pub fn new(config: LegacyConfig) -> Self {
        Self {
            config,
            child: tokio::sync::Mutex::new(None),
        }
    }

    /// Base URL of the forwarded runner.
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.config.host_port)
    }

    /// The exact go-ios invocations for one device: optional sign, install,
    /// then the blocking `ui run devicekit` that owns the port forward.
    pub fn command_plan(&self, udid: &str, log_path: &Path) -> Vec<GoiosCommand> {
        let mut plan = Vec::new();
        if let (Some(p12), Some(profile)) = (&self.config.p12, &self.config.profile) {
            let mut args = vec![
                "sign".to_string(),
                "app".to_string(),
                "--path".to_string(),
                self.config.runner_app.display().to_string(),
                "--output".to_string(),
                self.config.signed_runner_path(udid).display().to_string(),
                "--p12file".to_string(),
                p12.display().to_string(),
                "--profile".to_string(),
                profile.display().to_string(),
                "--bundleid".to_string(),
                self.config.bundle_id.clone(),
            ];
            if let Some(password) = &self.config.p12_password
                && !password.is_empty()
            {
                args.push("--p12password".to_string());
                args.push(password.expose().to_string());
            }
            plan.push(GoiosCommand {
                program: self.config.goios.clone(),
                args,
            });
        }
        plan.push(GoiosCommand {
            program: self.config.goios.clone(),
            args: vec![
                "install".to_string(),
                "--udid".to_string(),
                udid.to_string(),
                "--path".to_string(),
                self.config.install_path(udid).display().to_string(),
            ],
        });
        plan.push(GoiosCommand {
            program: self.config.goios.clone(),
            args: vec![
                "ui".to_string(),
                "run".to_string(),
                "devicekit".to_string(),
                "--udid".to_string(),
                udid.to_string(),
                "--host-port".to_string(),
                self.config.host_port.to_string(),
                "--log-output".to_string(),
                log_path.display().to_string(),
                "--bundleid".to_string(),
                self.config.bundle_id.clone(),
            ],
        });
        plan
    }

    fn log_path(&self) -> PathBuf {
        std::env::temp_dir().join(format!(
            "device-farm-ios-runner-{}-{}.log",
            std::process::id(),
            self.config.host_port
        ))
    }
}

impl RunnerHost for GoIosRunnerHost {
    fn start<'a>(&'a self, udid: &'a str) -> RunnerFuture<'a, ()> {
        Box::pin(async move {
            let mut slot = self.child.lock().await;
            if slot.is_some() {
                return Ok(());
            }
            if !port_available(self.config.host_port) {
                return Err(AgentError::Internal(format!(
                    "runner host port {} on 127.0.0.1 is already in use; free it or pass --ios-host-port <free port>",
                    self.config.host_port
                )));
            }
            let log_path = self.log_path();
            let plan = self.command_plan(udid, &log_path);
            let (run, helpers) = plan.split_last().expect("the plan is never empty");
            for helper in helpers {
                run_helper(helper, self.config.p12_password.as_ref()).await?;
            }
            let mut command = Command::new(&run.program);
            command
                .args(&run.args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let child = command.spawn().map_err(|error| {
                AgentError::Internal(format!(
                    "failed to start go-ios ({}): {error}",
                    run.redacted_display()
                ))
            })?;
            *slot = Some(RunnerChild { child, log_path });
            Ok(())
        })
    }

    fn stop(&self) -> RunnerFuture<'_, ()> {
        Box::pin(async move {
            let taken = self.child.lock().await.take();
            if let Some(RunnerChild {
                mut child,
                log_path,
            }) = taken
            {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
                let _ = tokio::fs::remove_file(&log_path).await;
            }
            Ok(())
        })
    }
}

async fn run_helper(
    command: &GoiosCommand,
    password: Option<&SecretString>,
) -> Result<(), AgentError> {
    let mut process = Command::new(&command.program);
    process
        .args(&command.args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(GOIOS_HELPER_TIMEOUT, process.output())
        .await
        .map_err(|_| {
            AgentError::Internal(format!(
                "{} timed out after {GOIOS_HELPER_TIMEOUT:?}",
                command.redacted_display()
            ))
        })?
        .map_err(|error| {
            AgentError::Internal(format!(
                "failed to run {}: {error}",
                command.redacted_display()
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = redact_secret(&stderr, password.map(SecretString::expose));
        let stderr = sanitize_log_line(&stderr).unwrap_or_default();
        return Err(AgentError::Internal(format!(
            "{} failed with {}: {stderr}",
            command.redacted_display(),
            output.status
        )));
    }
    Ok(())
}

/// Replaces every occurrence of `secret` in `text` (defense in depth: tools
/// sometimes echo their argv).
fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(secret) if !secret.is_empty() => text.replace(secret, "***"),
        _ => text.to_string(),
    }
}

/// One call observed by [`MockRunnerHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerHostCall {
    Started(String),
    Stopped,
}

#[derive(Debug, Default)]
struct MockRunnerState {
    start_error: Option<String>,
    stop_error: Option<String>,
    calls: Vec<RunnerHostCall>,
}

/// Recording [`RunnerHost`] for tests.
#[derive(Debug, Clone, Default)]
pub struct MockRunnerHost {
    state: Arc<Mutex<MockRunnerState>>,
}

impl MockRunnerHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes [`RunnerHost::start`] fail with `message`.
    pub fn with_start_error(self, message: impl Into<String>) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .start_error = Some(message.into());
        self
    }

    /// Makes [`RunnerHost::stop`] fail with `message`.
    pub fn with_stop_error(self, message: impl Into<String>) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stop_error = Some(message.into());
        self
    }

    /// Every start/stop call, in order.
    pub fn calls(&self) -> Vec<RunnerHostCall> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .calls
            .clone()
    }
}

impl RunnerHost for MockRunnerHost {
    fn start<'a>(&'a self, udid: &'a str) -> RunnerFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(RunnerHostCall::Started(udid.to_string()));
            match &state.start_error {
                Some(message) => Err(AgentError::Internal(message.clone())),
                None => Ok(()),
            }
        })
    }

    fn stop(&self) -> RunnerFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(RunnerHostCall::Stopped);
            match &state.stop_error {
                Some(message) => Err(AgentError::Internal(message.clone())),
                None => Ok(()),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Runner RPC client (DeviceKit JSON-RPC over HTTP)
// ---------------------------------------------------------------------------

/// Hardware buttons DeviceKit exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerButton {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
}

impl RunnerButton {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Lock => "lock",
            Self::VolumeUp => "volumeUp",
            Self::VolumeDown => "volumeDown",
        }
    }
}

/// One DeviceKit JSON-RPC call with its exact parameter shape.
#[derive(Debug, Clone, PartialEq)]
pub enum RunnerRpc {
    Tap {
        x: u32,
        y: u32,
    },
    Swipe {
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration: f64,
    },
    LongPress {
        x: u32,
        y: u32,
        duration: f64,
    },
    Button {
        button: RunnerButton,
    },
    Text {
        text: String,
    },
    AppLaunch {
        bundle_id: String,
    },
    AppTerminate {
        bundle_id: String,
    },
}

impl RunnerRpc {
    pub fn tap(x: u32, y: u32) -> Self {
        Self::Tap { x, y }
    }

    pub fn swipe(x1: u32, y1: u32, x2: u32, y2: u32, duration: f64) -> Self {
        Self::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration,
        }
    }

    pub fn long_press(x: u32, y: u32, duration: f64) -> Self {
        Self::LongPress { x, y, duration }
    }

    pub fn button(button: RunnerButton) -> Self {
        Self::Button { button }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn app_launch(bundle_id: impl Into<String>) -> Self {
        Self::AppLaunch {
            bundle_id: bundle_id.into(),
        }
    }

    pub fn app_terminate(bundle_id: impl Into<String>) -> Self {
        Self::AppTerminate {
            bundle_id: bundle_id.into(),
        }
    }

    /// JSON-RPC method name.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Tap { .. } => "device.io.tap",
            Self::Swipe { .. } => "device.io.swipe",
            Self::LongPress { .. } => "device.io.longpress",
            Self::Button { .. } => "device.io.button",
            Self::Text { .. } => "device.io.text",
            Self::AppLaunch { .. } => "device.apps.launch",
            Self::AppTerminate { .. } => "device.apps.terminate",
        }
    }

    /// JSON-RPC params object.
    pub fn params(&self) -> Value {
        match self {
            Self::Tap { x, y } => json!({ "x": x, "y": y }),
            Self::Swipe {
                x1,
                y1,
                x2,
                y2,
                duration,
            } => json!({ "x1": x1, "y1": y1, "x2": x2, "y2": y2, "duration": duration }),
            Self::LongPress { x, y, duration } => json!({ "x": x, "y": y, "duration": duration }),
            Self::Button { button } => json!({ "button": button.as_str() }),
            Self::Text { text } => json!({ "text": text }),
            Self::AppLaunch { bundle_id } | Self::AppTerminate { bundle_id } => {
                json!({ "bundleId": bundle_id })
            }
        }
    }
}

struct RunnerClientInner {
    port: u16,
    timeout: Duration,
    next_id: AtomicU64,
}

/// DeviceKit JSON-RPC HTTP client for one runner port.
#[derive(Clone)]
pub struct RunnerClient {
    inner: Arc<RunnerClientInner>,
}

impl RunnerClient {
    /// Client for the runner forwarded to `127.0.0.1:host_port`.
    pub fn new(host_port: u16) -> Self {
        Self {
            inner: Arc::new(RunnerClientInner {
                port: host_port,
                timeout: RUNNER_RPC_TIMEOUT,
                next_id: AtomicU64::new(0),
            }),
        }
    }

    /// Overrides the request timeout (tests use a short one).
    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self {
            inner: Arc::new(RunnerClientInner {
                port: self.inner.port,
                timeout,
                next_id: AtomicU64::new(0),
            }),
        }
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn endpoint(&self) -> String {
        format!("127.0.0.1:{}", self.inner.port)
    }

    /// Polls `/health` until it answers or `timeout` expires.
    pub async fn wait_ready(&self, timeout: Duration) -> Result<(), AgentError> {
        let started = Instant::now();
        loop {
            match self.health().await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if started.elapsed() >= timeout {
                        return Err(AgentError::Internal(format!(
                            "timed out after {timeout:?} waiting for the DeviceKit runner at {}: {error}",
                            self.endpoint()
                        )));
                    }
                }
            }
            tokio::time::sleep(RUNNER_READY_POLL).await;
        }
    }

    async fn health(&self) -> Result<(), AgentError> {
        let response = self.request("GET", "/health", None, 64 * 1024).await?;
        if response.status == 200 {
            Ok(())
        } else {
            Err(AgentError::Internal(format!(
                "health check returned HTTP {} {}",
                response.status, response.reason
            )))
        }
    }

    /// Sends one JSON-RPC call and returns its `result`.
    pub async fn call(&self, rpc: &RunnerRpc) -> Result<Value, AgentError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": rpc.method(),
            "params": rpc.params(),
        });
        let payload = serde_json::to_vec(&body).map_err(|error| {
            AgentError::Internal(format!("failed to encode runner RPC: {error}"))
        })?;
        let response = self
            .request("POST", "/rpc", Some(&payload), MAX_RPC_RESPONSE_BYTES)
            .await?;
        if response.status != 200 {
            return Err(AgentError::Internal(format!(
                "DeviceKit RPC `{}` failed: HTTP {} {}",
                rpc.method(),
                response.status,
                response.reason
            )));
        }
        let value: Value = serde_json::from_slice(&response.body).map_err(|error| {
            AgentError::Internal(format!(
                "invalid JSON-RPC response from DeviceKit for `{}`: {error}",
                rpc.method()
            ))
        })?;
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(AgentError::Internal(format!(
                "DeviceKit RPC `{}` failed: {message}",
                rpc.method()
            )));
        }
        value.get("result").cloned().ok_or_else(|| {
            AgentError::Internal(format!(
                "DeviceKit RPC `{}` returned no result",
                rpc.method()
            ))
        })
    }

    /// Opens the H.264 screen stream served by the runner.
    pub async fn open_h264_stream(&self) -> Result<RunnerVideoStream, AgentError> {
        let body = self.open_stream(H264_STREAM_PATH).await?;
        Ok(RunnerVideoStream::h264(body))
    }

    /// Opens the go-ios MJPEG screenshot stream (fallback, reduced FPS).
    pub async fn open_mjpeg_stream(
        &self,
        mjpeg_port: u16,
    ) -> Result<RunnerVideoStream, AgentError> {
        let body = self.open_stream_on(mjpeg_port, "/").await?;
        Ok(RunnerVideoStream::mjpeg(body))
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        max_body: usize,
    ) -> Result<HttpResponse, AgentError> {
        let exchange = async {
            let mut stream = TcpStream::connect(("127.0.0.1", self.inner.port))
                .await
                .map_err(|error| {
                    AgentError::Internal(format!(
                        "DeviceKit runner not reachable at {}: {error} (is the runner installed and running?)",
                        self.endpoint()
                    ))
                })?;
            write_request(&mut stream, &self.endpoint(), method, path, body).await?;
            read_response(&mut stream, max_body).await
        };
        tokio::time::timeout(self.inner.timeout, exchange)
            .await
            .map_err(|_| {
                AgentError::Internal(format!(
                    "DeviceKit request {method} {path} timed out after {:?}",
                    self.inner.timeout
                ))
            })?
    }

    async fn open_stream(&self, path: &str) -> Result<HttpBody, AgentError> {
        self.open_stream_on(self.inner.port, path).await
    }

    async fn open_stream_on(&self, port: u16, path: &str) -> Result<HttpBody, AgentError> {
        let exchange = async {
            let mut stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|error| {
                    AgentError::Internal(format!(
                        "stream endpoint 127.0.0.1:{port} is not reachable: {error}"
                    ))
                })?;
            write_request(&mut stream, &format!("127.0.0.1:{port}"), "GET", path, None).await?;
            let (head, leftover) = read_head(&mut stream).await?;
            if head.status != 200 {
                return Err(AgentError::Internal(format!(
                    "stream {path} returned HTTP {} {}",
                    head.status, head.reason
                )));
            }
            Ok(HttpBody::new(stream, leftover, &head))
        };
        tokio::time::timeout(self.inner.timeout, exchange)
            .await
            .map_err(|_| {
                AgentError::Internal(format!(
                    "opening stream {path} timed out after {:?}",
                    self.inner.timeout
                ))
            })?
    }
}

struct HttpResponse {
    status: u16,
    reason: String,
    body: Vec<u8>,
}

struct HttpResponseHead {
    status: u16,
    reason: String,
    content_length: Option<usize>,
    chunked: bool,
}

async fn write_request(
    stream: &mut TcpStream,
    host: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<(), AgentError> {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\n");
    if let Some(body) = body {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if let Some(body) = body {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

/// Reads the response head, returning it plus any body bytes already read.
async fn read_head(stream: &mut TcpStream) -> Result<(HttpResponseHead, Vec<u8>), AgentError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(AgentError::Internal(
                "the runner closed the connection before sending a response".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > MAX_HTTP_HEADER_BYTES {
            return Err(AgentError::Internal(
                "the runner response headers were too large".to_string(),
            ));
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(AgentError::Internal(format!(
            "the runner returned an invalid HTTP status line: {status_line:?}"
        )));
    }
    let status: u16 = parts
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| AgentError::Internal(format!("invalid HTTP status in {status_line:?}")))?;
    let reason = parts.next().unwrap_or("").to_string();
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }
    Ok((
        HttpResponseHead {
            status,
            reason,
            content_length,
            chunked,
        },
        buffer[header_end + 4..].to_vec(),
    ))
}

async fn read_response(
    stream: &mut TcpStream,
    max_body: usize,
) -> Result<HttpResponse, AgentError> {
    let (head, leftover) = read_head(stream).await?;
    let mut body = leftover;
    if head.chunked {
        let mut decoder = ChunkedDecoder::default();
        decoder.push(&body)?;
        let mut decoded = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            while let Some(piece) = decoder.next_chunk()? {
                decoded.extend_from_slice(&piece);
                if decoded.len() > max_body {
                    return Err(AgentError::Internal(format!(
                        "the runner response exceeded {max_body} bytes"
                    )));
                }
            }
            if decoder.is_finished() {
                break;
            }
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(AgentError::Internal(
                    "the runner closed the connection mid-chunked-body".to_string(),
                ));
            }
            decoder.push(&chunk[..read])?;
        }
        body = decoded;
    } else if let Some(length) = head.content_length {
        if body.len() > max_body {
            return Err(AgentError::Internal(format!(
                "the runner response exceeded {max_body} bytes"
            )));
        }
        while body.len() < length {
            let mut chunk = [0u8; 8192];
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(AgentError::Internal(
                    "the runner closed the connection before the body was complete".to_string(),
                ));
            }
            body.extend_from_slice(&chunk[..read]);
            if body.len() > max_body {
                return Err(AgentError::Internal(format!(
                    "the runner response exceeded {max_body} bytes"
                )));
            }
        }
        body.truncate(length);
    } else {
        let mut chunk = [0u8; 8192];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
            if body.len() > max_body {
                return Err(AgentError::Internal(format!(
                    "the runner response exceeded {max_body} bytes"
                )));
            }
        }
    }
    Ok(HttpResponse {
        status: head.status,
        reason: head.reason,
        body,
    })
}

/// Incremental decoder for HTTP/1.1 chunked transfer encoding.
#[derive(Debug, Default)]
struct ChunkedDecoder {
    buffer: Vec<u8>,
    finished: bool,
}

impl ChunkedDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<(), AgentError> {
        if self.buffer.len() + bytes.len() > MAX_STREAM_BUFFER_BYTES {
            return Err(AgentError::Internal(
                "the runner stream buffer grew past its bound".to_string(),
            ));
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn is_finished(&self) -> bool {
        self.finished
    }

    /// Next complete chunk, or None when more bytes are needed (or done).
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, AgentError> {
        if self.finished {
            return Ok(None);
        }
        let Some(line_end) = find_crlf(&self.buffer, 0) else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&self.buffer[..line_end])
            .map_err(|_| AgentError::Internal("invalid chunk header".to_string()))?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| AgentError::Internal(format!("invalid chunk size {size_text:?}")))?;
        if size == 0 {
            if let Some(end) = find_chunked_end(&self.buffer, line_end + 2) {
                self.buffer.drain(..end);
                self.finished = true;
            }
            return Ok(None);
        }
        let needed = line_end + 2 + size + 2;
        if self.buffer.len() < needed {
            return Ok(None);
        }
        let data = self.buffer[line_end + 2..line_end + 2 + size].to_vec();
        if &self.buffer[line_end + 2 + size..needed] != b"\r\n" {
            return Err(AgentError::Internal(
                "malformed chunked body from the runner".to_string(),
            ));
        }
        self.buffer.drain(..needed);
        Ok(Some(data))
    }
}

/// End offset of the zero chunk (plus trailers) starting at `from`.
fn find_chunked_end(buffer: &[u8], from: usize) -> Option<usize> {
    if from > buffer.len() {
        return None;
    }
    if buffer[from..].starts_with(b"\r\n") {
        return Some(from + 2);
    }
    buffer[from..]
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| from + position + 4)
}

/// Streaming HTTP body from the runner.
struct HttpBody {
    stream: TcpStream,
    chunked: ChunkedDecoder,
    remaining: BodyRemaining,
    pending: VecDeque<u8>,
    done: bool,
}

enum BodyRemaining {
    Chunked,
    Length(usize),
    UntilEof,
}

impl HttpBody {
    fn new(stream: TcpStream, leftover: Vec<u8>, head: &HttpResponseHead) -> Self {
        let mut chunked = ChunkedDecoder::default();
        let (remaining, pending) = if head.chunked {
            let _ = chunked.push(&leftover);
            (BodyRemaining::Chunked, VecDeque::new())
        } else if let Some(length) = head.content_length {
            (BodyRemaining::Length(length), leftover.into())
        } else {
            (BodyRemaining::UntilEof, leftover.into())
        };
        Self {
            stream,
            chunked,
            remaining,
            pending,
            done: false,
        }
    }

    /// Next piece of the body, or None at the end of the stream.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, AgentError> {
        if self.done {
            return Ok(None);
        }
        let mut chunk = [0u8; 8192];
        loop {
            match &mut self.remaining {
                BodyRemaining::Chunked => {
                    if let Some(piece) = self.chunked.next_chunk()? {
                        return Ok(Some(piece));
                    }
                    if self.chunked.is_finished() {
                        self.done = true;
                        return Ok(None);
                    }
                }
                BodyRemaining::Length(remaining) => {
                    if *remaining == 0 {
                        self.done = true;
                        return Ok(None);
                    }
                    if !self.pending.is_empty() {
                        let take = (*remaining).min(self.pending.len());
                        let piece: Vec<u8> = self.pending.drain(..take).collect();
                        *remaining -= take;
                        return Ok(Some(piece));
                    }
                }
                BodyRemaining::UntilEof => {
                    if !self.pending.is_empty() {
                        return Ok(Some(self.pending.drain(..).collect()));
                    }
                }
            }
            let read = self.stream.read(&mut chunk).await?;
            if read == 0 {
                self.done = true;
                if !self.pending.is_empty() {
                    return Ok(Some(self.pending.drain(..).collect()));
                }
                return Ok(None);
            }
            match &mut self.remaining {
                BodyRemaining::Chunked => self.chunked.push(&chunk[..read])?,
                _ => self.pending.extend(&chunk[..read]),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Screen stream: H.264 passthrough and MJPEG normalization
// ---------------------------------------------------------------------------

/// One runner screen stream, normalized to Annex-B-stripped H.264 NALs.
pub struct RunnerVideoStream {
    body: HttpBody,
    kind: StreamKind,
    splitter: NalSplitter,
    pending_since_nal: usize,
    start: Instant,
    queue: VecDeque<VideoNal>,
    encoder: Option<IosVideoEncoder>,
    last_encode: Option<Instant>,
    decoder: Option<MjpegParser>,
    decoded_jpegs: u64,
    skipped_jpegs: u64,
    flushed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    H264,
    Mjpeg,
}

impl RunnerVideoStream {
    fn h264(body: HttpBody) -> Self {
        Self {
            body,
            kind: StreamKind::H264,
            splitter: NalSplitter::new(),
            pending_since_nal: 0,
            start: Instant::now(),
            queue: VecDeque::new(),
            encoder: None,
            last_encode: None,
            decoder: None,
            decoded_jpegs: 0,
            skipped_jpegs: 0,
            flushed: false,
        }
    }

    fn mjpeg(body: HttpBody) -> Self {
        Self {
            body,
            kind: StreamKind::Mjpeg,
            splitter: NalSplitter::new(),
            pending_since_nal: 0,
            start: Instant::now(),
            queue: VecDeque::new(),
            encoder: IosVideoEncoder::new(DEFAULT_BITRATE_BPS).ok(),
            last_encode: None,
            decoder: Some(MjpegParser::new(MJPEG_BOUNDARY)),
            decoded_jpegs: 0,
            skipped_jpegs: 0,
            flushed: false,
        }
    }

    fn pts_us(&self) -> u64 {
        self.start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
    }

    /// Next H.264 NAL (start code stripped), or None when the stream ended.
    pub async fn next_nal(&mut self) -> Result<Option<VideoNal>, AgentError> {
        loop {
            if let Some(nal) = self.queue.pop_front() {
                return Ok(Some(nal));
            }
            match self.kind {
                StreamKind::H264 => {
                    if self.flushed {
                        return Ok(None);
                    }
                    match self.body.next().await? {
                        Some(bytes) => {
                            self.pending_since_nal += bytes.len();
                            let units = self.splitter.feed(&bytes);
                            self.push_h264_units(units);
                            if self.pending_since_nal > MAX_STREAM_BUFFER_BYTES {
                                // A NAL that never terminates: resynchronize.
                                self.splitter = NalSplitter::new();
                                self.pending_since_nal = 0;
                            }
                        }
                        None => {
                            // Flush the trailing NAL with a sentinel start code.
                            self.flushed = true;
                            let units = self.splitter.feed(&[0, 0, 1]);
                            self.push_h264_units(units);
                            if self.queue.is_empty() {
                                return Ok(None);
                            }
                        }
                    }
                }
                StreamKind::Mjpeg => {
                    let Some(bytes) = self.body.next().await? else {
                        return Ok(None);
                    };
                    let jpegs = self
                        .decoder
                        .as_mut()
                        .expect("MJPEG streams always have a parser")
                        .feed(&bytes)?;
                    for jpeg in jpegs {
                        self.decode_and_encode(&jpeg);
                    }
                }
            }
        }
    }

    fn push_h264_units(&mut self, units: Vec<NalUnit>) {
        if !units.is_empty() {
            self.pending_since_nal = 0;
        }
        let pts_us = self.pts_us();
        for unit in units {
            self.queue.push_back(VideoNal {
                data: unit.data,
                pts_us,
                is_keyframe: unit.is_keyframe,
            });
        }
    }

    fn decode_and_encode(&mut self, jpeg: &[u8]) {
        let now = Instant::now();
        let interval = frame_interval(MJPEG_FPS);
        if !should_encode(self.last_encode, now, interval) {
            self.skipped_jpegs += 1;
            return;
        }
        let pts_us = self.pts_us();
        let Some(encoder) = self.encoder.as_mut() else {
            return;
        };
        let frame = match decode_jpeg_to_i420(jpeg) {
            Ok(frame) => frame,
            Err(error) => {
                tracing::debug!(%error, "skipping an undecodable MJPEG frame");
                return;
            }
        };
        self.decoded_jpegs += 1;
        self.last_encode = Some(now);
        match encoder.encode(&frame, pts_us) {
            Ok(nals) => self.queue.extend(nals),
            Err(error) => tracing::debug!(%error, "MJPEG → H.264 encode failed"),
        }
    }
}

/// Parses a multipart/x-mixed-replace MJPEG body into JPEG frames.
#[derive(Debug)]
struct MjpegParser {
    boundary: Vec<u8>,
    buffer: Vec<u8>,
}

impl MjpegParser {
    fn new(boundary: &str) -> Self {
        Self {
            boundary: boundary.as_bytes().to_vec(),
            buffer: Vec::new(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, AgentError> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() > MAX_MJPEG_FRAME_BYTES + MAX_HTTP_HEADER_BYTES {
            return Err(AgentError::Internal(
                "MJPEG stream buffer grew past its bound".to_string(),
            ));
        }
        let mut frames = Vec::new();
        loop {
            let Some(start) = find_subslice(&self.buffer, &self.boundary) else {
                let keep = self.boundary.len().saturating_sub(1);
                if self.buffer.len() > keep {
                    self.buffer.drain(..self.buffer.len() - keep);
                }
                return Ok(frames);
            };
            let after = start + self.boundary.len();
            if self.buffer[after..].starts_with(b"--") {
                self.buffer.drain(..after + 2);
                continue;
            }
            let Some(header_end_rel) = find_subslice(&self.buffer[after..], b"\r\n\r\n") else {
                if start > 0 {
                    self.buffer.drain(..start);
                }
                return Ok(frames);
            };
            let header_end = after + header_end_rel;
            let header = String::from_utf8_lossy(&self.buffer[after..header_end]).to_string();
            let length = header.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            });
            let payload_start = header_end + 4;
            match length {
                Some(length) => {
                    if length == 0 || length > MAX_MJPEG_FRAME_BYTES {
                        self.buffer.drain(..payload_start);
                        continue;
                    }
                    if self.buffer.len() < payload_start + length {
                        if start > 0 {
                            self.buffer.drain(..start);
                        }
                        return Ok(frames);
                    }
                    let frame = self.buffer[payload_start..payload_start + length].to_vec();
                    self.buffer.drain(..payload_start + length);
                    if is_jpeg(&frame) {
                        frames.push(frame);
                    }
                }
                None => {
                    let Some(next) = find_subslice(&self.buffer[payload_start..], &self.boundary)
                    else {
                        if start > 0 {
                            self.buffer.drain(..start);
                        }
                        return Ok(frames);
                    };
                    let mut frame = self.buffer[payload_start..payload_start + next].to_vec();
                    while frame.ends_with(b"\r\n") {
                        frame.truncate(frame.len() - 2);
                    }
                    self.buffer.drain(..payload_start + next);
                    if is_jpeg(&frame) {
                        frames.push(frame);
                    }
                }
            }
        }
    }
}

fn is_jpeg(frame: &[u8]) -> bool {
    frame.len() > 4
        && frame[0] == 0xFF
        && frame[1] == 0xD8
        && frame[frame.len() - 2] == 0xFF
        && frame[frame.len() - 1] == 0xD9
}

/// Decodes one baseline JPEG frame into I420, scaled to the encoder's width.
pub fn decode_jpeg_to_i420(jpeg: &[u8]) -> Result<I420Frame, AgentError> {
    let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(jpeg));
    let pixels = decoder
        .decode()
        .map_err(|error| AgentError::Internal(format!("JPEG decode failed: {error}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| AgentError::Internal("JPEG decode produced no image info".to_string()))?;
    let width = usize::from(info.width);
    let height = usize::from(info.height);
    if width == 0 || height == 0 {
        return Err(AgentError::Internal(
            "JPEG decode produced an empty image".to_string(),
        ));
    }
    let (y, u, v) = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            if pixels.len() < width * height * 3 {
                return Err(AgentError::Internal(
                    "JPEG decoder returned a truncated RGB buffer".to_string(),
                ));
            }
            rgb24_to_i420(&pixels, width, height)
        }
        jpeg_decoder::PixelFormat::L8 => {
            if pixels.len() < width * height {
                return Err(AgentError::Internal(
                    "JPEG decoder returned a truncated luma buffer".to_string(),
                ));
            }
            (
                pixels,
                vec![128; width.div_ceil(2) * height.div_ceil(2)],
                vec![128; width.div_ceil(2) * height.div_ceil(2)],
            )
        }
        other => {
            return Err(AgentError::Internal(format!(
                "unsupported MJPEG pixel format {other:?}; the fallback needs a baseline YCbCr JPEG"
            )));
        }
    };
    I420Frame::from_yuv_planes(width, height, y, u, v).ok_or_else(|| {
        AgentError::Internal(format!(
            "decoded MJPEG frame {width}x{height} could not be converted to I420"
        ))
    })
}

/// BT.601 full-range RGB24 → I420 with 2x2 averaged chroma.
fn rgb24_to_i420(rgb: &[u8], width: usize, height: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut y = Vec::with_capacity(width * height);
    let mut u = Vec::with_capacity(width.div_ceil(2) * height.div_ceil(2));
    let mut v = Vec::with_capacity(width.div_ceil(2) * height.div_ceil(2));
    let pixel = |index: usize| {
        let base = index * 3;
        (
            i32::from(rgb[base]),
            i32::from(rgb[base + 1]),
            i32::from(rgb[base + 2]),
        )
    };
    for row in 0..height {
        for column in 0..width {
            let (r, g, b) = pixel(row * width + column);
            y.push(clamp_u8((77 * r + 150 * g + 29 * b) >> 8));
        }
    }
    for row in (0..height).step_by(2) {
        for column in (0..width).step_by(2) {
            let mut sum = (0i32, 0i32, 0i32);
            let mut count = 0i32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let (row, column) = (row + dy, column + dx);
                    if row < height && column < width {
                        let (r, g, b) = pixel(row * width + column);
                        sum = (sum.0 + r, sum.1 + g, sum.2 + b);
                        count += 1;
                    }
                }
            }
            let (r, g, b) = (sum.0 / count, sum.1 / count, sum.2 / count);
            u.push(clamp_u8(128 + ((-43 * r - 85 * g + 128 * b) >> 8)));
            v.push(clamp_u8(128 + ((128 * r - 107 * g - 21 * b) >> 8)));
        }
    }
    (y, u, v)
}

fn clamp_u8(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

// ---------------------------------------------------------------------------
// Input translation for the runner
// ---------------------------------------------------------------------------

struct ActiveGesture {
    pointer_id: i32,
    from: (u32, u32),
    started: Instant,
    moved: bool,
}

/// Translates protocol input frames into DeviceKit RPC calls.
pub struct RunnerInput {
    client: RunnerClient,
    screen: (u32, u32),
    gesture: Option<ActiveGesture>,
    ignored: Vec<i32>,
    failed: bool,
}

impl RunnerInput {
    pub fn new(client: RunnerClient, screen: (u32, u32)) -> Self {
        Self {
            client,
            screen,
            gesture: None,
            ignored: Vec::new(),
            failed: false,
        }
    }

    /// Translates one inbound frame, returning a warning line on failure.
    pub async fn handle(&mut self, frame: &Frame) -> Option<String> {
        if self.failed {
            return None;
        }
        match frame {
            Frame::InputEvent(event) => {
                let point = self.point(event.x, event.y);
                match event.kind {
                    InputKind::Tap => self.send(RunnerRpc::tap(point.0, point.1)).await,
                    InputKind::Down => {
                        self.down(event.pointer_id, point);
                        None
                    }
                    InputKind::Move => {
                        self.movement(event.pointer_id, point);
                        None
                    }
                    InputKind::Up => self.up(event.pointer_id, point).await,
                    InputKind::Key => Some(
                        "pointer input kind Key is unsupported; send a KeyEvent instead"
                            .to_string(),
                    ),
                }
            }
            Frame::KeyEvent(key) => self.key(*key).await,
            Frame::TextInput(text) => self.text(text).await,
            _ => None,
        }
    }

    fn point(&self, x: f32, y: f32) -> (u32, u32) {
        let width = self.screen.0.saturating_sub(1) as f32;
        let height = self.screen.1.saturating_sub(1) as f32;
        (
            (x.clamp(0.0, 1.0) * width).round() as u32,
            (y.clamp(0.0, 1.0) * height).round() as u32,
        )
    }

    async fn send(&mut self, rpc: RunnerRpc) -> Option<String> {
        match self.client.call(&rpc).await {
            Ok(_) => None,
            Err(error) => {
                self.failed = true;
                self.gesture = None;
                self.ignored.clear();
                Some(format!("input failed: {error}"))
            }
        }
    }

    fn down(&mut self, pointer_id: i32, point: (u32, u32)) {
        if let Some(active) = &self.gesture {
            if active.started.elapsed() >= GESTURE_TIMEOUT {
                self.gesture = None;
                self.ignored.clear();
            } else if active.pointer_id != pointer_id {
                self.push_ignored(pointer_id);
                return;
            }
        }
        self.gesture = Some(ActiveGesture {
            pointer_id,
            from: point,
            started: Instant::now(),
            moved: false,
        });
    }

    fn push_ignored(&mut self, pointer_id: i32) {
        if self.ignored.contains(&pointer_id) {
            return;
        }
        if self.ignored.len() >= MAX_IGNORED_POINTERS {
            self.ignored.remove(0);
        }
        self.ignored.push(pointer_id);
    }

    fn movement(&mut self, pointer_id: i32, point: (u32, u32)) {
        let Some(active) = self.gesture.as_mut() else {
            return;
        };
        if active.pointer_id != pointer_id {
            return;
        }
        if squared_distance(active.from, point) >= TAP_SLOP_PX * TAP_SLOP_PX {
            active.moved = true;
        }
    }

    async fn up(&mut self, pointer_id: i32, point: (u32, u32)) -> Option<String> {
        if let Some(index) = self
            .ignored
            .iter()
            .position(|ignored| *ignored == pointer_id)
        {
            self.ignored.remove(index);
            return None;
        }
        let active = self.gesture.take()?;
        if active.pointer_id != pointer_id {
            self.gesture = Some(active);
            return None;
        }
        self.ignored.clear();
        if active.moved || squared_distance(active.from, point) >= TAP_SLOP_PX * TAP_SLOP_PX {
            return self
                .send(RunnerRpc::swipe(
                    active.from.0,
                    active.from.1,
                    point.0,
                    point.1,
                    SWIPE_DURATION_SECS,
                ))
                .await;
        }
        if active.started.elapsed() >= LONG_PRESS_THRESHOLD {
            let duration = active.started.elapsed().as_secs_f64().clamp(0.5, 5.0);
            return self
                .send(RunnerRpc::long_press(point.0, point.1, duration))
                .await;
        }
        self.send(RunnerRpc::tap(point.0, point.1)).await
    }

    async fn key(&mut self, key: Key) -> Option<String> {
        let button = match key {
            Key::Home => RunnerButton::Home,
            Key::Power => RunnerButton::Lock,
            Key::VolumeUp => RunnerButton::VolumeUp,
            Key::VolumeDown => RunnerButton::VolumeDown,
            Key::Back => {
                // iOS has no back button: swipe in from the left edge.
                let mid = self.screen.1 / 2;
                return self
                    .send(RunnerRpc::swipe(
                        self.screen.0 / 100,
                        mid,
                        self.screen.0.saturating_mul(4) / 5,
                        mid,
                        BACK_SWIPE_DURATION_SECS,
                    ))
                    .await;
            }
            Key::Recents | Key::Menu | Key::Search => {
                return Some(format!("iOS has no {key:?} key; ignored"));
            }
        };
        self.send(RunnerRpc::button(button)).await
    }

    async fn text(&mut self, text: &str) -> Option<String> {
        if text.is_empty() {
            return Some("text input is empty; ignored".to_string());
        }
        if text.len() > MAX_TEXT_INPUT_BYTES {
            return Some(format!(
                "text input exceeds {MAX_TEXT_INPUT_BYTES} bytes; ignored"
            ));
        }
        self.send(RunnerRpc::text(text)).await
    }
}

fn squared_distance(from: (u32, u32), to: (u32, u32)) -> u32 {
    let dx = from.0.abs_diff(to.0);
    let dy = from.1.abs_diff(to.1);
    dx * dx + dy * dy
}

// ---------------------------------------------------------------------------
// Legacy backend and session
// ---------------------------------------------------------------------------

/// Outbound device → viewer frame queue capacity.
const OUTBOUND_QUEUE_CAPACITY: usize = 128;
/// Inbound viewer → device frame queue capacity.
const INBOUND_QUEUE_CAPACITY: usize = 64;
/// Upper bound for one app command (launch/terminate can take seconds).
const APP_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// iOS 15-26 backend: signed DeviceKit runner over go-ios.
pub struct LegacyIosBackend {
    transport: Arc<dyn IosTransport>,
    config: LegacyConfig,
    host: Arc<dyn RunnerHost>,
    client: RunnerClient,
    descriptor: DeviceDescriptor,
}

impl LegacyIosBackend {
    /// Builds a backend for `transport`, reading its metadata once.
    pub async fn new(
        transport: Arc<dyn IosTransport>,
        config: LegacyConfig,
        host: Arc<dyn RunnerHost>,
    ) -> Result<Self, AgentError> {
        let info = transport.device_info().await?;
        Ok(Self::from_info(transport, info, config, host))
    }

    /// Builds a backend from already-read lockdown metadata.
    pub fn from_info(
        transport: Arc<dyn IosTransport>,
        info: IosDeviceInfo,
        config: LegacyConfig,
        host: Arc<dyn RunnerHost>,
    ) -> Self {
        let client = RunnerClient::new(config.host_port);
        Self {
            transport,
            config,
            host,
            client,
            descriptor: descriptor_for(&info),
        }
    }

    /// Runner configuration in use.
    pub fn config(&self) -> &LegacyConfig {
        &self.config
    }
}

impl fmt::Debug for LegacyIosBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LegacyIosBackend")
            .field("descriptor", &self.descriptor)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl DeviceBackend for LegacyIosBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        self.descriptor.clone()
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE_CAPACITY);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        tokio::spawn(run_legacy_session(
            self.transport.clone(),
            self.config.clone(),
            self.host.clone(),
            self.client.clone(),
            self.descriptor.stable_key.clone(),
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

#[allow(clippy::too_many_arguments)]
async fn run_legacy_session(
    transport: Arc<dyn IosTransport>,
    config: LegacyConfig,
    host: Arc<dyn RunnerHost>,
    client: RunnerClient,
    udid: String,
    device_id: String,
    session_id: String,
    outbound: mpsc::Sender<Frame>,
    mut inbound: mpsc::Receiver<Frame>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let mut video_task: Option<JoinHandle<()>> = None;
    let mut log_task: Option<JoinHandle<()>> = None;
    let mut telemetry_task: Option<JoinHandle<()>> = None;

    let outcome: Result<(), AgentError> = async {
        // DeviceKit works in logical points, not the CoreDevice pixel size:
        // the transport's `com.apple.coredevice.deviceinfo` service does not
        // exist on iOS 15-16 and returns pixels on 17-26.
        let (screen_width, screen_height) = config.screen;
        let stream_info = StreamInfo {
            device_id: device_id.clone(),
            session_id: session_id.clone(),
            screen_width,
            screen_height,
            codec: None,
        };
        if outbound.send(Frame::StreamInfo(stream_info)).await.is_err() {
            return Ok(());
        }

        let mut runner_ready = false;
        match host.start(&udid).await {
            Ok(()) => match client.wait_ready(RUNNER_READY_TIMEOUT).await {
                Ok(()) => runner_ready = true,
                Err(error) => warn(
                    &outbound,
                    format!("legacy iOS runner did not become ready: {error}"),
                ),
            },
            Err(error) => warn(
                &outbound,
                format!("legacy iOS runner failed to start: {error}"),
            ),
        }

        if runner_ready {
            video_task = Some(tokio::spawn(run_runner_video(
                client.clone(),
                outbound.clone(),
                config.mjpeg_port,
            )));
        }

        match transport.syslog().await {
            Ok(lines) => log_task = Some(tokio::spawn(forward_logs(lines, outbound.clone()))),
            Err(error) => {
                tracing::warn!(error = %error, "iOS syslog is unavailable for this session")
            }
        }
        telemetry_task = Some(tokio::spawn(poll_telemetry(
            transport.clone(),
            device_id.clone(),
            outbound.clone(),
        )));

        let mut input = RunnerInput::new(client.clone(), (screen_width, screen_height));
        loop {
            let frame = tokio::select! {
                _ = &mut cancel_rx => break,
                frame = inbound.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
            match frame {
                Frame::AppCommand { action, bundle_id } => {
                    if !is_valid_bundle_id(&bundle_id) {
                        warn(
                            &outbound,
                            format!("app command ignored: invalid bundle id {bundle_id:?}"),
                        );
                        continue;
                    }
                    let rpc = match action {
                        AppAction::Launch => RunnerRpc::app_launch(&bundle_id),
                        AppAction::Terminate => RunnerRpc::app_terminate(&bundle_id),
                    };
                    let line =
                        match tokio::time::timeout(APP_COMMAND_TIMEOUT, client.call(&rpc)).await {
                            Ok(Ok(_)) => match action {
                                AppAction::Launch => format!("app launched {bundle_id}"),
                                AppAction::Terminate => format!("app terminated {bundle_id}"),
                            },
                            Ok(Err(error)) => format!("warning: app command failed: {error}"),
                            Err(_) => "warning: app command timed out".to_string(),
                        };
                    send_log(&outbound, line).await;
                }
                Frame::KeyframeReq => {
                    // The DeviceKit stream has no keyframe request; the next
                    // IDR arrives on its own cadence.
                }
                Frame::InputEvent(_) | Frame::KeyEvent(_) | Frame::TextInput(_) => {
                    if let Some(warning) = input.handle(&frame).await {
                        warn(&outbound, warning);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    .await;

    if let Some(task) = video_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = log_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = telemetry_task {
        task.abort();
        let _ = task.await;
    }
    if let Err(error) = host.stop().await {
        tracing::warn!(%error, "failed to stop the legacy iOS runner");
    }
    if let Err(error) = outcome {
        tracing::warn!(%error, "legacy iOS session failed");
    }
}

async fn run_runner_video(
    client: RunnerClient,
    outbound: mpsc::Sender<Frame>,
    mjpeg_port: Option<u16>,
) {
    match client.open_h264_stream().await {
        Ok(stream) => stream_loop(stream, outbound).await,
        Err(h264_error) => match mjpeg_port {
            Some(port) => match client.open_mjpeg_stream(port).await {
                Ok(stream) => {
                    warn(
                        &outbound,
                        "H.264 screen stream unavailable; using the MJPEG fallback at reduced FPS"
                            .to_string(),
                    );
                    stream_loop(stream, outbound).await;
                }
                Err(mjpeg_error) => warn(
                    &outbound,
                    format!(
                        "screen capture is unavailable: {h264_error}; MJPEG fallback failed: {mjpeg_error}"
                    ),
                ),
            },
            None => warn(
                &outbound,
                format!("screen capture is unavailable: {h264_error}"),
            ),
        },
    }
}

/// Forwards queued NALs without blocking. When the viewer channel is full
/// the queue drops deltas until the next keyframe (SPS/PPS survive, as in the
/// HEVC pipeline). Returns false when the viewer channel is closed.
fn flush_video_queue(queue: &mut VideoQueue, outbound: &mpsc::Sender<Frame>) -> bool {
    while outbound.capacity() > 0 {
        let Some(nal) = queue.pop() else { break };
        match outbound.try_send(Frame::video(nal.data, nal.pts_us, nal.is_keyframe)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Another producer took the slot: resume at the next keyframe.
                queue.congest();
                break;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    true
}

async fn stream_loop(mut stream: RunnerVideoStream, outbound: mpsc::Sender<Frame>) {
    let mut queue = VideoQueue::new(VIDEO_QUEUE_CAPACITY);
    loop {
        if !flush_video_queue(&mut queue, &outbound) {
            return;
        }
        match stream.next_nal().await {
            Ok(Some(nal)) => {
                queue.push(nal);
            }
            Ok(None) => {
                // Best effort: deliver what is queued, then tell the viewer the
                // stream ended instead of silently freezing the canvas.
                flush_video_queue(&mut queue, &outbound);
                warn(&outbound, "the runner screen stream ended".to_string());
                return;
            }
            Err(error) => {
                warn(&outbound, format!("screen stream failed: {error}"));
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_fixture_parses_with_expiry() {
        let bytes = b"-----BEGIN PKCS7-----<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Name</key><string>DeviceKit Development</string><key>ExpirationDate</key><date>2030-01-01T00:00:00Z</date></dict></plist>-----END PKCS7-----";
        let info = parse_profile(bytes).expect("fixture must parse");
        assert_eq!(info.name.as_deref(), Some("DeviceKit Development"));
        assert!(info.expires_at.is_some());
        assert!(!info.is_expired(SystemTime::now()));
    }

    #[test]
    fn goios_command_debug_redacts_the_password() {
        let mut config = LegacyConfig::new("/tools/go-ios", "/tools/DeviceKit.app");
        config.p12 = Some(PathBuf::from("/keys/dev.p12"));
        config.profile = Some(PathBuf::from("/keys/dev.mobileprovision"));
        config.p12_password = Some(SecretString::new("hunter2"));
        let host = GoIosRunnerHost::new(config);
        let plan = host.command_plan("udid", Path::new("/tmp/runner.log"));
        let debug = format!("{:?}", plan[0]);
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("***"), "{debug}");
        assert!(debug.contains("--p12password"), "{debug}");
    }

    #[test]
    fn legacy_port_assignment_never_shares_a_port() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let preferred = listener.local_addr().expect("addr").port();
        drop(listener);

        let mut used = Vec::new();
        let first = assign_legacy_port(&mut used, preferred).expect("first port");
        assert_eq!(first, preferred);
        let second = assign_legacy_port(&mut used, preferred).expect("second port");
        assert_ne!(second, preferred);
        assert_ne!(second, first);
        assert_eq!(used, vec![first, second]);
    }

    #[test]
    fn legacy_port_assignment_rejects_an_occupied_preferred_port() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let occupied = listener.local_addr().expect("addr").port();
        let mut used = Vec::new();
        let error = assign_legacy_port(&mut used, occupied).expect_err("occupied port must fail");
        let text = error.to_string();
        assert!(text.contains("already in use"), "{text}");
        assert!(text.contains("--ios-host-port"), "{text}");
        assert!(used.is_empty());
    }

    #[tokio::test]
    async fn starting_a_runner_on_an_occupied_port_fails_before_spawning_goios() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let occupied = listener.local_addr().expect("addr").port();
        let mut config = LegacyConfig::new("/nonexistent/go-ios", "/nonexistent/DeviceKit.app");
        config.host_port = occupied;
        let host = GoIosRunnerHost::new(config);
        let error = host
            .start("udid")
            .await
            .expect_err("occupied port must fail");
        let text = error.to_string();
        assert!(text.contains("already in use"), "{text}");
        assert!(text.contains(&occupied.to_string()), "{text}");
        drop(listener);
    }

    #[test]
    fn secret_debug_never_leaks_the_value() {
        let secret = SecretString::new("hunter2");
        assert_eq!(format!("{secret:?}"), "SecretString(***)");
        assert_eq!(secret.expose(), "hunter2");
    }

    #[test]
    fn command_plan_signs_installs_and_runs_in_argv_order() {
        let (goios, runner, p12, profile) = (
            PathBuf::from("/tools/go-ios"),
            PathBuf::from("/tools/DeviceKit.app"),
            PathBuf::from("/keys/dev.p12"),
            PathBuf::from("/keys/dev.mobileprovision"),
        );
        let mut config = LegacyConfig::new(&goios, &runner);
        config.p12 = Some(p12);
        config.profile = Some(profile);
        config.p12_password = Some(SecretString::new("hunter2"));
        config.host_port = 12004;
        let host = GoIosRunnerHost::new(config);
        let plan = host.command_plan("00008101-ABC", Path::new("/tmp/runner.log"));
        assert_eq!(plan.len(), 3);
        // Build the expected path with Path semantics: the separator is
        // platform-specific (`/` on Unix, `\` on Windows).
        let signed = runner
            .with_file_name("DeviceKit-signed-00008101-ABC.app")
            .display()
            .to_string();

        assert_eq!(plan[0].program, goios);
        assert_eq!(
            plan[0].args,
            vec![
                "sign",
                "app",
                "--path",
                "/tools/DeviceKit.app",
                "--output",
                signed.as_str(),
                "--p12file",
                "/keys/dev.p12",
                "--profile",
                "/keys/dev.mobileprovision",
                "--bundleid",
                DEFAULT_BUNDLE_ID,
                "--p12password",
                "hunter2",
            ]
        );
        let redacted = plan[0].redacted_args();
        assert!(!redacted.iter().any(|arg| arg == "hunter2"), "{redacted:?}");
        assert!(redacted.iter().any(|arg| arg == "***"), "{redacted:?}");

        assert_eq!(
            plan[1].args,
            vec![
                "install",
                "--udid",
                "00008101-ABC",
                "--path",
                signed.as_str(),
            ]
        );
        assert_eq!(
            plan[2].args,
            vec![
                "ui",
                "run",
                "devicekit",
                "--udid",
                "00008101-ABC",
                "--host-port",
                "12004",
                "--log-output",
                "/tmp/runner.log",
                "--bundleid",
                DEFAULT_BUNDLE_ID,
            ]
        );
    }

    #[test]
    fn signed_runner_paths_are_per_device() {
        let mut config = LegacyConfig::new("/tools/go-ios", "/tools/DeviceKit.app");
        config.p12 = Some(PathBuf::from("/keys/dev.p12"));
        config.profile = Some(PathBuf::from("/keys/dev.mobileprovision"));
        let first = config.signed_runner_path("00008101-AAAAAAAAAAAAAAAA");
        let second = config.signed_runner_path("00008101-BBBBBBBBBBBBBBBB");
        assert_ne!(first, second, "two devices must not share one signed app");
        assert!(
            first
                .to_string_lossy()
                .contains("00008101-AAAAAAAAAAAAAAAA")
        );
        assert!(
            second
                .to_string_lossy()
                .contains("00008101-BBBBBBBBBBBBBBBB")
        );
        assert_eq!(config.install_path("00008101-AAAAAAAAAAAAAAAA"), first);

        let unsigned = LegacyConfig::new("/tools/go-ios", "/tools/DeviceKit.app");
        assert_eq!(
            unsigned.install_path("any"),
            PathBuf::from("/tools/DeviceKit.app"),
            "without signing the runner app is installed as-is"
        );
    }

    #[tokio::test]
    async fn full_outbound_drops_deltas_but_keeps_parameter_sets_and_the_next_idr() {
        let (outbound, mut rx) = mpsc::channel(1);
        outbound.try_send(Frame::device_log("occupant")).unwrap();
        let mut queue = VideoQueue::new(VIDEO_QUEUE_CAPACITY);
        let nal = |data: u8, is_keyframe: bool| VideoNal {
            data: vec![data],
            pts_us: 0,
            is_keyframe,
        };
        queue.push(nal(0x67, false)); // SPS
        queue.push(nal(0x68, false)); // PPS
        queue.push(nal(0x65, true)); // IDR
        for _ in 0..VIDEO_QUEUE_CAPACITY * 2 {
            queue.push(nal(0x41, false)); // deltas overflow the queue
        }
        assert!(queue.needs_keyframe(), "overflow must wait for a keyframe");
        queue.push(nal(0x67, false)); // fresh SPS survives the drop window
        queue.push(nal(0x65, true)); // IDR reopens the queue
        assert!(!queue.needs_keyframe());

        // The outbound channel is full: the first flush sends nothing.
        assert!(flush_video_queue(&mut queue, &outbound));
        assert!(matches!(rx.try_recv(), Ok(Frame::DeviceLog(_))));

        let mut forwarded = Vec::new();
        loop {
            assert!(flush_video_queue(&mut queue, &outbound));
            while let Ok(frame) = rx.try_recv() {
                if let Frame::VideoNal(nal) = frame {
                    forwarded.push(nal);
                }
            }
            if queue.is_empty() {
                break;
            }
        }
        assert_eq!(
            forwarded.iter().map(|nal| nal.data[0]).collect::<Vec<_>>(),
            vec![0x67, 0x65],
            "only the parameter set and the keyframe may survive the drop window"
        );
        assert!(forwarded.last().unwrap().is_keyframe);

        // A closed viewer channel stops forwarding instead of spinning.
        queue.push(nal(0x65, true));
        drop(rx);
        assert!(!flush_video_queue(&mut queue, &outbound));
    }

    #[test]
    fn command_plan_skips_signing_without_assets() {
        let config = LegacyConfig::new("/tools/go-ios", "/tools/DeviceKit.app");
        let host = GoIosRunnerHost::new(config);
        let plan = host.command_plan("udid", Path::new("/tmp/runner.log"));
        assert_eq!(plan.len(), 2);
        assert_eq!(
            plan[0].args[..2],
            ["install".to_string(), "--udid".to_string()]
        );
        assert_eq!(plan[0].args[3], "--path");
        assert_eq!(plan[0].args[4], "/tools/DeviceKit.app");
    }

    #[test]
    fn chunked_decoder_handles_split_chunks_and_trailers() {
        let mut decoder = ChunkedDecoder::default();
        decoder.push(b"5\r\nhello\r\n").unwrap();
        assert_eq!(decoder.next_chunk().unwrap(), Some(b"hello".to_vec()));
        assert!(!decoder.is_finished());

        decoder.push(b"6\r\n worl").unwrap();
        assert_eq!(decoder.next_chunk().unwrap(), None);
        decoder.push(b"d\r\n").unwrap();
        assert_eq!(decoder.next_chunk().unwrap(), Some(b" world".to_vec()));

        decoder.push(b"0\r\nX-Trailer: 1\r\n\r\n").unwrap();
        assert_eq!(decoder.next_chunk().unwrap(), None);
        assert!(decoder.is_finished());
    }

    #[test]
    fn chunked_decoder_rejects_malformed_frames() {
        let mut decoder = ChunkedDecoder::default();
        decoder.push(b"3\r\nabcXY").unwrap();
        let error = decoder.next_chunk().expect_err("missing CRLF must fail");
        assert!(error.to_string().contains("malformed"), "{error}");
    }

    #[test]
    fn mjpeg_parser_requires_a_complete_content_length_frame() {
        let jpeg = include_bytes!("../../tests/fixtures/mjpeg-frame.jpg").to_vec();
        let mut parser = MjpegParser::new("--BoundaryString");
        let mut part = b"--BoundaryString\r\nContent-Type: image/jpeg\r\n".to_vec();
        part.extend_from_slice(format!("Content-Length: {}\r\n\r\n", jpeg.len()).as_bytes());
        part.extend_from_slice(&jpeg);
        part.extend_from_slice(b"\r\n");

        // Half of the JPEG yields nothing yet.
        assert!(
            parser
                .feed(&part[..part.len() - jpeg.len() / 2])
                .unwrap()
                .is_empty()
        );
        let frames = parser.feed(&part[part.len() - jpeg.len() / 2..]).unwrap();
        assert_eq!(frames, vec![jpeg]);
    }

    #[test]
    fn jpeg_fixture_decodes_to_the_expected_i420_geometry() {
        let jpeg = include_bytes!("../../tests/fixtures/mjpeg-frame.jpg");
        let frame = decode_jpeg_to_i420(jpeg).expect("decode fixture");
        let (width, height) = frame.dimensions();
        assert_eq!(width, 32);
        assert_eq!(height, 48);
    }

    #[test]
    fn mjpeg_parser_resynchronizes_on_garbage() {
        let mut parser = MjpegParser::new("--BoundaryString");
        let frames = parser
            .feed(b"garbage before the first boundary--BoundaryString\r\nContent-Length: 3\r\n\r\nabc")
            .unwrap();
        assert!(frames.is_empty());
    }
}
