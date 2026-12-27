//! Native host-side Android backend built on `adb` + scrcpy-server raw H.264.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use device_farm_protocol::{
    ControlMsg, EncoderHint, Frame, HintReason, Platform, StreamInfo,
    dev_settings::{self, DevSettingEntry},
    frame::{MAX_TEXT_INPUT_BYTES, is_valid_bundle_id},
    types::{AppAction, DevSettingAction, DevSettingValue, InputKind, Key},
};
use device_log_util::{
    BoundedLineReader, LOG_LINES_PER_SECOND, LOG_SOURCE_MAX_LINE_BYTES, LogRateLimiter,
    NalSplitter, sanitize_log_line,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, tcp::OwnedWriteHalf},
    process::{Child, Command},
    sync::{mpsc, oneshot},
};

use crate::{
    AgentError, DeviceBackend, DeviceDescriptor, DeviceSession,
    adb::{Adb, AdbDevice, exec_args},
    cap_discovered,
    doctor::with_doctor_hint,
    h264::{ScreenGeometry, sps_dimensions},
};

/// Outbound device → viewer frame queue capacity.
const OUTBOUND_QUEUE_CAPACITY: usize = 128;
/// Inbound viewer → device frame queue capacity.
const INBOUND_QUEUE_CAPACITY: usize = 64;
/// Maximum duration passed to `input swipe` for a drag.
const SWIPE_MAX_DURATION_MS: u32 = 1000;
/// Minimum duration passed to `input swipe`.
const SWIPE_MIN_DURATION_MS: u32 = 20;
/// Movement below this many device pixels is a tap, not a drag.
const TAP_SLOP_PX: u32 = 8;
/// A press held longer than this becomes a long swipe rather than a tap.
const TAP_MAX_DURATION_MS: u128 = 500;
/// How often battery telemetry is polled.
const TELEMETRY_INTERVAL_SECS: u64 = 10;
/// Remote path of the pushed scrcpy server jar.
const SCRCPY_REMOTE_PATH: &str = "/data/local/tmp/scrcpy-server.jar";
/// Abstract device socket forwarded to a local TCP port.
const SCRCPY_SOCKET: &str = "localabstract:scrcpy";
/// Seconds allowed for scrcpy socket readiness, connect, and first NAL.
const STARTUP_DEADLINE: Duration = Duration::from_secs(5);
/// Maximum single framed scrcpy video packet accepted (16 MiB).
const MAX_SCRCPY_PACKET_BYTES: usize = 16 * 1024 * 1024;
/// scrcpy control message types (scrcpy 3.x / 5.x wire protocol).
const SCRCPY_MSG_INJECT_KEYCODE: u8 = 0;
const SCRCPY_MSG_INJECT_TEXT: u8 = 1;
const SCRCPY_MSG_INJECT_TOUCH_EVENT: u8 = 2;
const SCRCPY_MSG_SET_CLIPBOARD: u8 = 9;
const SCRCPY_MSG_RESET_VIDEO: u8 = 17;
/// scrcpy generic finger pointer id (injects touch events instead of mouse).
const SCRCPY_POINTER_ID_GENERIC_FINGER: i64 = -2;
/// Top two flag bits packed into scrcpy 3.x's 64-bit packet PTS header.
const SCRCPY_PACKET_FLAG_CONFIG: u64 = 1 << 63;
const SCRCPY_PACKET_FLAG_KEY_FRAME: u64 = 1 << 62;
const SCRCPY_PACKET_PTS_MASK: u64 = !(SCRCPY_PACKET_FLAG_CONFIG | SCRCPY_PACKET_FLAG_KEY_FRAME);
/// Top three flag bits packed into scrcpy 5.x's 64-bit packet PTS header.
/// Bit 63 (`PACKET_FLAG_SESSION`) carries `(width: u32, height: u32)` in bytes
/// 4..12 with zero payload bytes; bit 62 is CONFIG and bit 61 is KEY_FRAME.
const SCRCPY_V5_FLAG_SESSION: u64 = 1 << 63;
const SCRCPY_V5_FLAG_CONFIG: u64 = 1 << 62;
const SCRCPY_V5_FLAG_KEY_FRAME: u64 = 1 << 61;
const SCRCPY_V5_PTS_MASK: u64 =
    !(SCRCPY_V5_FLAG_SESSION | SCRCPY_V5_FLAG_CONFIG | SCRCPY_V5_FLAG_KEY_FRAME);
/// Default scrcpy-server protocol version when auto-detection cannot inspect the jar.
const DEFAULT_SCRCPY_VERSION: &str = "3.3.1";
/// Default screen geometry when `wm size`/`wm density` cannot be parsed.
const DEFAULT_SCREEN_WIDTH: u32 = 1080;
const DEFAULT_SCREEN_HEIGHT: u32 = 2400;
const DEFAULT_DENSITY: u32 = 420;
/// Largest APK accepted for installation.
const MAX_APK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Upper bound for one `adb install`: large packages can take minutes, but a
/// wedged adb must not hang an admin request forever.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(180);

/// Host-side Android backend configuration.
#[derive(Debug, Clone)]
pub struct AndroidConfig {
    pub adb: Option<PathBuf>,
    pub scrcpy_server: Option<PathBuf>,
    pub scrcpy_version: Option<String>,
    pub max_size: u32,
    pub max_fps: u32,
    pub bitrate: u32,
}

impl Default for AndroidConfig {
    fn default() -> Self {
        Self {
            adb: None,
            scrcpy_server: None,
            scrcpy_version: None,
            max_size: 0,
            max_fps: 60,
            bitrate: 8_000_000,
        }
    }
}

/// Per-device Android backend attached through ADB and scrcpy-server.
pub struct AndroidBackend {
    adb: Adb,
    scrcpy_server: PathBuf,
    scrcpy_version: String,
    max_size: u32,
    max_fps: u32,
    bitrate: u32,
    descriptor: DeviceDescriptor,
}

/// Discover all ready Android devices and build one backend per device.
pub fn discover(config: AndroidConfig) -> Result<Vec<AndroidBackend>, AgentError> {
    let (backends, _) = discover_with_skip(config, &std::collections::HashSet::new())?;
    Ok(backends)
}

/// Discover ready Android devices, skipping `getprop` / backend creation for
/// serials already present in `already_attached`.
///
/// Returns `(newly_discovered_backends, all_present_serials)`.
pub fn discover_with_skip(
    config: AndroidConfig,
    already_attached: &std::collections::HashSet<String>,
) -> Result<(Vec<AndroidBackend>, std::collections::HashSet<String>), AgentError> {
    let adb = Adb::resolve(config.adb).map_err(with_doctor_hint)?;
    let scrcpy_server = resolve_scrcpy_server(config.scrcpy_server).map_err(with_doctor_hint)?;
    let scrcpy_version = resolve_scrcpy_version(config.scrcpy_version, &scrcpy_server)?;
    let devices = adb.devices()?;
    let devices = cap_discovered(devices, "Android");
    let present: std::collections::HashSet<String> =
        devices.iter().map(|d| d.serial.clone()).collect();
    let mut backends = Vec::new();
    for device in devices {
        if already_attached.contains(&device.serial) {
            continue;
        }
        let props = query_android_device_props(&adb, &device.serial);
        let descriptor = descriptor_for_props(
            &device,
            props.device_name.as_deref(),
            props.market_name.as_deref(),
            props.model.as_deref(),
            props.os_version.as_deref(),
        );
        backends.push(AndroidBackend {
            adb: adb.clone(),
            scrcpy_server: scrcpy_server.clone(),
            scrcpy_version: scrcpy_version.clone(),
            max_size: config.max_size,
            max_fps: config.max_fps,
            bitrate: config.bitrate,
            descriptor,
        });
    }
    Ok((backends, present))
}

/// Candidate default paths probed for `scrcpy-server.jar` when neither
/// `--scrcpy-server` nor `SCRCPY_SERVER` is specified.
fn default_scrcpy_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(debug_assertions)]
    {
        // Only probe the relative cargo build tree in debug builds; release
        // binaries must never load a JAR from an untrusted current directory.
        candidates.push(PathBuf::from("target/tools/android/scrcpy-server.jar"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("scrcpy-server.jar"));
        candidates.push(dir.join("scrcpy-server"));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("Resources").join("scrcpy-server.jar"));
        }
    }
    if let Some(data_dir) = user_app_data_dir() {
        candidates.push(data_dir.join("scrcpy-server.jar"));
        candidates.push(data_dir.join("scrcpy-server"));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/opt/homebrew/share/scrcpy/scrcpy-server"));
        candidates.push(PathBuf::from("/usr/local/share/scrcpy/scrcpy-server"));
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            let winget = PathBuf::from(local)
                .join("Microsoft")
                .join("WinGet")
                .join("Packages");
            if let Ok(entries) = std::fs::read_dir(winget) {
                for entry in entries.flatten() {
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("Genymobile.scrcpy")
                        && let Ok(sub) = std::fs::read_dir(entry.path())
                    {
                        for child in sub.flatten() {
                            candidates.push(child.path().join("scrcpy-server"));
                            candidates.push(child.path().join("scrcpy-server.jar"));
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        candidates.push(PathBuf::from("/usr/share/scrcpy/scrcpy-server"));
        candidates.push(PathBuf::from("/usr/local/share/scrcpy/scrcpy-server"));
    }
    candidates
}

fn user_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|dir| PathBuf::from(dir).join("landevicefarm"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("landevicefarm")
            })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("landevicefarm"));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("landevicefarm")
            })
    }
}

/// Resolves the scrcpy-server jar: explicit flag, then `SCRCPY_SERVER`, then
/// bundled/app-data/repo-local defaults (also used by the doctor to check it).
pub(crate) fn scrcpy_server_path(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if let Some(path) = std::env::var_os("SCRCPY_SERVER")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return path;
    }
    let candidates = default_scrcpy_candidates();
    if let Some(found) = candidates.iter().find(|path| path.is_file()) {
        return found.clone();
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("target/tools/android/scrcpy-server.jar"))
}

fn resolve_scrcpy_server(explicit: Option<PathBuf>) -> Result<PathBuf, AgentError> {
    let path = scrcpy_server_path(explicit);
    if !path.is_file() {
        return Err(AgentError::Internal(format!(
            "scrcpy server jar not found at {}; pass --scrcpy-server or set SCRCPY_SERVER=/path/to/scrcpy-server",
            path.display()
        )));
    }
    if let Ok(expected) = std::env::var("SCRCPY_SERVER_SHA256") {
        let expected = expected.trim().to_ascii_lowercase();
        if !expected.is_empty() {
            use sha2::Digest;
            use subtle::ConstantTimeEq;
            let bytes = std::fs::read(&path).map_err(|e| {
                AgentError::Internal(format!("failed to read {}: {e}", path.display()))
            })?;
            let actual = hex::encode(sha2::Sha256::digest(&bytes));
            let ok: bool = actual.as_bytes().ct_eq(expected.as_bytes()).into();
            if !ok {
                return Err(AgentError::Internal(format!(
                    "scrcpy-server SHA-256 mismatch for {} (expected {expected}, got {actual})",
                    path.display()
                )));
            }
        }
    }
    Ok(path)
}

/// Validates a scrcpy version before it is interpolated into a device shell
/// command. The version must be digits separated by dots (e.g. `3.3.1`).
fn validate_scrcpy_version(version: &str) -> Result<(), AgentError> {
    let valid = !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    if valid {
        Ok(())
    } else {
        Err(AgentError::Internal(format!(
            "invalid scrcpy version {version:?}: expected digits separated by dots (e.g. 3.3.1)"
        )))
    }
}

fn resolve_scrcpy_version(
    explicit: Option<String>,
    jar_path: &Path,
) -> Result<String, AgentError> {
    let version = explicit
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("SCRCPY_VERSION")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| detect_scrcpy_version(jar_path))
        .unwrap_or_else(|| DEFAULT_SCRCPY_VERSION.to_string());
    validate_scrcpy_version(&version)?;
    Ok(version)
}

/// Returns `true` for scrcpy 5.x+ servers, which use the 4-byte codec header +
/// Bit-63 `PACKET_FLAG_SESSION` video size packets instead of the 3.x 12-byte
/// codec header.
fn is_scrcpy_v5(version: &str) -> bool {
    version
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 5)
}

/// Reads `classes.dex` from a `scrcpy-server` zip/jar archive and extracts the
/// compiled version string embedded in scrcpy's version-mismatch message
/// (`"The server version (<ver>) does not match the client ("`).
fn detect_scrcpy_version(jar_path: &Path) -> Option<String> {
    let bytes = std::fs::read(jar_path).ok()?;
    let dex = extract_zip_entry(&bytes, b"classes.dex")?;
    const PREFIX: &[u8] = b"The server version (";
    const SUFFIX: &[u8] = b") does not match the client (";
    let start = dex.windows(PREFIX.len()).position(|w| w == PREFIX)? + PREFIX.len();
    let rest = &dex[start..];
    let end = rest.windows(SUFFIX.len()).position(|w| w == SUFFIX)?;
    let version = std::str::from_utf8(&rest[..end]).ok()?.trim();
    validate_scrcpy_version(version).ok()?;
    Some(version.to_string())
}

