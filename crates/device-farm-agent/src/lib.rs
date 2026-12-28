//! Host agent for the remote device farm: device backends, fake device,
//! key storage, relay transport, and local admin API.

pub mod abr;
pub mod adb;
pub mod admin;
pub mod admin_cli;
pub mod android;
pub mod backend;
pub mod config;
pub mod doctor;
pub mod h264;
pub mod hotplug;
pub mod ios;
pub mod keystore;
pub mod lan;
pub mod runtime;
pub mod secret_store;
pub mod tls;

pub use adb::{Adb, AdbDevice};
pub use admin::AdminServer;
pub use android::{AndroidBackend, AndroidConfig};
pub use backend::{DeviceBackend, DeviceDescriptor, DeviceSession, FakeBackend};
pub use config::AgentConfig;
pub use h264::{MAX_SCREEN_DIMENSION, MIN_SCREEN_DIMENSION, ScreenGeometry, sps_dimensions};
pub use hotplug::{
    DEFAULT_HOTPLUG_INTERVAL, DeviceRegistry, DiscoveryConfig, IosDiscoveryConfig, PlatformFamily,
    ReconcileStats,
};
pub use ios::{IosBackend, IosConfig};
pub use lan::{LanConfig, LanRuntime, lan_device_id, normalize_lan_server_url};
pub use runtime::{ActiveSessionView, AgentRuntime, AgentSnapshot, DeviceStatusView, IssuedCode};
pub use secret_store::{KeyringStore, SecretStore};

use std::fmt;

/// Errors surfaced by the host agent runtime and its supporting modules.
#[derive(Debug, Clone)]
pub enum AgentError {
    UnknownDevice,
    InvalidScope,
    InvalidTtl,
    InvalidPath(String),
    RelayUnavailable,
    RelayRejected(String),
    Busy,
    IosDisplayUnavailable(ios::DdiStatus),
    IosDdi(&'static str),
    Unsupported(&'static str),
    Internal(String),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownDevice => write!(f, "unknown device"),
            Self::InvalidScope => write!(f, "invalid scope"),
            Self::InvalidTtl => write!(f, "invalid TTL"),
            Self::InvalidPath(message) => write!(f, "invalid path: {message}"),
            Self::RelayUnavailable => write!(f, "relay unavailable"),
            Self::RelayRejected(message) => write!(f, "relay rejected request: {message}"),
            Self::Busy => write!(f, "device is busy"),
            Self::IosDdi(reason) => write!(f, "{reason}"),
            Self::IosDisplayUnavailable(status) => write!(
                f,
                "device did not advertise com.apple.coredevice.displayservice (DDI {status:?})"
            ),
            Self::Unsupported(feature) => write!(f, "unsupported: {feature}"),
            Self::Internal(message) => write!(f, "internal error: {message}"),
        }
    }
}

impl std::error::Error for AgentError {}