/// Minimal pure-Rust ZIP central-directory reader for extracting a single
/// stored or DEFLATE-compressed member (such as `classes.dex` in a `.jar`).
fn extract_zip_entry(zip: &[u8], target_name: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;

    if zip.len() < 22 {
        return None;
    }
    let search_from = zip.len().saturating_sub(65_557);
    let eocd_rel = zip[search_from..]
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")?;
    let eocd = search_from + eocd_rel;
    if eocd + 22 > zip.len() {
        return None;
    }
    let cd_size = u32::from_le_bytes(zip[eocd + 12..eocd + 16].try_into().ok()?) as usize;
    let cd_offset = u32::from_le_bytes(zip[eocd + 16..eocd + 20].try_into().ok()?) as usize;
    let cd_end = cd_offset.checked_add(cd_size)?;
    if cd_end > zip.len() {
        return None;
    }

    let mut pos = cd_offset;
    while pos + 46 <= cd_end {
        if &zip[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let method = u16::from_le_bytes(zip[pos + 10..pos + 12].try_into().ok()?);
        let comp_size = u32::from_le_bytes(zip[pos + 20..pos + 24].try_into().ok()?) as usize;
        let name_len = u16::from_le_bytes(zip[pos + 28..pos + 30].try_into().ok()?) as usize;
        let extra_len = u16::from_le_bytes(zip[pos + 30..pos + 32].try_into().ok()?) as usize;
        let comment_len = u16::from_le_bytes(zip[pos + 32..pos + 34].try_into().ok()?) as usize;
        let local_off = u32::from_le_bytes(zip[pos + 42..pos + 46].try_into().ok()?) as usize;
        let name_end = pos + 46 + name_len;
        if name_end > cd_end {
            break;
        }
        if &zip[pos + 46..name_end] == target_name {
            if local_off + 30 > zip.len() || &zip[local_off..local_off + 4] != b"PK\x03\x04" {
                return None;
            }
            let l_name_len =
                u16::from_le_bytes(zip[local_off + 26..local_off + 28].try_into().ok()?) as usize;
            let l_extra_len =
                u16::from_le_bytes(zip[local_off + 28..local_off + 30].try_into().ok()?) as usize;
            let data_start = local_off.checked_add(30 + l_name_len + l_extra_len)?;
            let data_end = data_start.checked_add(comp_size)?;
            if data_end > zip.len() {
                return None;
            }
            let compressed = &zip[data_start..data_end];
            return match method {
                0 => Some(compressed.to_vec()),
                8 => {
                    let mut out = Vec::new();
                    flate2::read::DeflateDecoder::new(compressed)
                        .read_to_end(&mut out)
                        .ok()?;
                    Some(out)
                }
                _ => None,
            };
        }
        pos = name_end + extra_len + comment_len;
    }
    None
}

/// Validates a host-local APK path: absolute, no NUL, `.apk` extension, and
/// an existing regular file no larger than [`MAX_APK_BYTES`].
pub(crate) fn validate_apk_path(path: &Path) -> Result<(), AgentError> {
    validate_apk_path_with_cap(path, MAX_APK_BYTES)
}

/// [`validate_apk_path`] with an explicit size cap so tests need not create a
/// real multi-gigabyte file.
fn validate_apk_path_with_cap(path: &Path, max_bytes: u64) -> Result<(), AgentError> {
    if !path.is_absolute() {
        return Err(AgentError::InvalidPath(
            "APK path must be absolute".to_string(),
        ));
    }
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(AgentError::InvalidPath(
            "APK path must not contain NUL bytes".to_string(),
        ));
    }
    let has_apk_extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("apk"));
    if !has_apk_extension {
        return Err(AgentError::InvalidPath(
            "APK path must end with .apk".to_string(),
        ));
    }
    let canonical = path.canonicalize().map_err(|error| {
        AgentError::InvalidPath(format!(
            "APK path {} is not accessible: {error}",
            path.display()
        ))
    })?;
    let metadata = std::fs::metadata(&canonical).map_err(|error| {
        AgentError::InvalidPath(format!(
            "APK path {} is not accessible: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(AgentError::InvalidPath(format!(
            "APK path {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > max_bytes {
        return Err(AgentError::InvalidPath(format!(
            "APK file {} is larger than the {max_bytes} byte limit",
            path.display()
        )));
    }
    Ok(())
}

impl AndroidBackend {
    /// Associated alias for [`discover`].
    pub fn discover(config: AndroidConfig) -> Result<Vec<AndroidBackend>, AgentError> {
        discover(config)
    }

    /// Validates then installs one APK, bounding the adb call with `timeout`.
    fn install_apk_with_timeout(
        &self,
        apk_path: &Path,
        timeout: Duration,
    ) -> Result<(), AgentError> {
        validate_apk_path(apk_path)?;
        // adb gets the canonical path, so it installs exactly the file that
        // was validated as far as the filesystem allows.
        let canonical = apk_path.canonicalize().map_err(|error| {
            AgentError::InvalidPath(format!(
                "APK path {} is not accessible: {error}",
                apk_path.display()
            ))
        })?;
        self.adb
            .install(&self.descriptor.stable_key, &canonical, timeout)
    }
}

/// Pure descriptor builder from an `AdbDevice` and optional `getprop` values.
struct AndroidDeviceProps {
    device_name: Option<String>,
    market_name: Option<String>,
    model: Option<String>,
    os_version: Option<String>,
}

/// Fetches human-friendly Android device name, marketing name, model, and OS
/// version in a single batched `adb shell` call (falling back to individual
/// `getprop` calls for minimal/fake adb mocks).
fn query_android_device_props(adb: &Adb, serial: &str) -> AndroidDeviceProps {
    let clean = |s: &str| -> Option<String> {
        let t = s.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("null") {
            None
        } else {
            Some(t.to_string())
        }
    };
    let script = concat!(
        "printf 'DN=%s\\n' \"$(settings get global device_name 2>/dev/null)\"; ",
        "printf 'MK=%s\\n' \"$(getprop ro.product.marketname 2>/dev/null)\"; ",
        "printf 'OM=%s\\n' \"$(getprop ro.product.odm.marketname 2>/dev/null)\"; ",
        "printf 'VM=%s\\n' \"$(getprop ro.product.vendor.marketname 2>/dev/null)\"; ",
        "printf 'MD=%s\\n' \"$(getprop ro.product.model 2>/dev/null)\"; ",
        "printf 'OS=%s\\n' \"$(getprop ro.build.version.release 2>/dev/null)\""
    );
    if let Ok(output) = adb.shell(serial, &[script.to_string()])
        && output.contains("MD=")
    {
        let mut device_name = None;
        let mut mk = None;
        let mut om = None;
        let mut vm = None;
        let mut model = None;
        let mut os_version = None;
        for line in output.lines() {
            if let Some(v) = line.strip_prefix("DN=") {
                device_name = clean(v);
            } else if let Some(v) = line.strip_prefix("MK=") {
                mk = clean(v);
            } else if let Some(v) = line.strip_prefix("OM=") {
                om = clean(v);
            } else if let Some(v) = line.strip_prefix("VM=") {
                vm = clean(v);
            } else if let Some(v) = line.strip_prefix("MD=") {
                model = clean(v);
            } else if let Some(v) = line.strip_prefix("OS=") {
                os_version = clean(v);
            }
        }
        return AndroidDeviceProps {
            device_name,
            market_name: mk.or(om).or(vm),
            model,
            os_version,
        };
    }

    // Fallback for test mocks that only recognize single `getprop` calls.
    let model = adb
        .shell(
            serial,
            &["getprop".to_string(), "ro.product.model".to_string()],
        )
        .ok()
        .and_then(|v| clean(&v));
    let os_version = adb
        .shell(
            serial,
            &[
                "getprop".to_string(),
                "ro.build.version.release".to_string(),
            ],
        )
        .ok()
        .and_then(|v| clean(&v));
    AndroidDeviceProps {
        device_name: None,
        market_name: None,
        model,
        os_version,
    }
}

/// Build the agent's [`DeviceDescriptor`] for one discovered Android device.
pub fn descriptor_for(
    device: &AdbDevice,
    getprop_model: Option<&str>,
    os_version: Option<&str>,
) -> DeviceDescriptor {
    descriptor_for_props(device, None, None, getprop_model, os_version)
}

/// Build a human-friendly [`DeviceDescriptor`] preferring the user's Android
/// `device_name` and vendor `marketname` over raw model codes / serials.
pub fn descriptor_for_props(
    device: &AdbDevice,
    device_name: Option<&str>,
    market_name: Option<&str>,
    getprop_model: Option<&str>,
    os_version: Option<&str>,
) -> DeviceDescriptor {
    let clean = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
            .map(str::to_string)
    };
    let raw_model = clean(getprop_model)
        .or_else(|| {
            device
                .model
                .as_deref()
                .map(|m| m.replace('_', " "))
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
        });
    let market = clean(market_name);
    let friendly_model = market.clone().or(raw_model);
    let user_name = clean(device_name).filter(|n| n != &device.serial);
    let name = user_name
        .or_else(|| friendly_model.clone())
        .unwrap_or_else(|| device.serial.clone());
    let platform = if device.serial.starts_with("emulator-") {
        Platform::EmulatorAndroid
    } else {
        Platform::Android
    };
    let os_version = clean(os_version);
    DeviceDescriptor {
        stable_key: device.serial.clone(),
        name,
        platform,
        model: friendly_model,
        os_version,
        capabilities: [
            "screen",
            "input",
            "keys",
            "text",
            "apps",
            "logs",
            "telemetry",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
    }
}

/// Android `input keyevent` keycode for a protocol key.
pub fn key_code(key: Key) -> u32 {
    match key {
        Key::Back => 4,
        Key::Home => 3,
        Key::Recents => 187,
        Key::VolumeUp => 24,
        Key::VolumeDown => 25,
        Key::Power => 26,
        Key::Menu => 82,
        Key::Search => 84,
    }
}

/// Build the `adb shell` argument for `input text`.
///
/// Returns `None` for non-ASCII text, control characters, empty or oversized
/// input. Spaces become `%s` and the argument is single-quoted for the device
/// shell.
pub fn escape_text(text: &str) -> Option<String> {
    if text.is_empty() || text.len() > MAX_TEXT_INPUT_BYTES {
        return None;
    }
    if !text.is_ascii() || text.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        return None;
    }
    let encoded = text.replace(' ', "%s").replace('\'', "'\\''");
    Some(format!("'{encoded}'"))
}

/// Build the `adb shell` arguments for an app launch/terminate command.
pub fn app_args(action: AppAction, bundle_id: &str) -> Option<Vec<String>> {
    if !is_valid_bundle_id(bundle_id) {
        return None;
    }
    Some(match action {
        AppAction::Launch => vec![
            "monkey".to_string(),
            "-p".to_string(),
            bundle_id.to_string(),
            "-c".to_string(),
            "android.intent.category.LAUNCHER".to_string(),
            "1".to_string(),
        ],
        AppAction::Terminate => vec![
            "am".to_string(),
            "force-stop".to_string(),
            bundle_id.to_string(),
        ],
    })
}

/// Encodes one scrcpy `INJECT_TOUCH_EVENT` (32 bytes, big-endian).
pub fn encode_scrcpy_touch(
    action: u8,
    pointer_id: i64,
    x: i32,
    y: i32,
    screen_width: u16,
    screen_height: u16,
    pressure: u16,
) -> [u8; 32] {
    let mut buf = [0u8; 32];
    buf[0] = SCRCPY_MSG_INJECT_TOUCH_EVENT;
    buf[1] = action;
    buf[2..10].copy_from_slice(&pointer_id.to_be_bytes());
    buf[10..14].copy_from_slice(&x.to_be_bytes());
    buf[14..18].copy_from_slice(&y.to_be_bytes());
    buf[18..20].copy_from_slice(&screen_width.to_be_bytes());
    buf[20..22].copy_from_slice(&screen_height.to_be_bytes());
    buf[22..24].copy_from_slice(&pressure.to_be_bytes());
    // action_button (24..28) and buttons (28..32) stay 0 for touch events.
    buf
}

/// Encodes one scrcpy `INJECT_KEYCODE` (14 bytes, big-endian).
pub fn encode_scrcpy_keycode(action: u8, keycode: u32) -> [u8; 14] {
    let mut buf = [0u8; 14];
    buf[0] = SCRCPY_MSG_INJECT_KEYCODE;
    buf[1] = action;
    buf[2..6].copy_from_slice(&keycode.to_be_bytes());
    buf
}

/// Encodes one scrcpy `INJECT_TEXT` (`1 + 4 + len` bytes, big-endian).
pub fn encode_scrcpy_text(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_TEXT_INPUT_BYTES || text.contains('\0') {
        return None;
    }
    let len = u32::try_from(text.len()).ok()?;
    let mut buf = Vec::with_capacity(5 + text.len());
    buf.push(SCRCPY_MSG_INJECT_TEXT);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(text.as_bytes());
    Some(buf)
}

/// Encodes one scrcpy `SET_CLIPBOARD` (`1 + 8 + 1 + 4 + len` bytes, big-endian)
/// with `paste = true` so full UTF-8 (Turkish, emojis, multi-line text) is
/// pasted cleanly into Android's focused input field without `KeyCharacterMap`
/// dropping non-ASCII glyphs.
pub fn encode_scrcpy_set_clipboard(text: &str, paste: bool) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_TEXT_INPUT_BYTES || text.contains('\0') {
        return None;
    }
    let len = u32::try_from(text.len()).ok()?;
    let mut buf = Vec::with_capacity(14 + text.len());
    buf.push(SCRCPY_MSG_SET_CLIPBOARD);
    buf.extend_from_slice(&0u64.to_be_bytes()); // sequence = 0 (no ack required)
    buf.push(u8::from(paste));
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(text.as_bytes());
    Some(buf)
}

/// Translates a viewer input/control frame into real-time scrcpy binary
/// control messages (`Ok(Some(msgs))`), a no-op (`Ok(None)`), or an error
/// (`Err(warning)`). Returns `Ok(None)` for frames that must use `adb`
/// (such as `AppCommand`).
pub fn scrcpy_control_messages(
    frame: &Frame,
    video_width: u32,
    video_height: u32,
) -> Result<Option<Vec<Vec<u8>>>, String> {
    let w16 = u16::try_from(video_width).unwrap_or(u16::MAX);
    let h16 = u16::try_from(video_height).unwrap_or(u16::MAX);
    match frame {
        Frame::InputEvent(event) => {
            if w16 == 0 || h16 == 0 {
                return Ok(None);
            }
            let (x, y) = normalized_to_pixel(event.x, event.y, u32::from(w16), u32::from(h16));
            let pointer_id = if event.pointer_id < 0 {
                SCRCPY_POINTER_ID_GENERIC_FINGER
            } else {
                i64::from(event.pointer_id)
            };
            match event.kind {
                InputKind::Down => Ok(Some(vec![
                    encode_scrcpy_touch(0, pointer_id, x as i32, y as i32, w16, h16, 0xFFFF)
                        .to_vec(),
                ])),
                InputKind::Move => Ok(Some(vec![
                    encode_scrcpy_touch(2, pointer_id, x as i32, y as i32, w16, h16, 0xFFFF)
                        .to_vec(),
                ])),
                InputKind::Up => Ok(Some(vec![
                    encode_scrcpy_touch(1, pointer_id, x as i32, y as i32, w16, h16, 0).to_vec(),
                ])),
                InputKind::Tap => Ok(Some(vec![
                    encode_scrcpy_touch(0, pointer_id, x as i32, y as i32, w16, h16, 0xFFFF)
                        .to_vec(),
                    encode_scrcpy_touch(1, pointer_id, x as i32, y as i32, w16, h16, 0).to_vec(),
                ])),
                InputKind::Key => Err(
                    "pointer input kind Key is unsupported; send a KeyEvent instead".to_string(),
                ),
            }
        }
        Frame::KeyEvent(key) => {
            let code = key_code(*key);
            Ok(Some(vec![
                encode_scrcpy_keycode(0, code).to_vec(),
                encode_scrcpy_keycode(1, code).to_vec(),
            ]))
        }
        Frame::TextInput(text) => {
            let needs_clipboard =
                !text.is_ascii() || text.bytes().any(|b| b < 0x20 || b == 0x7f);
            let encoded = if needs_clipboard {
                encode_scrcpy_set_clipboard(text, true)
            } else {
                encode_scrcpy_text(text)
            };
            match encoded {
                Some(msg) => Ok(Some(vec![msg])),
                None => Err("text input ignored: empty, NUL, or exceeds byte cap".to_string()),
            }
        }
        Frame::KeyframeReq => Ok(Some(vec![vec![SCRCPY_MSG_RESET_VIDEO]])),
        _ => Ok(None),
    }
}

/// Splits one complete Annex-B frame payload into NAL units (start codes
/// stripped), emitting the final NAL immediately with zero wait for the next
/// frame's start code.
pub fn split_framed_annexb_nals(payload: &[u8]) -> Vec<device_log_util::NalUnit> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= payload.len() {
        if payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 1 {
            let start = if i > 0 && payload[i - 1] == 0 {
                i - 1
            } else {
                i
            };
            starts.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, &(_, payload_start)) in starts.iter().enumerate() {
        let end = starts
            .get(idx + 1)
            .map_or(payload.len(), |&(next_start, _)| next_start);
        if payload_start < end {
            let data = payload[payload_start..end].to_vec();
            let is_keyframe = data.first().is_some_and(|byte| byte & 0x1F == 5);
            out.push(device_log_util::NalUnit { data, is_keyframe });
        }
    }
    out
}

/// Gesture state tracked across `InputEvent` frames.
#[derive(Debug, Default)]
pub struct GestureState {
    active: Option<ActiveGesture>,
    ignored_pointers: HashSet<i32>,
}

#[derive(Debug)]
struct ActiveGesture {
    pointer_id: i32,
    from: (u32, u32),
    started: std::time::Instant,
}

/// Translate an inbound frame into `adb shell` arguments.
///
/// `Ok(Some(args))` is a shell command to run, `Ok(None)` means the frame is
/// ignored, and `Err(warning)` is a warning log line for the viewer.
pub fn input_args_for_frame(
    frame: &Frame,
    screen_width: u32,
    screen_height: u32,
    gesture: &mut GestureState,
) -> Result<Option<Vec<String>>, String> {
    match frame {
        Frame::InputEvent(event) => match event.kind {
            InputKind::Tap => {
                let (x, y) = normalized_to_pixel(event.x, event.y, screen_width, screen_height);
                Ok(Some(tap_args(x, y)))
            }
            InputKind::Down => {
                let (x, y) = normalized_to_pixel(event.x, event.y, screen_width, screen_height);
                if let Some(active) = &gesture.active {
                    let fresh = active.started.elapsed() < Duration::from_secs(5);
                    if active.pointer_id != event.pointer_id && fresh {
                        gesture.ignored_pointers.insert(event.pointer_id);
                        return Ok(None);
                    }
                }
                gesture.ignored_pointers.remove(&event.pointer_id);
                gesture.active = Some(ActiveGesture {
                    pointer_id: event.pointer_id,
                    from: (x, y),
                    started: Instant::now(),
                });
                Ok(None)
            }
            InputKind::Move => Ok(None),
            InputKind::Up => {
                if gesture.ignored_pointers.remove(&event.pointer_id) {
                    return Ok(None);
                }
                let (x, y) = normalized_to_pixel(event.x, event.y, screen_width, screen_height);
                let Some(active) = gesture.active.take() else {
                    return Ok(Some(tap_args(x, y)));
                };
                if active.pointer_id != event.pointer_id {
                    gesture.active = Some(active);
                    return Ok(None);
                }
                let dx = i64::from(x) - i64::from(active.from.0);
                let dy = i64::from(y) - i64::from(active.from.1);
                let distance_sq = (dx * dx + dy * dy) as u64;
                let elapsed_ms = active.started.elapsed().as_millis();
                let slop_sq = u64::from(TAP_SLOP_PX) * u64::from(TAP_SLOP_PX);
                if distance_sq >= slop_sq || elapsed_ms >= TAP_MAX_DURATION_MS {
                    let duration = elapsed_ms.clamp(
                        u128::from(SWIPE_MIN_DURATION_MS),
                        u128::from(SWIPE_MAX_DURATION_MS),
                    ) as u32;
                    Ok(Some(swipe_args(active.from, (x, y), duration)))
                } else {
                    Ok(Some(tap_args(x, y)))
                }
            }
            InputKind::Key => {
                Err("pointer input kind Key is unsupported; send a KeyEvent instead".to_string())
            }
        },
        Frame::KeyEvent(key) => Ok(Some(vec![
            "input".to_string(),
            "keyevent".to_string(),
            key_code(*key).to_string(),
        ])),
        Frame::TextInput(text) => match escape_text(text) {
            Some(escaped) => Ok(Some(vec!["input".to_string(), "text".to_string(), escaped])),
            None => Err(
                "text input ignored: non-ASCII or control characters are not supported".to_string(),
            ),
        },
        Frame::AppCommand { action, bundle_id } => match app_args(*action, bundle_id) {
            Some(args) => Ok(Some(args)),
            None => Err(format!(
                "app command ignored: invalid bundle id {bundle_id:?}"
            )),
        },
        Frame::KeyframeReq => {
            tracing::debug!("keyframe request is a no-op; scrcpy sends periodic IDRs");
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// Resolves the display geometry after an SPS arrived.
///
/// `display` is the current display geometry (the coordinate space input
/// uses), `sps` the size parsed from the encoded stream and `max_size` the
/// scrcpy scaling cap. Without scaling the SPS is the display size, so it is
/// adopted as-is. With scaling the SPS is the encoded size and only its
/// orientation is trustworthy: the display dimensions are swapped when the
/// orientation differs. Returns `None` when the geometry did not change.
pub fn resolve_rotation(display: (u32, u32), sps: (u32, u32), max_size: u32) -> Option<(u32, u32)> {
    if display.0 == 0 || display.1 == 0 || sps.0 == 0 || sps.1 == 0 {
        return None;
    }
    if max_size == 0 {
        return (sps != display).then_some(sps);
    }
    let display_landscape = display.0 > display.1;
    let sps_landscape = sps.0 > sps.1;
    if display_landscape == sps_landscape {
        return None;
    }
    Some((display.1, display.0))
}

fn normalized_to_pixel(x: f32, y: f32, width: u32, height: u32) -> (u32, u32) {
    let max_x = width.saturating_sub(1) as f32;
    let max_y = height.saturating_sub(1) as f32;
    let clamp = |value: f32| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    (
        (clamp(x) * max_x).round() as u32,
        (clamp(y) * max_y).round() as u32,
    )
}

fn tap_args(x: u32, y: u32) -> Vec<String> {
    vec![
        "input".to_string(),
        "tap".to_string(),
        x.to_string(),
        y.to_string(),
    ]
}

fn swipe_args(from: (u32, u32), to: (u32, u32), duration_ms: u32) -> Vec<String> {
    vec![
        "input".to_string(),
        "swipe".to_string(),
        from.0.to_string(),
        from.1.to_string(),
        to.0.to_string(),
        to.1.to_string(),
        duration_ms.to_string(),
    ]
}

/// Parse `wm size` output, preferring an override size.
pub fn parse_wm_size(output: &str) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut overridden = None;
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Override size:") {
            overridden = parse_dimensions(rest).or(overridden);
        } else if let Some(rest) = line.strip_prefix("Physical size:") {
            physical = parse_dimensions(rest).or(physical);
        }
    }
    overridden.or(physical)
}

fn parse_dimensions(value: &str) -> Option<(u32, u32)> {
    let (width, height) = value.trim().split_once('x')?;
    Some((
        width.trim().parse::<u32>().ok()?,
        height.trim().parse::<u32>().ok()?,
    ))
}

/// Parse `wm density` output, preferring an override density.
pub fn parse_wm_density(output: &str) -> Option<u32> {
    let mut physical = None;
    let mut overridden = None;
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Override density:") {
            overridden = rest.trim().parse::<u32>().ok().or(overridden);
        } else if let Some(rest) = line.strip_prefix("Physical density:") {
            physical = rest.trim().parse::<u32>().ok().or(physical);
        }
    }
    overridden.or(physical)
}

/// Parse battery level (0..1) and temperature (°C) from `dumpsys battery`.
pub fn parse_dumpsys_battery(output: &str) -> (Option<f32>, Option<f32>) {
    let mut level: Option<f32> = None;
    let mut scale: Option<f32> = None;
    let mut temperature: Option<f32> = None;
    for line in output.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("level") {
            level = value.parse::<f32>().ok();
        } else if key.eq_ignore_ascii_case("scale") {
            scale = value.parse::<f32>().ok();
        } else if key.eq_ignore_ascii_case("temperature") {
            temperature = value.parse::<f32>().ok().map(|value| value / 10.0);
        }
    }
    let battery = level.map(|level| {
        let scale = scale.unwrap_or(100.0);
        if scale > 0.0 {
            (level / scale).clamp(0.0, 1.0)
        } else {
            (level / 100.0).clamp(0.0, 1.0)
        }
    });
    (battery, temperature)
}

impl DeviceBackend for AndroidBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        self.descriptor.clone()
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE_CAPACITY);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let spec = SessionSpec {
            adb: self.adb.clone(),
            serial: self.descriptor.stable_key.clone(),
            device_id: device_id.to_string(),
            session_id: session_id.to_string(),
            scrcpy_server: self.scrcpy_server.clone(),
            scrcpy_version: self.scrcpy_version.clone(),
            max_size: self.max_size,
            max_fps: self.max_fps,
            bitrate: self.bitrate,
        };
        tokio::spawn(run_session(spec, outbound_tx, inbound_rx, cancel_rx));
        DeviceSession {
            outbound: outbound_rx,
            inbound: inbound_tx,
            cancel: cancel_tx,
        }
    }

    fn install_apk(&self, apk_path: &Path) -> Result<(), AgentError> {
        self.install_apk_with_timeout(apk_path, INSTALL_TIMEOUT)
    }
}

struct SessionSpec {
    adb: Adb,
    serial: String,
    device_id: String,
    session_id: String,
    scrcpy_server: PathBuf,
    scrcpy_version: String,
    max_size: u32,
    max_fps: u32,
    bitrate: u32,
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AgentError::Internal(format!("adb task failed: {error}")))?
}

/// Reads exactly `dst.len()` bytes, consuming any already-buffered bytes in
/// `prefetched` before reading the remainder from `stream`.
async fn read_exact_with_prefetch(
    prefetched: &mut Vec<u8>,
    stream: &mut TcpStream,
    dst: &mut [u8],
) -> std::io::Result<()> {
    if prefetched.is_empty() {
        stream.read_exact(dst).await?;
        return Ok(());
    }
    let take = prefetched.len().min(dst.len());
    dst[..take].copy_from_slice(&prefetched[..take]);
    prefetched.drain(..take);
    if take < dst.len() {
        stream.read_exact(&mut dst[take..]).await?;
    }
    Ok(())
}

/// Executes a whitelisted [`DevSettingAction`] over `adb shell` against
/// `serial` and returns `(ok, summary_message, updated_values)`.
fn execute_dev_setting(
    adb: &Adb,
    serial: &str,
    action: DevSettingAction,
) -> (bool, String, Vec<DevSettingValue>) {
    match action {
        DevSettingAction::Read => {
            let values = read_all_dev_settings(adb, serial);
            (true, "Settings loaded from device".to_string(), values)
        }
        DevSettingAction::Set { key, value } => {
            let Some(entry) = dev_settings::entry(&key) else {
                return (
                    false,
                    format!("Unknown developer setting: {key}"),
                    Vec::new(),
                );
            };
            if !entry.writable() {
                return (
                    false,
                    format!("{} is read-only on this host", entry.label),
                    vec![DevSettingValue {
                        key: entry.key.to_string(),
                        value: read_one_dev_setting(adb, serial, entry),
                    }],
                );
            }
            if !entry.allows(&value) {
                return (
                    false,
                    format!("Unsupported value {value:?} for {}", entry.label),
                    vec![DevSettingValue {
                        key: entry.key.to_string(),
                        value: read_one_dev_setting(adb, serial, entry),
                    }],
                );
            }
            match write_one_dev_setting(adb, serial, entry, &value) {
                Ok(()) => {
                    let label = entry.value_label(&value);
                    (
                        true,
                        format!("{}: {label}", entry.label),
                        vec![DevSettingValue {
                            key: entry.key.to_string(),
                            value: Some(value),
                        }],
                    )
                }
                Err(err) => {
                    let actual = read_one_dev_setting(adb, serial, entry);
                    (
                        false,
                        format!("{}: {err}", entry.label),
                        vec![DevSettingValue {
                            key: entry.key.to_string(),
                            value: actual,
                        }],
                    )
                }
            }
        }
        DevSettingAction::QaPreset => {
            let mut script_parts = Vec::new();
            let mut applied = 0usize;
            for entry in dev_settings::CATALOG {
                if let Some(qa_val) = entry.qa_value {
                    applied += 1;
                    for argv in entry.write_argv {
                        script_parts.push(shell_cmd_line(argv, Some(qa_val)));
                    }
                }
            }
            let res = run_shell_script(adb, serial, &script_parts.join(" ; "));
            let values = read_all_dev_settings(adb, serial);
            match res {
                Ok(()) => (true, format!("QA preset applied ({applied} settings)"), values),
                Err(err) => (false, err, values),
            }
        }
        DevSettingAction::Reset => {
            let mut script_parts = Vec::new();
            let mut reset_count = 0usize;
            for entry in dev_settings::CATALOG {
                if !entry.writable() {
                    continue;
                }
                reset_count += 1;
                if let Some(reset_argv) = entry.reset_argv {
                    script_parts.push(shell_cmd_line(reset_argv, None));
                } else {
                    for argv in entry.write_argv {
                        script_parts.push(shell_cmd_line(argv, Some(entry.default_value)));
                    }
                }
            }
            let res = run_shell_script(adb, serial, &script_parts.join(" ; "));
            let values = read_all_dev_settings(adb, serial);
            match res {
                Ok(()) => (
                    true,
                    format!("Reset {reset_count} settings to defaults"),
                    values,
                ),
                Err(err) => (false, err, values),
            }
        }
    }
}