impl From<std::io::Error> for AgentError {
    fn from(error: std::io::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

/// Maximum number of devices one host attaches from a single discovery pass.
pub const MAX_DEVICES_PER_HOST: usize = 16;

/// Maximum package size (512 MiB) accepted for staged `.apk`/`.ipa` installs.
pub(crate) const MAX_STAGED_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;

/// Validates that `path` points to a real regular package file inside
/// `<temp_dir>/opendevice-install-staging` with the expected extension and
/// bounded size. Prevents arbitrary host file reads/installs (e.g.
/// `/etc/passwd`, `/dev/urandom`, or symlinks escaping the staging directory).
pub(crate) fn validate_staged_package_path(
    path: &std::path::Path,
    expected_ext: &str,
) -> Result<std::path::PathBuf, AgentError> {
    if !path.is_absolute() {
        return Err(AgentError::InvalidPath(
            "staged package path must be absolute".to_string(),
        ));
    }
    if path.as_os_str().to_string_lossy().contains('\0') {
        return Err(AgentError::InvalidPath(
            "staged package path contains NUL byte".to_string(),
        ));
    }
    let ext_matches = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(expected_ext));
    if !ext_matches {
        return Err(AgentError::InvalidPath(format!(
            "staged package must have .{expected_ext} extension"
        )));
    }
    let staging_dir = std::env::temp_dir().join("opendevice-install-staging");
    let staging_meta = std::fs::symlink_metadata(&staging_dir).map_err(|e| {
        AgentError::InvalidPath(format!("install staging directory unavailable: {e}"))
    })?;
    if staging_meta.file_type().is_symlink() || !staging_meta.is_dir() {
        return Err(AgentError::InvalidPath(
            "install staging directory is not a real directory".to_string(),
        ));
    }
    let canonical_staging = staging_dir.canonicalize().map_err(|e| {
        AgentError::InvalidPath(format!("failed to canonicalize staging directory: {e}"))
    })?;
    let canonical = path.canonicalize().map_err(|e| {
        AgentError::InvalidPath(format!("staged package is not accessible: {e}"))
    })?;
    if !canonical.starts_with(&canonical_staging) {
        return Err(AgentError::InvalidPath(
            "staged package path escapes opendevice-install-staging".to_string(),
        ));
    }
    let meta = std::fs::metadata(&canonical).map_err(|e| {
        AgentError::InvalidPath(format!("failed to stat staged package: {e}"))
    })?;
    if !meta.is_file() {
        return Err(AgentError::InvalidPath(
            "staged package must be a regular file".to_string(),
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_STAGED_PACKAGE_BYTES {
        return Err(AgentError::InvalidPath(format!(
            "staged package size {} is out of bounds (1..={} bytes)",
            meta.len(),
            MAX_STAGED_PACKAGE_BYTES
        )));
    }
    Ok(canonical)
}

/// Reads the per-launch `local_token` written by `farm` (all-in-one mode) to
/// `<log_dir>/local-session.json` when `server_url` targets loopback on the
/// matching port.
pub fn read_local_session_token_for_url(server_url: &str) -> Option<String> {
    let trimmed = server_url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("wss://"))?;
    let authority = rest.split('/').next()?;
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (h, after) = bracketed.split_once(']')?;
        let p = after.strip_prefix(':')?.parse::<u16>().ok()?;
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p.parse::<u16>().ok()?)
    } else {
        (
            authority,
            if trimmed.starts_with("https://") || trimmed.starts_with("wss://") {
                443
            } else {
                80
            },
        )
    };
    if !(host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1") {
        return None;
    }
    let path = local_log_dir().join(format!("local-session-{port}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let file_port = val.get("port")?.as_u64()?;
    if file_port != u64::from(port) {
        return None;
    }
    val.get("local_token")?
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToOwned::to_owned)
}

fn local_log_dir() -> std::path::PathBuf {
    if let Ok(explicit) = std::env::var("OPENDEVICE_LOG_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return std::path::PathBuf::from(trimmed);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return std::path::PathBuf::from(home)
                .join("Library")
                .join("Logs")
                .join("OpenDevice");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return std::path::PathBuf::from(local).join("OpenDevice").join("logs");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Ok(state) = std::env::var("XDG_STATE_HOME")
            && !state.trim().is_empty()
        {
            return std::path::PathBuf::from(state).join("opendevice").join("logs");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return std::path::PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("opendevice")
                .join("logs");
        }
    }
    std::env::temp_dir().join("opendevice-logs")
}

/// Truncates a discovery result to [`MAX_DEVICES_PER_HOST`], warning about the
/// devices that were ignored.
pub(crate) fn cap_discovered<T>(devices: Vec<T>, platform: &str) -> Vec<T> {
    if devices.len() <= MAX_DEVICES_PER_HOST {
        return devices;
    }
    tracing::warn!(
        platform,
        discovered = devices.len(),
        attached = MAX_DEVICES_PER_HOST,
        "more devices are attached than this host supports; ignoring the extras"
    );
    devices.into_iter().take(MAX_DEVICES_PER_HOST).collect()
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    use super::*;

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Runs `work` with a WARN-level subscriber that captures formatted logs.
    fn captured_warning<T>(work: impl FnOnce() -> T) -> (T, String) {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, work);
        (result, logs.text())
    }

    #[test]
    fn discovery_cap_keeps_sixteen_devices_and_warns() {
        let (capped, logs) =
            captured_warning(|| cap_discovered((0..17).collect::<Vec<_>>(), "test"));

        assert_eq!(capped, (0..16).collect::<Vec<_>>());
        assert!(logs.contains("17"), "missing discovered count: {logs}");
        assert!(logs.contains("ignoring"), "missing warning text: {logs}");
    }

    #[test]
    fn discovery_cap_leaves_short_lists_alone_without_warning() {
        let (capped, logs) =
            captured_warning(|| cap_discovered((0..16).collect::<Vec<_>>(), "test"));

        assert_eq!(capped, (0..16).collect::<Vec<_>>());
        assert!(logs.is_empty(), "unexpected warning: {logs}");
    }

    #[test]
    fn staged_package_validation_enforces_staging_dir_extension_and_regular_file() {
        let staging = std::env::temp_dir().join("opendevice-install-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let good = staging.join(format!("test-{}.apk", uuid::Uuid::new_v4()));
        std::fs::write(&good, b"PK\x03\x04dummy").unwrap();

        let canonical = validate_staged_package_path(&good, "apk").expect("valid staged apk");
        assert!(canonical.is_file());

        // Wrong extension rejected.
        assert!(validate_staged_package_path(&good, "ipa").is_err());

        // File outside staging dir rejected (blocks arbitrary host path read/install).
        let outside = std::env::temp_dir().join(format!("outside-{}.apk", uuid::Uuid::new_v4()));
        std::fs::write(&outside, b"outside").unwrap();
        assert!(validate_staged_package_path(&outside, "apk").is_err());

        // Relative path rejected.
        assert!(validate_staged_package_path(std::path::Path::new("app.apk"), "apk").is_err());

        let _ = std::fs::remove_file(&good);
        let _ = std::fs::remove_file(&outside);
    }
}