/// Reads every whitelisted Android developer setting in **one** batched
/// `adb shell` invocation (~80 ms instead of 12 sequential subprocess spawns).
fn read_all_dev_settings(adb: &Adb, serial: &str) -> Vec<DevSettingValue> {
    let mut script = String::new();
    for entry in dev_settings::CATALOG {
        let cmd = shell_cmd_line(entry.read_argv, None);
        script.push_str("printf '__OD_%s__\\n' ");
        script.push_str(entry.key);
        script.push_str("; ");
        script.push_str(&cmd);
        script.push_str("; ");
    }
    let Ok(output) = adb.shell(serial, &[script]) else {
        // Fallback to individual reads if the batched command failed.
        return dev_settings::CATALOG
            .iter()
            .map(|entry| DevSettingValue {
                key: entry.key.to_string(),
                value: read_one_dev_setting(adb, serial, entry),
            })
            .collect();
    };
    let mut sections: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut current_key: Option<String> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("__OD_")
            && let Some(key) = rest.strip_suffix("__")
        {
            current_key = Some(key.to_string());
            sections.entry(key.to_string()).or_default();
            continue;
        }
        if let Some(key) = &current_key {
            let buf = sections.entry(key.clone()).or_default();
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
    }
    dev_settings::CATALOG
        .iter()
        .map(|entry| {
            let value = sections.get(entry.key).and_then(|raw| {
                if entry.key == "display_density" {
                    parse_wm_density_reading(raw)
                        .and_then(|num| dev_settings::canonical_value(entry, &num))
                } else {
                    dev_settings::canonical_value(entry, raw)
                }
            });
            DevSettingValue {
                key: entry.key.to_string(),
                value,
            }
        })
        .collect()
}

fn read_one_dev_setting(adb: &Adb, serial: &str, entry: &DevSettingEntry) -> Option<String> {
    let args: Vec<String> = entry
        .read_argv
        .iter()
        .skip_while(|a| **a == "shell")
        .map(|a| (*a).to_string())
        .collect();
    let raw = adb.shell(serial, &args).ok()?;
    if entry.key == "display_density" {
        return parse_wm_density_reading(&raw)
            .and_then(|num| dev_settings::canonical_value(entry, &num));
    }
    dev_settings::canonical_value(entry, &raw)
}

fn parse_wm_density_reading(raw: &str) -> Option<String> {
    let mut physical = None;
    let mut override_val = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override density:") {
            let v = rest.trim();
            if !v.is_empty() {
                override_val = Some(v.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("Physical density:") {
            let v = rest.trim();
            if !v.is_empty() {
                physical = Some(v.to_string());
            }
        }
    }
    override_val.or(physical).or_else(|| {
        let t = raw.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

fn shell_cmd_line(argv: &[&str], value: Option<&str>) -> String {
    argv.iter()
        .skip_while(|a| **a == "shell")
        .map(|a| match (value, *a) {
            (Some(v), "{value}") => v,
            _ => *a,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn write_one_dev_setting(
    adb: &Adb,
    serial: &str,
    entry: &DevSettingEntry,
    value: &str,
) -> Result<(), String> {
    if entry.write_argv.len() == 1 {
        let args: Vec<String> = entry.write_argv[0]
            .iter()
            .skip_while(|a| **a == "shell")
            .map(|a| if *a == "{value}" { value.to_string() } else { (*a).to_string() })
            .collect();
        return adb.shell(serial, &args).map(|_| ()).map_err(format_adb_dev_err);
    }
    let script = entry
        .write_argv
        .iter()
        .map(|argv| shell_cmd_line(argv, Some(value)))
        .collect::<Vec<_>>()
        .join(" && ");
    run_shell_script(adb, serial, &script)
}

fn run_shell_script(adb: &Adb, serial: &str, script: &str) -> Result<(), String> {
    adb.shell(serial, &[script.to_string()])
        .map(|_| ())
        .map_err(format_adb_dev_err)
}

fn format_adb_dev_err(e: AgentError) -> String {
    let msg = e.to_string();
    if msg.contains("WRITE_SECURE_SETTINGS") || msg.contains("SecurityException") {
        "permission denied (enable 'USB debugging (Security settings)' on device)".to_string()
    } else {
        msg
    }
}

async fn send_frame_or_cancel(
    outbound: &mpsc::Sender<Frame>,
    cancel_rx: &mut oneshot::Receiver<()>,
    frame: Frame,
) -> bool {
    tokio::select! {
        _ = &mut *cancel_rx => false,
        result = outbound.send(frame) => result.is_ok(),
    }
}

struct SessionResources {
    adb: Adb,
    serial: String,
    forward_port: Option<u16>,
    server_child: Option<Child>,
    log_task: Option<tokio::task::JoinHandle<()>>,
    input_task: Option<tokio::task::JoinHandle<()>>,
    telemetry_task: Option<tokio::task::JoinHandle<()>>,
    control_drain_task: Option<tokio::task::JoinHandle<()>>,
}

impl SessionResources {
    fn new(adb: Adb, serial: String) -> Self {
        Self {
            adb,
            serial,
            forward_port: None,
            server_child: None,
            log_task: None,
            input_task: None,
            telemetry_task: None,
            control_drain_task: None,
        }
    }
}

impl Drop for SessionResources {
    fn drop(&mut self) {
        for task in [
            self.log_task.take(),
            self.input_task.take(),
            self.telemetry_task.take(),
            self.control_drain_task.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        if let Some(mut child) = self.server_child.take() {
            let _ = child.start_kill();
        }
        if let Some(port) = self.forward_port.take() {
            self.adb.remove_forward(&self.serial, port);
        }
    }
}

enum Readiness {
    Ready,
    Cancelled,
    TimedOut,
}

async fn wait_for_scrcpy_socket(
    adb: &Adb,
    serial: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
    deadline: Instant,
) -> Readiness {
    loop {
        if Instant::now() >= deadline {
            return Readiness::TimedOut;
        }
        let adb_probe = adb.clone();
        let serial_probe = serial.to_string();
        let mut probe = tokio::task::spawn_blocking(move || {
            adb_probe.shell(
                &serial_probe,
                &["cat".to_string(), "/proc/net/unix".to_string()],
            )
        });
        let output = tokio::select! {
            _ = &mut *cancel_rx => return Readiness::Cancelled,
            result = &mut probe => result.ok().and_then(|result| result.ok()),
        };
        if output.is_some_and(|output| output.lines().any(|line| line.contains("@scrcpy"))) {
            return Readiness::Ready;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Readiness::TimedOut;
        }
        tokio::select! {
            _ = &mut *cancel_rx => return Readiness::Cancelled,
            _ = tokio::time::sleep(remaining.min(Duration::from_millis(50))) => {}
        }
    }
}

enum ConnectOutcome {
    Connected(TcpStream),
    Cancelled,
    Deadline,
}

async fn connect_stream(
    port: u16,
    cancel_rx: &mut oneshot::Receiver<()>,
    deadline: Instant,
) -> ConnectOutcome {
    let deadline_tokio = tokio::time::Instant::from_std(deadline);
    loop {
        if Instant::now() >= deadline {
            return ConnectOutcome::Deadline;
        }
        let mut connect = Box::pin(TcpStream::connect(("127.0.0.1", port)));
        tokio::select! {
            _ = &mut *cancel_rx => return ConnectOutcome::Cancelled,
            result = &mut connect => {
                if let Ok(stream) = result {
                    let _ = stream.set_nodelay(true);
                    return ConnectOutcome::Connected(stream);
                }
            }
            _ = tokio::time::sleep_until(deadline_tokio) => return ConnectOutcome::Deadline,
        }
        tokio::select! {
            _ = &mut *cancel_rx => return ConnectOutcome::Cancelled,
            _ = tokio::time::sleep_until(deadline_tokio) => return ConnectOutcome::Deadline,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

async fn run_session(
    spec: SessionSpec,
    outbound: mpsc::Sender<Frame>,
    inbound: mpsc::Receiver<Frame>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let SessionSpec {
        adb,
        serial,
        device_id,
        session_id,
        scrcpy_server,
        scrcpy_version,
        max_size,
        max_fps,
        bitrate,
    } = spec;
    let mut resources = SessionResources::new(adb.clone(), serial.clone());

    let outcome: Result<(), AgentError> = async {
        // Defensive re-check at the interpolation point (discover validates too).
        validate_scrcpy_version(&scrcpy_version)?;
        let adb_geometry = adb.clone();
        let serial_geometry = serial.clone();
        let (width, height, _density) = run_blocking(move || {
            let size_output = adb_geometry.shell(
                &serial_geometry,
                &["wm".to_string(), "size".to_string()],
            )?;
            let density_output = adb_geometry.shell(
                &serial_geometry,
                &["wm".to_string(), "density".to_string()],
            )?;
            let (width, height) = parse_wm_size(&size_output)
                .unwrap_or((DEFAULT_SCREEN_WIDTH, DEFAULT_SCREEN_HEIGHT));
            let density = parse_wm_density(&density_output).unwrap_or(DEFAULT_DENSITY);
            Ok((width, height, density))
        })
        .await?;

        let stream_info = StreamInfo {
            device_id: device_id.clone(),
            session_id: session_id.clone(),
            screen_width: width,
            screen_height: height,
            codec: None,
        };
        // Shared with the input worker: the video loop updates it when the
        // device rotates so taps keep using the current geometry.
        let geometry = ScreenGeometry::new(width, height);
        if outbound.send(Frame::StreamInfo(stream_info)).await.is_err() {
            return Ok(());
        }

        let adb_push = adb.clone();
        let serial_push = serial.clone();
        let jar_path = scrcpy_server.clone();
        run_blocking(move || adb_push.push(&serial_push, &jar_path, SCRCPY_REMOTE_PATH)).await?;

        let adb_forward = adb.clone();
        let serial_forward = serial.clone();
        let port =
            run_blocking(move || adb_forward.forward_tcp(&serial_forward, SCRCPY_SOCKET)).await?;
        resources.forward_port = Some(port);

        let scrcpy_v5 = is_scrcpy_v5(&scrcpy_version);
        let mut server_command = Command::new(&adb.program);
        server_command
            .arg("-s")
            .arg(&serial)
            .arg("shell")
            .arg(format!("CLASSPATH={SCRCPY_REMOTE_PATH}"))
            .arg("app_process")
            .arg("/")
            .arg("com.genymobile.scrcpy.Server")
            .arg(&scrcpy_version)
            .arg("tunnel_forward=true")
            .arg("audio=false")
            .arg("control=true")
            .arg("cleanup=true")
            .arg("raw_stream=false")
            .arg("send_dummy_byte=true")
            .arg("send_device_meta=false");
        if !scrcpy_v5 {
            server_command.arg("send_codec_meta=true");
        }
        server_command
            .arg("send_frame_meta=true")
            .arg("video_codec_options=i-frame-interval=1")
            .arg(format!("max_size={max_size}"))
            .arg(format!("max_fps={max_fps}"))
            .arg(format!("video_bit_rate={bitrate}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = server_command.spawn().map_err(|error| {
            AgentError::Internal(format!("failed to spawn adb shell scrcpy server: {error}"))
        })?;
        resources.server_child = Some(child);

        let startup_deadline = Instant::now() + STARTUP_DEADLINE;
        match wait_for_scrcpy_socket(&adb, &serial, &mut cancel_rx, startup_deadline).await {
            Readiness::Ready => {}
            Readiness::Cancelled => return Ok(()),
            Readiness::TimedOut => {
                tracing::warn!(
                    serial = %serial,
                    "scrcpy socket did not become ready before deadline"
                );
                return Err(AgentError::Internal(
                    "scrcpy server socket was not ready before deadline".to_string(),
                ));
            }
        }
        // Connect the video socket first. Per scrcpy's `tunnel_forward=true`
        // handshake (`send_dummy_byte=true`), the server writes a 1-byte `0x00`
        // readiness marker before accepting the control socket, so an early
        // `adb forward` EOF can be retried cleanly before opening control.
        let mut stream = match connect_stream(port, &mut cancel_rx, startup_deadline).await {
            ConnectOutcome::Connected(stream) => stream,
            ConnectOutcome::Cancelled => return Ok(()),
            ConnectOutcome::Deadline => {
                tracing::warn!(
                    serial = %serial,
                    port,
                    "failed to connect to forwarded scrcpy port before deadline"
                );
                return Err(AgentError::Internal(format!(
                    "failed to connect to forwarded scrcpy port {port} before deadline"
                )));
            }
        };
        let mut pending_control: Option<TcpStream> = None;
        let mut saw_dummy_byte = false;
        let video_geometry = ScreenGeometry::new(width, height);
        let (control_tx, mut control_rx) = oneshot::channel::<OwnedWriteHalf>();
        let mut control_tx = Some(control_tx);

        let mut logcat_command = Command::new(&adb.program);
        let logcat_args = exec_args(
            &serial,
            &[
                "logcat".to_string(),
                "-v".to_string(),
                "brief".to_string(),
                "-T".to_string(),
                "1".to_string(),
            ],
        );
        logcat_command
            .args(&logcat_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match logcat_command.spawn() {
            Ok(mut log_child) => {
                if let Some(stdout) = log_child.stdout.take() {
                    let log_outbound = outbound.clone();
                    resources.log_task = Some(tokio::spawn(async move {
                        let mut reader = BoundedLineReader::new(stdout, LOG_SOURCE_MAX_LINE_BYTES);
                        let mut limiter = LogRateLimiter::new(LOG_LINES_PER_SECOND);
                        while let Ok(Some(raw)) = reader.next_line().await {
                            let Some(line) = sanitize_log_line(&raw) else {
                                continue;
                            };
                            if !limiter.allow() {
                                continue;
                            }
                            match log_outbound.try_send(Frame::DeviceLog(line)) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                            }
                        }
                        let _ = log_child.kill().await;
                    }));
                } else {
                    let _ = log_child.kill().await;
                }
            }
            Err(error) => {
                tracing::warn!(serial = %serial, error = %error, "failed to start adb logcat");
            }
        }

        let (inbound_closed_tx, mut inbound_closed_rx) = oneshot::channel::<()>();
        let input_adb = adb.clone();
        let input_serial = serial.clone();
        let input_outbound = outbound.clone();
        let input_geometry = geometry.clone();
        let input_video_geometry = video_geometry.clone();
        let input_bitrate = bitrate;
        let input_max_fps = max_fps;
        resources.input_task = Some(tokio::spawn(async move {
            let mut gesture = GestureState::default();
            let mut inbound = inbound;
            let mut control_writer: Option<OwnedWriteHalf> = None;
            let mut control_channel_open = true;
            let install_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
            loop {
                let Some(frame) = inbound.recv().await else {
                    let _ = inbound_closed_tx.send(());
                    break;
                };
                if control_channel_open {
                    match control_rx.try_recv() {
                        Ok(writer) => {
                            control_writer = Some(writer);
                            control_channel_open = false;
                        }
                        Err(oneshot::error::TryRecvError::Closed) => {
                            control_channel_open = false;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                }
                // The scrcpy encoder is configured once at spawn, so viewer
                // stats cannot retarget bitrate/fps dynamically. Report the
                // fixed target honestly instead of pretending to adapt.
                if let Frame::ControlFrame(_) = &frame {
                    if let Some(ControlMsg::ViewerStats(stats)) = frame.decode_control() {
                        tracing::debug!(
                            decode_queue = stats.decode_queue,
                            delay_ms = stats.queue_delay_ms,
                            dropped = stats.dropped_frames,
                            fps_x100 = stats.rendered_fps_x100,
                            "android viewer stats (encoder is fixed)"
                        );
                        let hint = EncoderHint {
                            target_bitrate_bps: input_bitrate,
                            max_fps: u16::try_from(input_max_fps).unwrap_or(u16::MAX),
                            force_idr: false,
                            fps_applied: false,
                            bitrate_applied: false,
                            reason: HintReason::Unsupported,
                        };
                        let _ =
                            input_outbound.try_send(Frame::control(ControlMsg::EncoderHint(hint)));
                        continue;
                    }
                    if let Some(ControlMsg::DevSettingRequest { request_id, action }) =
                        frame.decode_control()
                    {
                        let adb_bin = input_adb.clone();
                        let serial = input_serial.clone();
                        let out = input_outbound.clone();
                        tokio::spawn(async move {
                            let (ok, message, values) = tokio::task::spawn_blocking(move || {
                                execute_dev_setting(&adb_bin, &serial, action)
                            })
                            .await
                            .unwrap_or_else(|e| {
                                (false, format!("developer settings task failed: {e}"), Vec::new())
                            });
                            let _ = out
                                .send(Frame::control(ControlMsg::DevSettingResult {
                                    request_id,
                                    ok,
                                    message,
                                    values,
                                }))
                                .await;
                        });
                        continue;
                    }
                    if let Some(ControlMsg::InstallAppRequest {
                        request_id,
                        path,
                        filename,
                    }) = frame.decode_control()
                    {
                        let adb_bin = input_adb.clone();
                        let serial = input_serial.clone();
                        let out = input_outbound.clone();
                        let lock = std::sync::Arc::clone(&install_lock);
                        tokio::spawn(async move {
                            let _guard = lock.lock().await;
                            let res = tokio::task::spawn_blocking(move || {
                                let canonical = match crate::validate_staged_package_path(
                                    Path::new(&path),
                                    "apk",
                                ) {
                                    Ok(p) => p,
                                    Err(err) => return (false, format!("invalid APK path: {err}")),
                                };
                                match adb_bin.install(&serial, &canonical, INSTALL_TIMEOUT) {
                                    Ok(()) => (true, format!("Installed {filename}")),
                                    Err(err) => (false, format!("adb install failed: {err}")),
                                }
                            })
                            .await
                            .unwrap_or_else(|e| (false, format!("install task failed: {e}")));
                            let _ = out
                                .send(Frame::control(ControlMsg::InstallAppResult {
                                    request_id,
                                    ok: res.0,
                                    message: res.1,
                                }))
                                .await;
                        });
                        continue;
                    }
                }
                // Fast path: real-time scrcpy binary control socket (<2 ms
                // Down/Move/Up touch, keys, UTF-8 text, and RESET_VIDEO IDR).
                if let Some(writer) = control_writer.as_mut()
                    && !matches!(frame, Frame::AppCommand { .. })
                {
                    let (vw, vh) = input_video_geometry.get();
                    match scrcpy_control_messages(&frame, vw, vh) {
                        Ok(Some(messages)) => {
                            let mut failed = false;
                            for msg in messages {
                                if let Err(error) = writer.write_all(&msg).await {
                                    tracing::warn!(
                                        serial = %input_serial,
                                        %error,
                                        "scrcpy control write failed; falling back to adb shell"
                                    );
                                    failed = true;
                                    break;
                                }
                            }
                            if !failed {
                                continue;
                            }
                            control_writer = None;
                        }
                        Ok(None) => continue,
                        Err(warning) => {
                            let line = format!("warning: {warning}");
                            if let Some(line) = sanitize_log_line(&line) {
                                let _ = input_outbound.try_send(Frame::DeviceLog(line));
                            }
                            continue;
                        }
                    }
                }
                // Fallback path: adb shell (AppCommand, or raw-stream mode).
                // Read the geometry per command: a rotation may have arrived
                // while this frame was queued.
                let (width, height) = input_geometry.get();
                match input_args_for_frame(&frame, width, height, &mut gesture) {
                    Ok(Some(args)) => {
                        let adb_input = input_adb.clone();
                        let serial_input = input_serial.clone();
                        match tokio::task::spawn_blocking(move || {
                            adb_input.shell(&serial_input, &args)
                        })
                        .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(
                                    serial = %input_serial,
                                    error = %error,
                                    "android input command failed"
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    serial = %input_serial,
                                    error = %error,
                                    "android input task failed"
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(warning) => {
                        let line = format!("warning: {warning}");
                        if let Some(line) = sanitize_log_line(&line) {
                            let _ = input_outbound.try_send(Frame::DeviceLog(line));
                        }
                    }
                }
            }
        }));

        let telemetry_adb = adb.clone();
        let telemetry_serial = serial.clone();
        let telemetry_outbound = outbound.clone();
        let telemetry_device_id = device_id.clone();
        resources.telemetry_task = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(TELEMETRY_INTERVAL_SECS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let adb_poll = telemetry_adb.clone();
                let serial_poll = telemetry_serial.clone();
                let parsed = match tokio::task::spawn_blocking(move || {
                    let output = adb_poll.shell(
                        &serial_poll,
                        &["dumpsys".to_string(), "battery".to_string()],
                    )?;
                    Ok::<_, AgentError>(parse_dumpsys_battery(&output))
                })
                .await
                {
                    Ok(Ok(parsed)) => parsed,
                    Ok(Err(error)) => {
                        tracing::debug!(
                            serial = %telemetry_serial,
                            error = %error,
                            "android telemetry poll failed"
                        );
                        continue;
                    }
                    Err(error) => {
                        tracing::debug!(
                            serial = %telemetry_serial,
                            error = %error,
                            "android telemetry task failed"
                        );
                        continue;
                    }
                };
                let frame =
                    Frame::telemetry(telemetry_device_id.clone(), parsed.0, parsed.1, None);
                if telemetry_outbound.send(frame).await.is_err() {
                    break;
                }
            }
        }));

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum StreamMode {
            Detecting,
            Framed,
            Raw,
        }

        let mut mode = StreamMode::Detecting;
        let mut header_buf = Vec::with_capacity(12);
        let mut prefetched = Vec::new();
        let mut packet_buf = Vec::new();
        let mut splitter = NalSplitter::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let stream_start = Instant::now();
        let mut saw_nal = false;

        'session: loop {
            if mode == StreamMode::Framed {
                let mut pkt_hdr = [0u8; 12];
                let hdr_res = tokio::select! {
                    _ = &mut cancel_rx => break 'session,
                    _ = &mut inbound_closed_rx => break 'session,
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(startup_deadline)), if !saw_nal => {
                        tracing::warn!(serial = %serial, "android framed video stream timed out before first NAL");
                        break 'session;
                    }
                    res = read_exact_with_prefetch(&mut prefetched, &mut stream, &mut pkt_hdr) => res,
                };
                if let Err(error) = hdr_res {
                    tracing::debug!(serial = %serial, %error, "scrcpy framed video stream ended");
                    break 'session;
                }
                let pts_flags = u64::from_be_bytes(pkt_hdr[0..8].try_into().expect("8 bytes"));
                // scrcpy 5.x carries display/video dimensions in a 12-byte
                // Bit-63 `PACKET_FLAG_SESSION` meta packet with zero payload.
                if scrcpy_v5 && (pts_flags & SCRCPY_V5_FLAG_SESSION) != 0 {
                    let new_w = u32::from_be_bytes(pkt_hdr[4..8].try_into().expect("4 bytes"));
                    let new_h = u32::from_be_bytes(pkt_hdr[8..12].try_into().expect("4 bytes"));
                    if new_w > 0 && new_h > 0 {
                        video_geometry.set(new_w, new_h);
                        if let Some((w, h)) =
                            resolve_rotation(geometry.get(), (new_w, new_h), max_size)
                            && geometry.set(w, h)
                        {
                            let stream_info = StreamInfo {
                                device_id: device_id.clone(),
                                session_id: session_id.clone(),
                                screen_width: w,
                                screen_height: h,
                                codec: None,
                            };
                            if !send_frame_or_cancel(
                                &outbound,
                                &mut cancel_rx,
                                Frame::StreamInfo(stream_info),
                            )
                            .await
                            {
                                break 'session;
                            }
                        }
                    }
                    continue 'session;
                }
                let pkt_size = u32::from_be_bytes(pkt_hdr[8..12].try_into().expect("4 bytes"))
                    as usize;
                if pkt_size == 0 || pkt_size > MAX_SCRCPY_PACKET_BYTES {
                    tracing::warn!(
                        serial = %serial,
                        pkt_size,
                        "invalid scrcpy packet size; ending session"
                    );
                    break 'session;
                }
                packet_buf.resize(pkt_size, 0);
                let body_res = tokio::select! {
                    _ = &mut cancel_rx => break 'session,
                    _ = &mut inbound_closed_rx => break 'session,
                    res = read_exact_with_prefetch(&mut prefetched, &mut stream, &mut packet_buf) => res,
                };
                if let Err(error) = body_res {
                    tracing::debug!(serial = %serial, %error, "scrcpy framed video body ended");
                    break 'session;
                }
                let (is_config, packet_pts) = if scrcpy_v5 {
                    (
                        (pts_flags & SCRCPY_V5_FLAG_CONFIG) != 0,
                        pts_flags & SCRCPY_V5_PTS_MASK,
                    )
                } else {
                    (
                        (pts_flags & SCRCPY_PACKET_FLAG_CONFIG) != 0,
                        pts_flags & SCRCPY_PACKET_PTS_MASK,
                    )
                };
                let pts_us = if !is_config && packet_pts != 0 {
                    packet_pts
                } else {
                    stream_start
                        .elapsed()
                        .as_micros()
                        .min(u128::from(u64::MAX)) as u64
                };
                for nal in split_framed_annexb_nals(&packet_buf) {
                    saw_nal = true;
                    if nal.data.first().is_some_and(|byte| byte & 0x1F == 7)
                        && let Some(sps) = sps_dimensions(&nal.data)
                    {
                        video_geometry.set(sps.0, sps.1);
                        if let Some((width, height)) =
                            resolve_rotation(geometry.get(), sps, max_size)
                            && geometry.set(width, height)
                        {
                            tracing::debug!(
                                serial = %serial,
                                width,
                                height,
                                "android screen geometry changed"
                            );
                            let stream_info = StreamInfo {
                                device_id: device_id.clone(),
                                session_id: session_id.clone(),
                                screen_width: width,
                                screen_height: height,
                                codec: None,
                            };
                            if !send_frame_or_cancel(
                                &outbound,
                                &mut cancel_rx,
                                Frame::StreamInfo(stream_info),
                            )
                            .await
                            {
                                break 'session;
                            }
                        }
                    }
                    let frame = Frame::video(nal.data, pts_us, nal.is_keyframe);
                    if !send_frame_or_cancel(&outbound, &mut cancel_rx, frame).await {
                        break 'session;
                    }
                }
                continue 'session;
            }

            tokio::select! {
                _ = &mut cancel_rx => break 'session,
                _ = &mut inbound_closed_rx => break 'session,
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(startup_deadline)), if !saw_nal => {
                    tracing::warn!(
                        serial = %serial,
                        "android video stream ended before the first NAL arrived"
                    );
                    break 'session;
                }
                read = stream.read(&mut buffer) => {
                    match read {
                        Ok(0) => {
                            if !saw_nal {
                                if Instant::now() < startup_deadline {
                                    tracing::debug!(
                                        serial = %serial,
                                        "scrcpy stream EOF before first NAL; retrying within deadline"
                                    );
                                    mode = StreamMode::Detecting;
                                    saw_dummy_byte = false;
                                    pending_control = None;
                                    header_buf.clear();
                                    splitter = NalSplitter::new();
                                    match connect_stream(port, &mut cancel_rx, startup_deadline).await {
                                        ConnectOutcome::Connected(next_stream) => {
                                            stream = next_stream;
                                            continue 'session;
                                        }
                                        ConnectOutcome::Cancelled => break 'session,
                                        ConnectOutcome::Deadline => {}
                                    }
                                }
                                tracing::warn!(
                                    serial = %serial,
                                    "android video stream ended before the first NAL arrived"
                                );
                                break 'session;
                            }
                            break 'session;
                        }
                        Err(error) => {
                            if !saw_nal {
                                if Instant::now() < startup_deadline {
                                    tracing::debug!(
                                        serial = %serial,
                                        error = %error,
                                        "scrcpy stream error before first NAL; retrying within deadline"
                                    );
                                    mode = StreamMode::Detecting;
                                    saw_dummy_byte = false;
                                    pending_control = None;
                                    header_buf.clear();
                                    splitter = NalSplitter::new();
                                    match connect_stream(port, &mut cancel_rx, startup_deadline).await {
                                        ConnectOutcome::Connected(next_stream) => {
                                            stream = next_stream;
                                            continue 'session;
                                        }
                                        ConnectOutcome::Cancelled => break 'session,
                                        ConnectOutcome::Deadline => {}
                                    }
                                }
                                tracing::warn!(
                                    serial = %serial,
                                    error = %error,
                                    "android video stream ended before the first NAL arrived"
                                );
                                break 'session;
                            }
                            tracing::debug!(
                                serial = %serial,
                                error = %error,
                                "scrcpy video stream ended"
                            );
                            break 'session;
                        }
                        Ok(n) => {
                            let mut chunk: &[u8] = &buffer[..n];
                            if mode == StreamMode::Detecting {
                                header_buf.extend_from_slice(chunk);
                                // Official scrcpy `tunnel_forward=true` sends a single 0x00 dummy
                                // byte on the video socket before accepting the control socket.
                                if !saw_dummy_byte && header_buf == [0x00] {
                                    saw_dummy_byte = true;
                                    header_buf.clear();
                                    pending_control = match tokio::time::timeout(
                                        Duration::from_millis(500),
                                        TcpStream::connect(("127.0.0.1", port)),
                                    )
                                    .await
                                    {
                                        Ok(Ok(ctrl)) => {
                                            let _ = ctrl.set_nodelay(true);
                                            Some(ctrl)
                                        }
                                        _ => None,
                                    };
                                    continue 'session;
                                }
                                if !saw_dummy_byte
                                    && header_buf.len() >= 5
                                    && header_buf[0] == 0x00
                                    && (&header_buf[1..5] == b"h264"
                                        || &header_buf[1..5] == b"h265")
                                {
                                    saw_dummy_byte = true;
                                    header_buf.remove(0);
                                }
                                if header_buf.len() < 4 {
                                    continue 'session;
                                }
                                let is_framed_magic =
                                    &header_buf[..4] == b"h264" || &header_buf[..4] == b"h265";
                                if is_framed_magic {
                                    let hdr_len = if scrcpy_v5 { 4 } else { 12 };
                                    if header_buf.len() < hdr_len {
                                        continue 'session;
                                    }
                                    if pending_control.is_none()
                                        && let Ok(Ok(ctrl)) = tokio::time::timeout(
                                            Duration::from_millis(500),
                                            TcpStream::connect(("127.0.0.1", port)),
                                        )
                                        .await
                                    {
                                        let _ = ctrl.set_nodelay(true);
                                        pending_control = Some(ctrl);
                                    }
                                    if !scrcpy_v5 {
                                        let codec_w = u32::from_be_bytes(
                                            header_buf[4..8].try_into().expect("4 bytes"),
                                        );
                                        let codec_h = u32::from_be_bytes(
                                            header_buf[8..12].try_into().expect("4 bytes"),
                                        );
                                        if codec_w > 0 && codec_h > 0 {
                                            video_geometry.set(codec_w, codec_h);
                                        }
                                    }
                                    if let Some(ctrl) = pending_control.take()
                                        && let Some(tx) = control_tx.take()
                                    {
                                        let (mut ctrl_read, ctrl_write) = ctrl.into_split();
                                        resources.control_drain_task =
                                            Some(tokio::spawn(async move {
                                                let mut sink = [0u8; 1024];
                                                while matches!(ctrl_read.read(&mut sink).await, Ok(n) if n > 0) {}
                                            }));
                                        let _ = tx.send(ctrl_write);
                                    }
                                    prefetched = header_buf.split_off(hdr_len);
                                    header_buf.clear();
                                    mode = StreamMode::Framed;
                                    continue 'session;
                                } else {
                                    // Raw Annex-B stream: drop unused control socket and fall back to adb.
                                    pending_control = None;
                                    control_tx = None;
                                    mode = StreamMode::Raw;
                                    chunk = &header_buf;
                                }
                            }
                            for nal in splitter.feed(chunk) {
                                saw_nal = true;
                                // An SPS carries the encoded display size: when
                                // it changes the device rotated, so the viewer
                                // and the input worker get the new geometry.
                                if nal.data.first().is_some_and(|byte| byte & 0x1F == 7)
                                    && let Some(sps) = sps_dimensions(&nal.data)
                                    && let Some((width, height)) =
                                        resolve_rotation(geometry.get(), sps, max_size)
                                    && geometry.set(width, height)
                                {
                                    tracing::debug!(
                                        serial = %serial,
                                        width,
                                        height,
                                        "android screen geometry changed"
                                    );
                                    let stream_info = StreamInfo {
                                        device_id: device_id.clone(),
                                        session_id: session_id.clone(),
                                        screen_width: width,
                                        screen_height: height,
                                        codec: None,
                                    };
                                    if !send_frame_or_cancel(
                                        &outbound,
                                        &mut cancel_rx,
                                        Frame::StreamInfo(stream_info),
                                    )
                                    .await
                                    {
                                        break 'session;
                                    }
                                }
                                let pts_us = stream_start
                                    .elapsed()
                                    .as_micros()
                                    .min(u128::from(u64::MAX))
                                    as u64;
                                let frame = Frame::video(nal.data, pts_us, nal.is_keyframe);
                                if !send_frame_or_cancel(&outbound, &mut cancel_rx, frame).await {
                                    break 'session;
                                }
                            }
                            if !header_buf.is_empty() {
                                header_buf.clear();
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(error) = outcome {
        tracing::warn!(serial = %serial, error = %error, "android session failed");
    }

    if let Some(task) = resources.control_drain_task.take() {
        task.abort();
        let _ = task.await;
    }

    if let Some(task) = resources.log_task.take() {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = resources.input_task.take() {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = resources.telemetry_task.take() {
        task.abort();
        let _ = task.await;
    }
    if let Some(mut child) = resources.server_child.take() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    if let Some(port) = resources.forward_port.take() {
        let adb_cleanup = resources.adb.clone();
        let serial_cleanup = resources.serial.clone();
        let _ = run_blocking(move || {
            adb_cleanup.remove_forward(&serial_cleanup, port);
            Ok(())
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::types::InputKind;

    #[test]
    fn default_config_matches_phase_defaults() {
        let config = AndroidConfig::default();
        assert!(config.adb.is_none());
        assert!(config.scrcpy_server.is_none());
        assert!(config.scrcpy_version.is_none());
        assert_eq!(config.max_size, 0);
        assert_eq!(config.max_fps, 60);
        assert_eq!(config.bitrate, 8_000_000);
    }

    #[test]
    fn scrcpy_v5_detection_and_zip_version_extraction() {
        assert!(!is_scrcpy_v5("3.3.1"));
        assert!(!is_scrcpy_v5("4.0"));
        assert!(is_scrcpy_v5("5.0.1"));
        assert!(is_scrcpy_v5("5.1"));

        // Build a minimal stored-entry ZIP containing `classes.dex` with the
        // exact version banner embedded in scrcpy-server jars.
        let name = b"classes.dex";
        let body = b"prefix The server version (5.1) does not match the client ( suffix";
        let mut zip = Vec::new();
        // Local file header
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes()); // comp
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes()); // uncomp
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra
        zip.extend_from_slice(name);
        zip.extend_from_slice(body);
        // Central directory header
        let cd_offset = zip.len() as u32;
        zip.extend_from_slice(b"PK\x01\x02");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes()); // local offset
        zip.extend_from_slice(name);
        let cd_size = (zip.len() as u32) - cd_offset;
        // End of central directory
        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!("scrcpy-ver-{}.jar", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, &zip).expect("write jar");
        assert_eq!(detect_scrcpy_version(&tmp).as_deref(), Some("5.1"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn scrcpy_version_validation_rejects_shell_metacharacters() {
        for valid in ["3", "3.3", "3.3.1", "10.0.20"] {
            assert!(validate_scrcpy_version(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "v3.3.1", "3..1", "3.3.1 ", "3.3.1; id", "3.3-rc1", ".3"] {
            let error = validate_scrcpy_version(invalid).expect_err(invalid);
            assert!(matches!(error, AgentError::Internal(_)));
            assert!(error.to_string().contains("invalid scrcpy version"));
        }
    }

    #[test]
    fn descriptor_for_emulator_uses_emulator_platform_and_expected_caps() {
        let device = AdbDevice {
            serial: "emulator-5554".to_string(),
            model: Some("Pixel 8 Pro".to_string()),
            device: Some("emu64xa".to_string()),
        };
        let descriptor = descriptor_for(&device, None, Some("15"));
        assert_eq!(descriptor.stable_key, "emulator-5554");
        assert_eq!(descriptor.name, "Pixel 8 Pro");
        assert_eq!(descriptor.platform, Platform::EmulatorAndroid);
        assert_eq!(descriptor.model.as_deref(), Some("Pixel 8 Pro"));
        assert_eq!(descriptor.os_version.as_deref(), Some("15"));
        assert_eq!(
            descriptor.capabilities,
            vec![
                "screen",
                "input",
                "keys",
                "text",
                "apps",
                "logs",
                "telemetry"
            ]
        );
    }

    #[test]
    fn descriptor_for_physical_device_falls_back_to_serial_name() {
        let device = AdbDevice {
            serial: "R58N123ABC".to_string(),
            model: None,
            device: None,
        };
        let descriptor = descriptor_for(&device, None, None);
        assert_eq!(descriptor.stable_key, "R58N123ABC");
        assert_eq!(descriptor.name, "R58N123ABC");
        assert_eq!(descriptor.platform, Platform::Android);
        assert_eq!(descriptor.model, None);
        assert_eq!(descriptor.os_version, None);

        let with_model = descriptor_for(&device, Some("Pixel 9"), Some(""));
        assert_eq!(with_model.name, "Pixel 9");
        assert_eq!(with_model.model.as_deref(), Some("Pixel 9"));
        assert_eq!(with_model.os_version, None);

        let with_market = descriptor_for_props(
            &device,
            Some("Test's Redmi"),
            Some("Redmi Note 12 Pro"),
            Some("2209116AG"),
            Some("13"),
        );
        assert_eq!(with_market.name, "Test's Redmi");
        assert_eq!(with_market.model.as_deref(), Some("Redmi Note 12 Pro"));
        assert_eq!(with_market.os_version.as_deref(), Some("13"));
    }

    #[test]
    fn key_codes_match_android_keycodes() {
        for (key, code) in [
            (Key::Back, 4),
            (Key::Home, 3),
            (Key::Recents, 187),
            (Key::VolumeUp, 24),
            (Key::VolumeDown, 25),
            (Key::Power, 26),
            (Key::Menu, 82),
            (Key::Search, 84),
        ] {
            assert_eq!(key_code(key), code, "{key:?}");
        }
    }

    #[test]
    fn escape_text_encodes_spaces_and_shell_quotes() {
        assert_eq!(
            escape_text("hello world's & <tag>").as_deref(),
            Some("'hello%sworld'\\''s%s&%s<tag>'")
        );
        assert_eq!(escape_text("plain").as_deref(), Some("'plain'"));
        assert_eq!(escape_text(""), None);
        assert_eq!(escape_text("caf\u{e9}"), None);
        assert_eq!(escape_text("line\nbreak"), None);
    }

    #[test]
    fn app_args_build_launch_and_terminate() {
        assert_eq!(
            app_args(AppAction::Launch, "com.example.app"),
            Some(vec![
                "monkey".to_string(),
                "-p".to_string(),
                "com.example.app".to_string(),
                "-c".to_string(),
                "android.intent.category.LAUNCHER".to_string(),
                "1".to_string(),
            ])
        );
        assert_eq!(
            app_args(AppAction::Terminate, "com.example.app"),
            Some(vec![
                "am".to_string(),
                "force-stop".to_string(),
                "com.example.app".to_string(),
            ])
        );
        assert_eq!(app_args(AppAction::Launch, "bad id"), None);
    }

    #[test]
    fn input_args_for_tap_key_text_and_app() {
        let mut gesture = GestureState::default();
        assert_eq!(
            input_args_for_frame(&Frame::tap(0.5, 0.25), 1080, 2400, &mut gesture).unwrap(),
            Some(vec![
                "input".to_string(),
                "tap".to_string(),
                "540".to_string(),
                "600".to_string(),
            ])
        );
        assert_eq!(
            input_args_for_frame(&Frame::key(Key::Back), 1080, 2400, &mut gesture).unwrap(),
            Some(vec![
                "input".to_string(),
                "keyevent".to_string(),
                "4".to_string(),
            ])
        );
        assert_eq!(
            input_args_for_frame(&Frame::text_input("hello world"), 1080, 2400, &mut gesture)
                .unwrap(),
            Some(vec![
                "input".to_string(),
                "text".to_string(),
                "'hello%sworld'".to_string(),
            ])
        );
        assert_eq!(
            input_args_for_frame(
                &Frame::app_launch("com.example.app"),
                1080,
                2400,
                &mut gesture
            )
            .unwrap(),
            app_args(AppAction::Launch, "com.example.app")
        );
        assert_eq!(
            input_args_for_frame(&Frame::keyframe_req(), 1080, 2400, &mut gesture).unwrap(),
            None
        );
    }

    #[test]
    fn input_args_rejects_non_ascii_text_with_warning() {
        let mut gesture = GestureState::default();
        let warning =
            input_args_for_frame(&Frame::text_input("merhaba 👋"), 1080, 2400, &mut gesture)
                .expect_err("non-ASCII text must not be sent to adb");
        assert!(warning.contains("non-ASCII"), "{warning}");
    }

    #[test]
    fn pointer_down_move_up_tracks_tap_and_swipe() {
        let mut gesture = GestureState::default();
        let down = Frame::input(0.1, 0.1, InputKind::Down);
        assert_eq!(
            input_args_for_frame(&down, 1080, 2400, &mut gesture).unwrap(),
            None
        );
        let moved = Frame::input(0.2, 0.2, InputKind::Move);
        assert_eq!(
            input_args_for_frame(&moved, 1080, 2400, &mut gesture).unwrap(),
            None
        );
        let up = Frame::input(0.5, 0.5, InputKind::Up);
        let args = input_args_for_frame(&up, 1080, 2400, &mut gesture)
            .unwrap()
            .expect("swipe args");
        assert_eq!(
            &args[0..6],
            &["input", "swipe", "108", "240", "540", "1200"]
        );
        assert_eq!(args.len(), 7);
        let duration: u32 = args[6].parse().unwrap();
        assert!((SWIPE_MIN_DURATION_MS..=SWIPE_MAX_DURATION_MS).contains(&duration));

        let down = Frame::input(0.5, 0.5, InputKind::Down);
        input_args_for_frame(&down, 1080, 2400, &mut gesture).unwrap();
        let up = Frame::input(0.5001, 0.5, InputKind::Up);
        assert_eq!(
            input_args_for_frame(&up, 1080, 2400, &mut gesture).unwrap(),
            Some(vec![
                "input".to_string(),
                "tap".to_string(),
                "540".to_string(),
                "1200".to_string(),
            ])
        );
    }

    #[test]
    fn resolve_rotation_uses_sps_only_for_orientation_when_scaled() {
        // Unscaled stream: the SPS carries the display size.
        assert_eq!(resolve_rotation((1080, 2400), (1080, 2400), 0), None);
        assert_eq!(
            resolve_rotation((1080, 2400), (2400, 1080), 0),
            Some((2400, 1080))
        );
        // Scaled stream (max_size set): the SPS is the encoded size, so only
        // its orientation is trustworthy.
        assert_eq!(resolve_rotation((1080, 2400), (1024, 2276), 1024), None);
        assert_eq!(
            resolve_rotation((1080, 2400), (2276, 1024), 1024),
            Some((2400, 1080))
        );
        assert_eq!(resolve_rotation((2400, 1080), (2276, 1024), 1024), None);
        assert_eq!(
            resolve_rotation((2400, 1080), (1024, 2276), 1024),
            Some((1080, 2400))
        );
        // Unknown display size: nothing to swap.
        assert_eq!(resolve_rotation((0, 0), (2276, 1024), 1024), None);
    }

    #[test]
    fn parse_wm_geometry_and_battery() {
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\r\n"),
            Some((1080, 2400))
        );
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\nOverride size: 720x1600\n"),
            Some((720, 1600))
        );
        assert_eq!(parse_wm_size("garbage"), None);
        assert_eq!(parse_wm_density("Physical density: 420\n"), Some(420));
        assert_eq!(
            parse_wm_density("Physical density: 420\nOverride density: 480\n"),
            Some(480)
        );
        assert_eq!(parse_wm_density("garbage"), None);

        let battery =
            "Current Battery Service state:\n  level: 80\n  scale: 100\n  temperature: 310\n";
        assert_eq!(parse_dumpsys_battery(battery), (Some(0.8), Some(31.0)));
        assert_eq!(
            parse_dumpsys_battery("level: 50\ntemperature: 295"),
            (Some(0.5), Some(29.5))
        );
        assert_eq!(parse_dumpsys_battery("garbage"), (None, None));
    }

    fn temp_apk_path(label: &str, file: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-apk-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(file)
    }

    #[test]
    fn validate_apk_path_accepts_existing_apk_file() {
        let path = temp_apk_path("ok", "app.apk");
        std::fs::write(&path, b"apk").unwrap();
        validate_apk_path(&path).expect("existing .apk file must validate");
    }

    #[test]
    fn validate_apk_path_rejects_relative_missing_and_directory_paths() {
        let relative = Path::new("app.apk");
        assert!(matches!(
            validate_apk_path(relative),
            Err(AgentError::InvalidPath(_))
        ));

        let missing = temp_apk_path("missing", "missing.apk");
        assert!(matches!(
            validate_apk_path(&missing),
            Err(AgentError::InvalidPath(_))
        ));

        let directory = temp_apk_path("directory", "dir.apk");
        std::fs::create_dir_all(&directory).unwrap();
        assert!(matches!(
            validate_apk_path(&directory),
            Err(AgentError::InvalidPath(_))
        ));
    }

    #[test]
    fn validate_apk_path_rejects_non_apk_and_nul_paths() {
        let text = temp_apk_path("text", "app.txt");
        std::fs::write(&text, b"apk").unwrap();
        assert!(matches!(
            validate_apk_path(&text),
            Err(AgentError::InvalidPath(_))
        ));

        let nul = std::env::temp_dir().join(std::ffi::OsString::from("bad\0name.apk"));
        let error = validate_apk_path(&nul).expect_err("NUL path must be rejected");
        assert!(matches!(error, AgentError::InvalidPath(_)));
        assert!(error.to_string().contains("NUL"), "{error}");
    }

    #[test]
    fn validate_apk_path_enforces_the_size_cap() {
        let path = temp_apk_path("size", "big.apk");
        std::fs::write(&path, b"0123456789").unwrap();
        validate_apk_path(&path).expect("small file is under the real cap");
        let error = validate_apk_path_with_cap(&path, 4).expect_err("cap must reject");
        assert!(matches!(error, AgentError::InvalidPath(_)));
        assert!(error.to_string().contains("larger"), "{error}");
    }
}

#[cfg(all(test, unix))]
mod fake_adb_tests {
    use super::*;
    use device_farm_protocol::StreamInfo;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::Path,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const FAKE_ADB: &str = r#"#!/usr/bin/env bash
set -u
DIR="$(cd "$(dirname "$0")" && pwd)"
printf '%s\n' "$*" >> "$DIR/adb.log"
if [[ "${1:-}" == "-s" ]]; then
  shift 2 || exit 1
fi
CMD="${1:-}"
shift || true
case "$CMD" in
  devices)
    printf 'List of devices attached\n'
    COUNT=1
    if [[ -f "$DIR/device_count" ]]; then
      COUNT="$(cat "$DIR/device_count")"
    fi
    for ((i = 0; i < COUNT; i++)); do
      printf 'emulator-%d          device product:sdk_gphone64_x86_64 model:Pixel_8_Pro device:emu64xa transport_id:%d\n' $((5554 + i)) $((i + 1))
    done
    ;;
  push)
    exit 0
    ;;
  forward)
    case "${1:-}" in
      tcp:0)
        cat "$DIR/forward_port"
        ;;
      --remove)
        exit 0
        ;;
      *)
        exit 0
        ;;
    esac
    ;;
  shell)
    case "${1:-}" in
      cat)
        if [[ "${2:-}" == "/proc/net/unix" ]]; then
          COUNT=0
          if [[ -f "$DIR/unix_count" ]]; then
            COUNT="$(cat "$DIR/unix_count")"
          fi
          COUNT=$((COUNT + 1))
          printf '%s\n' "$COUNT" > "$DIR/unix_count"
          if (( COUNT > 1 )); then
            printf '0000000000000000: 00000002 00000000 00010000 0001 01 12345 @scrcpy\n'
          fi
        fi
        ;;
      getprop)
        case "${2:-}" in
          ro.product.model)
            printf 'Pixel 8 Pro\r\n'
            ;;
          ro.build.version.release)
            printf '15\r\n'
            ;;
          *)
            printf '\r\n'
            ;;
        esac
        ;;
      wm)
        case "${2:-}" in
          size)
            printf 'Physical size: 1080x2400\r\n'
            ;;
          density)
            printf 'Physical density: 420\r\n'
            ;;
          *)
            ;;
        esac
        ;;
      dumpsys)
        if [[ "${2:-}" == "battery" ]]; then
          printf 'Current Battery Service state:\r\n  level: 80\r\n  scale: 100\r\n  temperature: 310\r\n'
        fi
        ;;
      CLASSPATH=*)
        exec sleep 60
        ;;
      input|monkey|am|logcat)
        exit 0
        ;;
      *)
        ;;
    esac
    ;;
  logcat)
    printf '12-16 10:00:00.000  123  123 I Tag: first fake log line\r\n'
    printf '12-16 10:00:01.000  123  123 E Tag: second fake log line\r\n'
    exec sleep 60
    ;;
  *)
    exit 0
    ;;
esac
"#;

    fn read_log(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    async fn wait_for_log_contains(path: &Path, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let log = read_log(path);
            if log.contains(needle) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for {needle:?} in adb log:\n{log}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn discovery_caps_attached_devices_at_sixteen() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-cap-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();
        fs::write(dir.join("device_count"), "17\n").unwrap();

        let backends = discover(AndroidConfig {
            adb: Some(adb_path),
            scrcpy_server: Some(jar_path),
            scrcpy_version: Some("3.3.1".to_string()),
            ..AndroidConfig::default()
        })
        .expect("discover");

        assert_eq!(backends.len(), crate::MAX_DEVICES_PER_HOST);
        assert_eq!(backends[0].descriptor().stable_key, "emulator-5554");
    }

    #[tokio::test]
    async fn fake_adb_session_streams_video_logs_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(dir.join("forward_port"), format!("{port}\n")).unwrap();
        let adb_log = dir.join("adb.log");

        let mut annex_b = Vec::new();
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]);
        annex_b.extend_from_slice(&[0, 0, 0, 1]);

        let mut server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            socket.write_all(&annex_b).await.expect("write video");
            socket.flush().await.expect("flush");
            let mut buf = [0u8; 64];
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let backends = discover(AndroidConfig {
            adb: Some(adb_path.clone()),
            scrcpy_server: Some(jar_path.clone()),
            scrcpy_version: Some("3.3.1".to_string()),
            ..AndroidConfig::default()
        })
        .expect("discover");
        assert_eq!(backends.len(), 1);
        let backend = backends.into_iter().next().unwrap();
        let descriptor = backend.descriptor();
        assert_eq!(descriptor.stable_key, "emulator-5554");
        assert_eq!(descriptor.name, "Pixel 8 Pro");
        assert_eq!(descriptor.platform, Platform::EmulatorAndroid);
        assert_eq!(descriptor.model.as_deref(), Some("Pixel 8 Pro"));
        assert_eq!(descriptor.os_version.as_deref(), Some("15"));

        let mut session = backend.start_session("emulator-5554", "sess-test");

        let mut stream_info: Option<StreamInfo> = None;
        let mut video = Vec::new();
        let mut logs = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while stream_info.is_none() || video.is_empty() || logs.len() < 2 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out collecting frames");
            let frame = tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("timed out waiting for frame")
                .expect("session channel closed early");
            match frame {
                Frame::StreamInfo(info) => stream_info = Some(info),
                Frame::VideoNal(nal) => video.push(nal),
                Frame::DeviceLog(line) => logs.push(line),
                _ => {}
            }
        }
        let info = stream_info.unwrap();
        assert_eq!(info.device_id, "emulator-5554");
        assert_eq!(info.session_id, "sess-test");
        assert_eq!(info.screen_width, 1080);
        assert_eq!(info.screen_height, 2400);
        assert!(video.iter().any(|nal| nal.is_keyframe));
        assert!(video.iter().any(|nal| nal.data.starts_with(&[0x65])));
        assert!(
            logs.iter().any(|line| line.contains("first fake log line")),
            "logs: {logs:?}"
        );
        assert!(
            logs.iter()
                .any(|line| line.contains("second fake log line")),
            "logs: {logs:?}"
        );

        session.inbound.send(Frame::tap(0.5, 0.25)).await.unwrap();
        wait_for_log_contains(
            &adb_log,
            "-s emulator-5554 shell input tap 540 600",
            Duration::from_secs(3),
        )
        .await;

        session.cancel.send(()).unwrap();
        let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for session stop");
            match tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("session stop timed out")
            {
                Some(_) => {}
                None => break,
            }
        }
        wait_for_log_contains(
            &adb_log,
            &format!("-s emulator-5554 forward --remove tcp:{port}"),
            Duration::from_secs(2),
        )
        .await;

        let log = read_log(&adb_log);
        assert!(
            log.contains("-s emulator-5554 push ") && log.contains("push "),
            "adb log missing push:\n{log}"
        );
        assert!(
            log.contains("-s emulator-5554 forward tcp:0 localabstract:scrcpy"),
            "adb log missing forward:\n{log}"
        );
        assert!(
            log.contains("shell CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server 3.3.1 tunnel_forward=true audio=false control=true cleanup=true raw_stream=false send_dummy_byte=true send_device_meta=false send_codec_meta=true send_frame_meta=true video_codec_options=i-frame-interval=1 max_size=0 max_fps=60 video_bit_rate=8000000"),
            "adb log missing scrcpy server command:\n{log}"
        );
        let unix_polls = log
            .lines()
            .filter(|line| line.contains("shell cat /proc/net/unix"))
            .count();
        assert!(
            unix_polls >= 2,
            "adb log should exercise delayed @scrcpy readiness polling:\n{log}"
        );

        assert_eq!(
            log.lines()
                .filter(|line| line.contains("forward --remove"))
                .count(),
            1,
            "normal cleanup must remove the forward exactly once:\n{log}"
        );

        tokio::select! {
            result = &mut server => { result.expect("server task panicked"); }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                server.abort();
                panic!("fake video server did not observe socket close");
            }
        }
    }

    #[tokio::test]
    async fn fake_adb_retries_eof_before_first_nal() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-eof-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(dir.join("forward_port"), format!("{port}\n")).unwrap();
        let adb_log = dir.join("adb.log");

        let mut annex_b = Vec::new();
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        annex_b.extend_from_slice(&[0, 0, 0, 1]);

        let mut server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.expect("first accept");
            drop(first);
            let (mut second, _) = listener.accept().await.expect("second accept");
            second.write_all(&annex_b).await.expect("write video");
            second.flush().await.expect("flush");
            let mut buf = [0u8; 64];
            loop {
                match second.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let backends = discover(AndroidConfig {
            adb: Some(adb_path.clone()),
            scrcpy_server: Some(jar_path.clone()),
            scrcpy_version: Some("3.3.1".to_string()),
            ..AndroidConfig::default()
        })
        .expect("discover");
        assert_eq!(backends.len(), 1);
        let backend = backends.into_iter().next().unwrap();
        let mut session = backend.start_session("emulator-5554", "sess-eof");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut got_video = false;
        while !got_video {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for video after EOF retry"
            );
            let frame = tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("timed out waiting for frame")
                .expect("session channel closed early");
            if let Frame::VideoNal(nal) = frame {
                assert!(!nal.data.is_empty());
                got_video = true;
            }
        }

        session.cancel.send(()).unwrap();
        let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for session stop");
            match tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("session stop timed out")
            {
                Some(_) => {}
                None => break,
            }
        }
        wait_for_log_contains(
            &adb_log,
            &format!("-s emulator-5554 forward --remove tcp:{port}"),
            Duration::from_secs(2),
        )
        .await;

        tokio::select! {
            result = &mut server => { result.expect("server task panicked"); }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                server.abort();
                panic!("fake video server did not observe socket close");
            }
        }
    }

    #[tokio::test]
    async fn fake_adb_session_reemits_stream_info_on_rotation_and_maps_input() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-rotation-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(dir.join("forward_port"), format!("{port}\n")).unwrap();
        let adb_log = dir.join("adb.log");

        // The first SPS matches the `wm size` the fake adb reports; the second
        // one is the rotated (landscape) geometry.
        let mut annex_b = Vec::new();
        for nal in [
            crate::h264::test_fixtures::sps(1080, 2400),
            vec![0x65, 0x88, 0x84],
            crate::h264::test_fixtures::sps(2400, 1080),
            vec![0x65, 0x88, 0x84],
        ] {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&nal);
        }
        annex_b.extend_from_slice(&[0, 0, 0, 1]);

        let mut server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            socket.write_all(&annex_b).await.expect("write video");
            socket.flush().await.expect("flush");
            let mut buf = [0u8; 64];
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let backends = discover(AndroidConfig {
            adb: Some(adb_path.clone()),
            scrcpy_server: Some(jar_path.clone()),
            scrcpy_version: Some("3.3.1".to_string()),
            ..AndroidConfig::default()
        })
        .expect("discover");
        let backend = backends.into_iter().next().unwrap();
        let mut session = backend.start_session("emulator-5554", "sess-rotate");

        let mut infos = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while infos.len() < 2 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for the rotation StreamInfo: {infos:?}"
            );
            let frame = tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("timed out waiting for frame")
                .expect("session channel closed early");
            if let Frame::StreamInfo(info) = frame {
                infos.push((
                    info.device_id,
                    info.session_id,
                    info.screen_width,
                    info.screen_height,
                ));
            }
        }
        assert_eq!(
            infos[0],
            (
                "emulator-5554".to_string(),
                "sess-rotate".to_string(),
                1080,
                2400
            )
        );
        assert_eq!(
            infos[1],
            (
                "emulator-5554".to_string(),
                "sess-rotate".to_string(),
                2400,
                1080
            ),
            "the SPS size change must be re-advertised with the same ids"
        );

        // Input after the rotation scales with the landscape geometry.
        session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
        wait_for_log_contains(
            &adb_log,
            "-s emulator-5554 shell input tap 1200 540",
            Duration::from_secs(3),
        )
        .await;

        session.cancel.send(()).unwrap();
        let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for session stop");
            match tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("session stop timed out")
            {
                Some(_) => {}
                None => break,
            }
        }

        tokio::select! {
            result = &mut server => { result.expect("server task panicked"); }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                server.abort();
                panic!("fake video server did not observe socket close");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fake_adb_max_size_keeps_display_geometry_and_swaps_on_rotation() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-scaled-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(dir.join("forward_port"), format!("{port}\n")).unwrap();
        let adb_log = dir.join("adb.log");

        // With max_size set the encoded SPS is smaller than the 1080x2400
        // display: the portrait SPS must not be adopted, the landscape one
        // only swaps the display dimensions.
        let mut annex_b = Vec::new();
        for nal in [
            crate::h264::test_fixtures::sps(1024, 2276),
            vec![0x65, 0x88, 0x84],
            crate::h264::test_fixtures::sps(2276, 1024),
            vec![0x65, 0x88, 0x84],
        ] {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&nal);
        }
        annex_b.extend_from_slice(&[0, 0, 0, 1]);

        let mut server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            socket.write_all(&annex_b).await.expect("write video");
            socket.flush().await.expect("flush");
            let mut buf = [0u8; 64];
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let backends = discover(AndroidConfig {
            adb: Some(adb_path.clone()),
            scrcpy_server: Some(jar_path.clone()),
            scrcpy_version: Some("3.3.1".to_string()),
            max_size: 1024,
            ..AndroidConfig::default()
        })
        .expect("discover");
        let backend = backends.into_iter().next().unwrap();
        let mut session = backend.start_session("emulator-5554", "sess-scaled");

        let mut infos = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while infos.len() < 2 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for the rotation StreamInfo: {infos:?}"
            );
            let frame = tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("timed out waiting for frame")
                .expect("session channel closed early");
            if let Frame::StreamInfo(info) = frame {
                infos.push((info.screen_width, info.screen_height));
            }
        }
        assert_eq!(
            infos,
            vec![(1080, 2400), (2400, 1080)],
            "the encoded SPS size must never be advertised"
        );

        // Input scales with the display geometry, not the encoded size.
        session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
        wait_for_log_contains(
            &adb_log,
            "-s emulator-5554 shell input tap 1200 540",
            Duration::from_secs(3),
        )
        .await;

        session.cancel.send(()).unwrap();
        let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for session stop");
            match tokio::time::timeout(remaining, session.outbound.recv())
                .await
                .expect("session stop timed out")
            {
                Some(_) => {}
                None => break,
            }
        }

        tokio::select! {
            result = &mut server => { result.expect("server task panicked"); }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                server.abort();
                panic!("fake video server did not observe socket close");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dropping_session_future_removes_forward() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-drop-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(dir.join("forward_port"), format!("{port}\n")).unwrap();
        let adb_log = dir.join("adb.log");

        let spec = SessionSpec {
            adb: Adb {
                program: adb_path.clone(),
            },
            serial: "emulator-5554".to_string(),
            device_id: "emulator-5554".to_string(),
            session_id: "sess-drop".to_string(),
            scrcpy_server: jar_path,
            scrcpy_version: "3.3.1".to_string(),
            max_size: 0,
            max_fps: 30,
            bitrate: 4_000_000,
        };
        let (outbound_tx, _outbound_rx) = mpsc::channel(16);
        let (inbound_tx, inbound_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let mut fut = Box::pin(run_session(spec, outbound_tx, inbound_rx, cancel_rx));
        tokio::select! {
            _ = &mut fut => panic!("session future unexpectedly completed before drop"),
            _ = wait_for_log_contains(
                &adb_log,
                "shell cat /proc/net/unix",
                Duration::from_secs(3),
            ) => {}
        }
        drop(fut);
        wait_for_log_contains(
            &adb_log,
            &format!("-s emulator-5554 forward --remove tcp:{port}"),
            Duration::from_secs(2),
        )
        .await;
        drop(inbound_tx);
        drop(listener);
    }

    /// Fake adb that records one argv entry per line and can be told to fail.
    const INSTALL_ADB: &str = r#"#!/bin/sh
DIR="$(cd "$(dirname "$0")" && pwd)"
: > "$DIR/argv.log"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$DIR/argv.log"
done
if [ -f "$DIR/exit_code" ]; then
  if [ -f "$DIR/stderr" ]; then
    cat "$DIR/stderr" >&2
  fi
  exit "$(cat "$DIR/exit_code")"
fi
exit 0
"#;

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn install_backend_with_adb(dir: &Path, adb_path: PathBuf) -> AndroidBackend {
        AndroidBackend {
            adb: Adb { program: adb_path },
            scrcpy_server: dir.join("scrcpy-server.jar"),
            scrcpy_version: "3.3.1".to_string(),
            max_size: 0,
            max_fps: 30,
            bitrate: 4_000_000,
            descriptor: DeviceDescriptor {
                stable_key: "emulator-5554".to_string(),
                name: "Fake Phone".to_string(),
                platform: Platform::Android,
                model: None,
                os_version: None,
                capabilities: Vec::new(),
            },
        }
    }

    fn install_backend(dir: &Path) -> AndroidBackend {
        let adb_path = dir.join("adb");
        write_executable(&adb_path, INSTALL_ADB);
        install_backend_with_adb(dir, adb_path)
    }

    fn install_apk_file(dir: &Path) -> PathBuf {
        let apk = dir.join("app.apk");
        fs::write(&apk, b"fake apk").unwrap();
        apk
    }

    fn install_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-install-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_apk_runs_adb_with_exact_argv() {
        let dir = install_dir("argv");
        let backend = install_backend(&dir);
        let apk = install_apk_file(&dir);

        backend.install_apk(&apk).expect("install must succeed");

        let canonical = apk.canonicalize().unwrap();
        let logged: Vec<String> = fs::read_to_string(dir.join("argv.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            logged,
            vec![
                "-s".to_string(),
                "emulator-5554".to_string(),
                "install".to_string(),
                "-r".to_string(),
                "-t".to_string(),
                canonical.to_string_lossy().into_owned(),
            ]
        );
    }

    #[test]
    fn install_apk_propagates_adb_failure_with_stderr() {
        let dir = install_dir("failure");
        let backend = install_backend(&dir);
        let apk = install_apk_file(&dir);
        fs::write(dir.join("exit_code"), "1\n").unwrap();
        fs::write(dir.join("stderr"), "Failure [INSTALL_FAILED_INVALID_APK]\n").unwrap();

        let error = backend.install_apk(&apk).expect_err("install must fail");
        assert!(matches!(error, AgentError::Internal(_)));
        let message = error.to_string();
        assert!(message.contains("INSTALL_FAILED_INVALID_APK"), "{message}");
    }

    #[test]
    fn install_apk_times_out_and_kills_hanging_adb() {
        let dir = install_dir("timeout");
        let adb_path = dir.join("adb");
        let pid_file = dir.join("pid");
        write_executable(
            &adb_path,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nwhile true; do sleep 1; done\n",
                pid_file.display()
            ),
        );
        let backend = install_backend_with_adb(&dir, adb_path);
        let apk = install_apk_file(&dir);

        let started = Instant::now();
        let error = backend
            .install_apk_with_timeout(&apk, Duration::from_secs(1))
            .expect_err("hanging install must time out");
        assert!(matches!(error, AgentError::Internal(_)));
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));

        // The script writes its pid as its first action; give a loaded
        // machine time to start the process before reading it.
        let pid_deadline = Instant::now() + Duration::from_secs(2);
        let pid = loop {
            if let Ok(content) = fs::read_to_string(&pid_file) {
                let pid = content.trim().to_string();
                if !pid.is_empty() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < pid_deadline,
                "hanging adb never wrote its pid"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let status = std::process::Command::new("kill")
            .arg("-0")
            .arg(&pid)
            .status()
            .unwrap();
        assert!(!status.success(), "hanging adb child {pid} was not killed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrcpy_binary_control_encoders_match_v3_layout() {
        let touch = encode_scrcpy_touch(0, -2, 540, 1200, 1080, 2400, 0xFFFF);
        assert_eq!(touch.len(), 32);
        assert_eq!(touch[0], SCRCPY_MSG_INJECT_TOUCH_EVENT);
        assert_eq!(touch[1], 0);
        assert_eq!(i64::from_be_bytes(touch[2..10].try_into().unwrap()), -2);
        assert_eq!(i32::from_be_bytes(touch[10..14].try_into().unwrap()), 540);
        assert_eq!(i32::from_be_bytes(touch[14..18].try_into().unwrap()), 1200);
        assert_eq!(u16::from_be_bytes(touch[18..20].try_into().unwrap()), 1080);
        assert_eq!(u16::from_be_bytes(touch[20..22].try_into().unwrap()), 2400);
        assert_eq!(
            u16::from_be_bytes(touch[22..24].try_into().unwrap()),
            0xFFFF
        );

        let key = encode_scrcpy_keycode(0, 4);
        assert_eq!(key.len(), 14);
        assert_eq!(key[0], SCRCPY_MSG_INJECT_KEYCODE);
        assert_eq!(key[1], 0);
        assert_eq!(u32::from_be_bytes(key[2..6].try_into().unwrap()), 4);

        let text = encode_scrcpy_text("hello").unwrap();
        assert_eq!(text, b"\x01\x00\x00\x00\x05hello");

        let ascii_msgs = scrcpy_control_messages(&Frame::TextInput("hello".into()), 1080, 2400)
            .unwrap()
            .unwrap();
        assert_eq!(ascii_msgs, vec![b"\x01\x00\x00\x00\x05hello".to_vec()]);

        let utf8_msgs = scrcpy_control_messages(&Frame::TextInput("Şğüöçı".into()), 1080, 2400)
            .unwrap()
            .unwrap();
        let utf8_bytes = "Şğüöçı".as_bytes();
        assert_eq!(utf8_msgs.len(), 1);
        assert_eq!(utf8_msgs[0][0], SCRCPY_MSG_SET_CLIPBOARD);
        assert_eq!(&utf8_msgs[0][1..9], &0u64.to_be_bytes());
        assert_eq!(utf8_msgs[0][9], 1); // paste = true
        assert_eq!(
            &utf8_msgs[0][10..14],
            &(utf8_bytes.len() as u32).to_be_bytes()
        );
        assert_eq!(&utf8_msgs[0][14..], utf8_bytes);

        let reset = scrcpy_control_messages(&Frame::KeyframeReq, 1080, 2400)
            .unwrap()
            .unwrap();
        assert_eq!(reset, vec![vec![SCRCPY_MSG_RESET_VIDEO]]);

        // Framed Annex-B splitting emits even the trailing NAL immediately.
        let nals = split_framed_annexb_nals(&[0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88]);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0].data, vec![0x67, 0x42]);
        assert!(!nals[0].is_keyframe);
        assert_eq!(nals[1].data, vec![0x65, 0x88]);
        assert!(nals[1].is_keyframe);
    }

    #[tokio::test]
    async fn fake_adb_framed_session_streams_immediately_and_injects_binary_control() {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-fake-adb-framed-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let adb_path = dir.join("adb");
        fs::write(&adb_path, FAKE_ADB).unwrap();
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        let jar_path = dir.join("scrcpy-server.jar");
        fs::write(&jar_path, b"fake scrcpy server").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(dir.join("forward_port"), format!("{port}\n")).unwrap();

        let (ctrl_tx, ctrl_rx) = oneshot::channel::<Vec<u8>>();
        let server = tokio::spawn(async move {
            let (mut video_sock, _) = listener.accept().await.expect("accept video");
            // Official scrcpy `tunnel_forward=true` writes the 1-byte dummy marker
            // before accepting the control socket.
            video_sock.write_all(&[0x00]).await.unwrap();
            video_sock.flush().await.unwrap();
            let (mut ctrl_sock, _) = listener.accept().await.expect("accept control");

            // 12-byte scrcpy codec header: "h264" + 1080 + 2400.
            let mut codec_hdr = Vec::with_capacity(12);
            codec_hdr.extend_from_slice(b"h264");
            codec_hdr.extend_from_slice(&1080u32.to_be_bytes());
            codec_hdr.extend_from_slice(&2400u32.to_be_bytes());
            video_sock.write_all(&codec_hdr).await.unwrap();

            // Single framed IDR packet — NO trailing sentinel start code!
            // Framed mode must emit this NAL immediately without waiting for frame #2.
            let payload = [0, 0, 0, 1, 0x65, 0x88, 0x84];
            let pts_flags = SCRCPY_PACKET_FLAG_KEY_FRAME | 123_456u64;
            let mut pkt = Vec::with_capacity(12 + payload.len());
            pkt.extend_from_slice(&pts_flags.to_be_bytes());
            pkt.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            pkt.extend_from_slice(&payload);
            video_sock.write_all(&pkt).await.unwrap();
            video_sock.flush().await.unwrap();

            // Expect Down (32B) + Move (32B) + Up (32B) + ResetVideo (1B) = 97 bytes.
            let mut received = vec![0u8; 97];
            ctrl_sock.read_exact(&mut received).await.unwrap();
            let _ = ctrl_tx.send(received);

            let mut drain = [0u8; 64];
            while matches!(video_sock.read(&mut drain).await, Ok(n) if n > 0) {}
        });

        let backend = discover(AndroidConfig {
            adb: Some(adb_path),
            scrcpy_server: Some(jar_path),
            scrcpy_version: Some("3.3.1".to_string()),
            ..AndroidConfig::default()
        })
        .expect("discover")
        .into_iter()
        .next()
        .unwrap();

        let mut session = backend.start_session("emulator-5554", "sess-framed");
        let nal = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(Frame::VideoNal(nal)) = session.outbound.recv().await {
                    break nal;
                }
            }
        })
        .await
        .expect("single framed NAL arrived immediately without waiting for next frame");
        assert!(nal.is_keyframe);
        assert_eq!(nal.data, vec![0x65, 0x88, 0x84]);
        assert_eq!(nal.pts_us, 123_456);

        // Real-time Down, Move, Up and KeyframeReq go directly over the binary control socket.
        session
            .inbound
            .send(Frame::input(0.5, 0.25, InputKind::Down))
            .await
            .unwrap();
        session
            .inbound
            .send(Frame::input(0.5, 0.5, InputKind::Move))
            .await
            .unwrap();
        session
            .inbound
            .send(Frame::input(0.5, 0.5, InputKind::Up))
            .await
            .unwrap();
        session.inbound.send(Frame::KeyframeReq).await.unwrap();

        let ctrl_bytes = tokio::time::timeout(Duration::from_secs(3), ctrl_rx)
            .await
            .expect("binary control bytes arrived")
            .unwrap();
        assert_eq!(ctrl_bytes[0], SCRCPY_MSG_INJECT_TOUCH_EVENT);
        assert_eq!(ctrl_bytes[1], 0); // DOWN
        assert_eq!(ctrl_bytes[32], SCRCPY_MSG_INJECT_TOUCH_EVENT);
        assert_eq!(ctrl_bytes[33], 2); // MOVE
        assert_eq!(ctrl_bytes[64], SCRCPY_MSG_INJECT_TOUCH_EVENT);
        assert_eq!(ctrl_bytes[65], 1); // UP
        assert_eq!(ctrl_bytes[96], SCRCPY_MSG_RESET_VIDEO);

        session.cancel.send(()).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, not(unix)))]
mod fake_adb_non_unix {
    #[test]
    fn fake_adb_integration_skipped_on_non_unix() {
        // The fake adb executable is a `#!/usr/bin/env bash` script with Unix
        // permission bits; on non-Unix hosts it cannot be spawned directly.
    }
}
