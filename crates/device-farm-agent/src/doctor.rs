//! `--doctor` prerequisite checks for the host agent.
//!
//! The doctor never installs anything: it probes what is already on the host
//! and prints the exact per-OS install command for whatever is missing. Every
//! check is native Rust (PATH lookup, file probes, a short TCP connect), so
//! diagnosing a setup needs no shell runtime.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    Adb, AgentError,
    android::scrcpy_server_path,
    ios::{IosDeviceSource, UsbmuxdSource},
    secret_store::{KeyringStore, SecretStore},
};

/// Short timeout for the local usbmuxd TCP probe.
const TCP_TIMEOUT: Duration = Duration::from_millis(300);
/// Upper bound for the informational iPhone listing so a wedged usbmuxd
/// cannot make the doctor slow.
const IPHONE_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// One prerequisite check result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub required: bool,
    pub ok: bool,
    pub detail: String,
    pub hint: Option<String>,
}

impl Check {
    fn new(name: &'static str, required: bool, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            name,
            required,
            ok,
            detail: detail.into(),
            hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Inputs for [`run_checks_with`] (the CLI flags plus env fallbacks).
#[derive(Debug, Clone, Default)]
pub struct DoctorConfig {
    pub android: bool,
    pub ios: bool,
    /// Explicit `--adb` path (env fallback resolved by the caller).
    pub adb: Option<PathBuf>,
    /// Explicit `--scrcpy-server` jar (env fallback resolved by the caller).
    pub scrcpy_server: Option<PathBuf>,
    /// Configured data directory; a temp directory is probed when absent.
    pub data_dir: Option<PathBuf>,
    /// Overrides the PATH searched for `adb` (tests, embedded launches).
    pub path: Option<OsString>,
}

/// Formats the checks as a human-readable table.
///
/// Returns the text and whether every required check passed.
pub fn render(checks: &[Check]) -> (String, bool) {
    let mut out = String::from("device-farm-agent prerequisite doctor\n");
    for check in checks {
        let status = match (check.ok, check.required) {
            (true, _) => "ok",
            (false, true) => "fail",
            (false, false) => "warn",
        };
        out.push_str(&format!("[{status}] {}: {}\n", check.name, check.detail));
        if !check.ok
            && let Some(hint) = &check.hint
        {
            out.push_str(&format!("       hint: {hint}\n"));
        }
    }
    let failed_required = checks
        .iter()
        .filter(|check| check.required && !check.ok)
        .count();
    if failed_required == 0 {
        out.push_str("all required checks passed\n");
    } else {
        out.push_str(&format!("{failed_required} required check(s) failed\n"));
    }
    (out, failed_required == 0)
}

/// Runs the common checks plus the Android/iOS checks selected by the flags.
///
/// With neither flag both backends are checked informationally (nothing is
/// required), matching the CLI's default mode.
pub fn run_checks(android: bool, ios: bool) -> Vec<Check> {
    run_checks_with(&DoctorConfig {
        android,
        ios,
        adb: env_path("ADB"),
        scrcpy_server: env_path("SCRCPY_SERVER"),
        data_dir: env_path("LDF_DATA_DIR"),
        path: None,
    })
}

/// Like [`run_checks`], with explicit paths from the parsed CLI options.
pub fn run_checks_with(config: &DoctorConfig) -> Vec<Check> {
    run_checks_using(config, &KeyringStore::default())
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Testable core of [`run_checks_with`] with an injectable secret store.
fn run_checks_using(config: &DoctorConfig, store: &dyn SecretStore) -> Vec<Check> {
    let mut checks = vec![
        data_dir_check(config.data_dir.as_deref()),
        key_store_check(store),
    ];
    // With no backend flag both backends are probed, but nothing is required.
    let both = !config.android && !config.ios;
    if config.android || both {
        checks.extend(android_checks(config, config.android));
    }
    if config.ios || both {
        checks.extend(ios_checks(config.ios));
    }
    checks
}

/// Probes the configured data directory (or a temp one) with a write/delete.
fn data_dir_check(configured: Option<&Path>) -> Check {
    let temporary = configured.is_none();
    let dir = match configured {
        Some(dir) => dir.to_path_buf(),
        None => std::env::temp_dir().join(format!("device-farm-doctor-{}", uuid::Uuid::new_v4())),
    };
    let probe = dir.join(format!(".doctor-probe-{}", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&probe, b"probe")?;
        std::fs::remove_file(&probe)?;
        Ok(())
    })();
    if temporary {
        let _ = std::fs::remove_dir_all(&dir);
    }
    match result {
        Ok(()) => Check::new(
            "data directory writable",
            true,
            true,
            dir.display().to_string(),
        ),
        Err(error) => Check::new(
            "data directory writable",
            true,
            false,
            format!("{}: {error}", dir.display()),
        )
        .with_hint("choose a writable directory with --data-dir or LDF_DATA_DIR"),
    }
}

/// Round-trips a throwaway entry through the OS secret store.
///
/// Never required: a failure only means the keystore falls back to its
/// restricted-permission key file.
fn key_store_check(store: &dyn SecretStore) -> Check {
    let account = format!("doctor-probe:{}", uuid::Uuid::new_v4());
    let secret = b"doctor-probe";
    let result = (|| -> Result<(), AgentError> {
        store.delete(&account)?;
        store.store(&account, secret)?;
        match store.load(&account)? {
            Some(loaded) if loaded == secret => Ok(()),
            Some(_) => Err(AgentError::Internal(
                "the OS secret store returned a different value".to_string(),
            )),
            None => Err(AgentError::Internal(
                "the OS secret store lost the probe entry".to_string(),
            )),
        }
    })();
    // Always clean up the probe entry, even after a failed round trip.
    let cleanup = store.delete(&account);
    match result.and(cleanup) {
        Ok(()) => Check::new(
            "key store",
            false,
            true,
            "OS secret store round trip succeeded",
        ),
        Err(error) => Check::new(
            "key store",
            false,
            false,
            format!("OS secret store unavailable: {error}"),
        )
        .with_hint(
            "the agent falls back to the restricted-permission key file in the data directory",
        ),
    }
}

fn android_checks(config: &DoctorConfig, required: bool) -> Vec<Check> {
    let mut checks = Vec::new();
    let adb = match &config.path {
        Some(path_env) => Adb::resolve_in(config.adb.clone(), Some(path_env.clone())),
        None => Adb::resolve(config.adb.clone()),
    };
    match &adb {
        Ok(adb) => checks.push(Check::new(
            "adb",
            required,
            true,
            adb.program.display().to_string(),
        )),
        Err(error) => {
            checks.push(Check::new("adb", required, false, error.to_string()).with_hint(adb_hint()))
        }
    }

    let scrcpy = scrcpy_server_path(config.scrcpy_server.clone());
    if scrcpy.is_file() {
        checks.push(Check::new(
            "scrcpy-server",
            required,
            true,
            scrcpy.display().to_string(),
        ));
    } else {
        checks.push(
            Check::new(
                "scrcpy-server",
                required,
                false,
                format!("not found at {}", scrcpy.display()),
            )
            .with_hint(scrcpy_hint()),
        );
    }

    if let Ok(adb) = adb {
        checks.push(android_devices_check(&adb));
    }
    checks
}

/// Informational list of the devices `adb` currently sees.
fn android_devices_check(adb: &Adb) -> Check {
    match adb.devices() {
        Ok(devices) if devices.is_empty() => Check::new(
            "attached Android devices",
            false,
            true,
            "none (enable USB debugging and authorize this host)",
        ),
        Ok(devices) => {
            let detail = devices
                .iter()
                .map(|device| match &device.model {
                    Some(model) => format!("{} ({model})", device.serial),
                    None => device.serial.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            Check::new("attached Android devices", false, true, detail)
        }
        Err(error) => Check::new("attached Android devices", false, false, error.to_string())
            .with_hint("check `adb devices -l` and authorize the device on its screen"),
    }
}

fn ios_checks(required: bool) -> Vec<Check> {
    let (ok, detail, hint) = usbmuxd_probe();
    let mut checks = vec![Check::new("USB multiplexer", required, ok, detail).with_hint(hint)];
    // Device discovery is only meaningful once usbmuxd answers.
    if ok {
        checks.push(attached_iphones_check());
    }
    checks
}

/// Probes the platform usbmuxd endpoint: its Unix socket on macOS/Linux or
/// TCP `127.0.0.1:27015` on Windows.
fn usbmuxd_probe() -> (bool, String, String) {
    let os = HostOs::current();
    let socket = Path::new("/var/run/usbmuxd");
    match os {
        HostOs::Windows => match tcp_probe("127.0.0.1:27015") {
            Ok(()) => (
                true,
                "127.0.0.1:27015 reachable".to_string(),
                usbmuxd_hint(os),
            ),
            Err(error) => (
                false,
                format!("127.0.0.1:27015 not reachable: {error}"),
                usbmuxd_hint(os),
            ),
        },
        HostOs::Macos => usbmuxd_socket_probe(os, socket),
        HostOs::Linux => {
            if socket.exists() {
                usbmuxd_socket_probe(os, socket)
            } else {
                match tcp_probe("127.0.0.1:27015") {
                    Ok(()) => (
                        true,
                        "127.0.0.1:27015 reachable".to_string(),
                        usbmuxd_hint(os),
                    ),
                    Err(error) => (
                        false,
                        format!(
                            "{} not found and 127.0.0.1:27015 not reachable: {error}",
                            socket.display()
                        ),
                        usbmuxd_hint(os),
                    ),
                }
            }
        }
    }
}

fn usbmuxd_socket_probe(os: HostOs, socket: &Path) -> (bool, String, String) {
    if socket.exists() {
        (
            true,
            format!("{} found", socket.display()),
            usbmuxd_hint(os),
        )
    } else {
        (
            false,
            format!("{} not found", socket.display()),
            usbmuxd_hint(os),
        )
    }
}

/// Bounded TCP connect so a firewalled port can never hang the doctor.
fn tcp_probe(addr: &str) -> Result<(), String> {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = addr
        .parse()
        .map_err(|error| format!("invalid address {addr}: {error}"))?;
    TcpStream::connect_timeout(&addr, TCP_TIMEOUT)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Informational list of USB iPhones/iPads reported by usbmuxd.
fn attached_iphones_check() -> Check {
    match list_iphones() {
        Ok(udids) if udids.is_empty() => Check::new("attached iPhones", false, true, "none"),
        Ok(udids) => Check::new("attached iPhones", false, true, udids.join(", ")),
        Err(error) => Check::new("attached iPhones", false, false, error).with_hint(
            "connect the iPhone over USB, unlock it, tap Trust, and enable Developer Mode",
        ),
    }
}

/// Lists attached iOS devices through the same usbmuxd source the backend uses.
///
/// The doctor is synchronous but may already run inside a Tokio runtime, so the
/// async discovery gets its own current-thread runtime on a scoped thread
/// instead of nesting runtimes.
fn list_iphones() -> Result<Vec<String>, String> {
    std::thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("failed to start the device probe runtime: {error}"))?;
        runtime.block_on(async {
            let source = UsbmuxdSource::new(None, "device-farm-agent-doctor")
                .map_err(|error| error.to_string())?;
            let entries = tokio::time::timeout(IPHONE_LIST_TIMEOUT, source.devices())
                .await
                .map_err(|_| "iPhone discovery timed out".to_string())?
                .map_err(|error| error.to_string())?;
            Ok(entries.into_iter().map(|entry| entry.udid).collect())
        })
    })
    .join()
    .map_err(|_| "the iPhone discovery probe panicked".to_string())?
}

fn adb_install_command(os: HostOs) -> &'static str {
    match os {
        HostOs::Windows => "winget install Google.PlatformTools",
        HostOs::Macos => "brew install --cask android-platform-tools",
        HostOs::Linux => "sudo apt install android-tools-adb",
    }
}

fn adb_hint() -> String {
    format!(
        "install Android platform-tools: {}; or pass --adb <path> / set ADB",
        adb_install_command(HostOs::current())
    )
}

fn scrcpy_install_command(os: HostOs) -> &'static str {
    match os {
        HostOs::Windows => "winget install Genymobile.scrcpy",
        HostOs::Macos => "brew install scrcpy",
        HostOs::Linux => "sudo apt install scrcpy",
    }
}

fn scrcpy_hint() -> String {
    format!(
        "set SCRCPY_SERVER to the scrcpy-server jar (install scrcpy: {}) or pass --scrcpy-server <path>",
        scrcpy_install_command(HostOs::current())
    )
}

fn usbmuxd_hint(os: HostOs) -> String {
    match os {
        HostOs::Windows => {
            "install Apple Mobile Device Support: winget install Apple.AppleMobileDeviceSupport (or Apple Devices from the Microsoft Store)"
                .to_string()
        }
        HostOs::Macos => {
            "usbmuxd ships with macOS; reconnect the iPhone over USB and tap Trust".to_string()
        }
        HostOs::Linux => {
            "install usbmuxd and the libimobiledevice udev rules: sudo apt install usbmuxd"
                .to_string()
        }
    }
}

/// Appends the `--doctor` pointer to a backend discovery error.
pub(crate) fn with_doctor_hint(error: AgentError) -> AgentError {
    match error {
        AgentError::Internal(message) if !message.contains("--doctor") => {
            AgentError::Internal(format!("{message} (run device-farm-agent --doctor)"))
        }
        other => other,
    }
}

/// Host OS used to pick install hints (all variants are testable everywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostOs {
    Windows,
    Macos,
    Linux,
}

impl HostOs {
    fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_store::MockStore;

    fn find<'a>(checks: &'a [Check], name: &str) -> &'a Check {
        checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("missing check {name:?} in {checks:?}"))
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-doctor-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn empty_path() -> OsString {
        OsString::from(temp_dir("empty-path"))
    }

    #[cfg(unix)]
    fn fake_adb(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join("adb");
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             if [ \"$1\" = \"devices\" ]; then\n\
               echo 'List of devices attached'\n\
               echo 'emulator-5554          device model:Pixel_8_Pro device:emu64xa transport_id:1'\n\
             fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn android_config(path: OsString, data_dir: &Path) -> DoctorConfig {
        DoctorConfig {
            android: true,
            path: Some(path),
            data_dir: Some(data_dir.to_path_buf()),
            scrcpy_server: Some(data_dir.join("scrcpy-server.jar")),
            ..DoctorConfig::default()
        }
    }

    #[test]
    fn render_reports_success_when_every_required_check_passes() {
        let checks = vec![
            Check {
                name: "data directory writable",
                required: true,
                ok: true,
                detail: "/tmp/data".to_string(),
                hint: None,
            },
            Check {
                name: "adb",
                required: true,
                ok: true,
                detail: "/usr/bin/adb".to_string(),
                hint: None,
            },
        ];
        let (table, ok) = render(&checks);
        assert!(ok);
        assert!(
            table.contains("[ok] data directory writable: /tmp/data"),
            "{table}"
        );
        assert!(table.contains("[ok] adb: /usr/bin/adb"), "{table}");
        assert!(table.contains("all required checks passed"), "{table}");
    }

    #[test]
    fn render_fails_and_shows_the_hint_for_a_required_failure() {
        let checks = vec![Check {
            name: "adb",
            required: true,
            ok: false,
            detail: "adb not found on PATH".to_string(),
            hint: Some("install platform-tools".to_string()),
        }];
        let (table, ok) = render(&checks);
        assert!(!ok);
        assert!(
            table.contains("[fail] adb: adb not found on PATH"),
            "{table}"
        );
        assert!(table.contains("hint: install platform-tools"), "{table}");
        assert!(table.contains("1 required check(s) failed"), "{table}");
    }

    #[test]
    fn render_warns_for_an_optional_failure_but_still_passes() {
        let checks = vec![Check {
            name: "key store",
            required: false,
            ok: false,
            detail: "OS secret store unavailable".to_string(),
            hint: Some("using the key file fallback".to_string()),
        }];
        let (table, ok) = render(&checks);
        assert!(ok);
        assert!(
            table.contains("[warn] key store: OS secret store unavailable"),
            "{table}"
        );
        assert!(
            table.contains("hint: using the key file fallback"),
            "{table}"
        );
        assert!(!table.contains("required check(s) failed"), "{table}");
        assert!(table.contains("all required checks passed"), "{table}");
    }

    #[test]
    fn render_never_prints_a_hint_for_a_passing_check() {
        let checks = vec![Check {
            name: "adb",
            required: true,
            ok: true,
            detail: "/usr/bin/adb".to_string(),
            hint: Some("should not print".to_string()),
        }];
        let (table, ok) = render(&checks);
        assert!(ok);
        assert!(!table.contains("should not print"), "{table}");
    }

    #[cfg(unix)]
    #[test]
    fn run_checks_marks_adb_and_scrcpy_required_and_missing_for_android() {
        let dir = temp_dir("missing");
        let config = android_config(empty_path(), &dir);
        let checks = run_checks_using(&config, &MockStore::new());

        let adb = find(&checks, "adb");
        assert!(adb.required);
        assert!(!adb.ok);
        assert!(
            adb.hint
                .as_deref()
                .is_some_and(|hint| hint.contains("--adb")),
            "{adb:?}"
        );

        let scrcpy = find(&checks, "scrcpy-server");
        assert!(scrcpy.required);
        assert!(!scrcpy.ok);
        assert!(
            scrcpy
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("SCRCPY_SERVER")),
            "{scrcpy:?}"
        );

        let data = find(&checks, "data directory writable");
        assert!(data.ok, "{data:?}");

        // iOS checks only run for --ios (or when no backend is selected).
        assert!(checks.iter().all(|check| check.name != "USB multiplexer"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_checks_accepts_a_fake_adb_and_lists_devices() {
        let bin = temp_dir("bin");
        fake_adb(&bin);
        let data = temp_dir("data");
        let jar = data.join("scrcpy-server.jar");
        std::fs::write(&jar, b"jar").unwrap();
        let config = DoctorConfig {
            android: true,
            path: Some(bin.clone().into_os_string()),
            data_dir: Some(data.clone()),
            scrcpy_server: Some(jar),
            ..DoctorConfig::default()
        };
        let checks = run_checks_using(&config, &MockStore::new());

        let adb = find(&checks, "adb");
        assert!(adb.ok, "{adb:?}");
        assert!(adb.detail.ends_with("adb"), "{adb:?}");

        let scrcpy = find(&checks, "scrcpy-server");
        assert!(scrcpy.ok, "{scrcpy:?}");

        let devices = find(&checks, "attached Android devices");
        assert!(!devices.required);
        assert!(devices.ok, "{devices:?}");
        assert!(devices.detail.contains("emulator-5554"), "{devices:?}");
        assert!(devices.detail.contains("Pixel 8 Pro"), "{devices:?}");
        let _ = std::fs::remove_dir_all(bin);
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn run_checks_marks_backend_checks_optional_when_no_backend_is_selected() {
        let data = temp_dir("defaults");
        let config = DoctorConfig {
            path: Some(empty_path()),
            data_dir: Some(data.clone()),
            scrcpy_server: Some(data.join("missing.jar")),
            ..DoctorConfig::default()
        };
        let checks = run_checks_using(&config, &MockStore::new());
        assert!(!find(&checks, "adb").required);
        assert!(!find(&checks, "scrcpy-server").required);
        // Both backends are probed informationally.
        assert!(checks.iter().any(|check| check.name == "USB multiplexer"));
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn run_checks_marks_the_usb_multiplexer_required_for_ios() {
        let data = temp_dir("ios");
        let config = DoctorConfig {
            ios: true,
            data_dir: Some(data.clone()),
            ..DoctorConfig::default()
        };
        let checks = run_checks_using(&config, &MockStore::new());
        let mux = find(&checks, "USB multiplexer");
        assert!(mux.required);
        // Android checks are not run for --ios on a non-default selection.
        assert!(checks.iter().all(|check| check.name != "adb"));
        let _ = std::fs::remove_dir_all(data);
    }

    #[cfg(unix)]
    #[test]
    fn key_store_round_trip_passes_with_a_working_store() {
        let data = temp_dir("keyring-ok");
        let config = android_config(empty_path(), &data);
        let checks = run_checks_using(&config, &MockStore::new());
        let key = find(&checks, "key store");
        assert!(!key.required);
        assert!(key.ok, "{key:?}");
        let _ = std::fs::remove_dir_all(data);
    }

    #[cfg(unix)]
    #[test]
    fn key_store_failure_is_optional_and_points_at_the_file_fallback() {
        let data = temp_dir("keyring");
        let config = android_config(empty_path(), &data);
        let checks = run_checks_using(&config, &MockStore::new().fail_store());
        let key = find(&checks, "key store");
        assert!(!key.required);
        assert!(!key.ok);
        assert!(
            key.hint
                .as_deref()
                .is_some_and(|hint| hint.contains("key file")),
            "{key:?}"
        );
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn data_directory_failure_is_required() {
        let dir = temp_dir("data-file");
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let config = DoctorConfig {
            path: Some(empty_path()),
            data_dir: Some(file.join("nested")),
            scrcpy_server: Some(dir.join("missing.jar")),
            ..DoctorConfig::default()
        };
        let checks = run_checks_using(&config, &MockStore::new());
        let data = find(&checks, "data directory writable");
        assert!(data.required);
        assert!(!data.ok);
        assert!(data.hint.is_some(), "{data:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn usbmuxd_socket_probe_reports_found_and_missing_paths() {
        let dir = temp_dir("mux");
        let socket = dir.join("usbmuxd");
        std::fs::write(&socket, b"").unwrap();

        let (ok, detail, _) = usbmuxd_socket_probe(HostOs::Macos, &socket);
        assert!(ok, "{detail}");
        assert!(detail.contains("usbmuxd"), "{detail}");

        let (ok, detail, hint) = usbmuxd_socket_probe(HostOs::Linux, &dir.join("missing"));
        assert!(!ok);
        assert!(detail.contains("not found"), "{detail}");
        assert!(hint.contains("usbmuxd"), "{hint}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tcp_probe_reaches_a_listening_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        assert!(tcp_probe(&addr).is_ok());
    }

    #[test]
    fn per_os_hints_name_the_expected_install_commands() {
        assert_eq!(
            adb_install_command(HostOs::Windows),
            "winget install Google.PlatformTools"
        );
        assert_eq!(
            adb_install_command(HostOs::Macos),
            "brew install --cask android-platform-tools"
        );
        assert!(adb_install_command(HostOs::Linux).contains("android-tools"));

        assert_eq!(
            scrcpy_install_command(HostOs::Windows),
            "winget install Genymobile.scrcpy"
        );
        assert_eq!(scrcpy_install_command(HostOs::Macos), "brew install scrcpy");
        assert!(scrcpy_install_command(HostOs::Linux).contains("scrcpy"));

        assert!(
            usbmuxd_hint(HostOs::Windows).contains("Apple.AppleMobileDeviceSupport"),
            "{}",
            usbmuxd_hint(HostOs::Windows)
        );
        assert!(
            usbmuxd_hint(HostOs::Macos).contains("ships with macOS"),
            "{}",
            usbmuxd_hint(HostOs::Macos)
        );
        assert!(
            usbmuxd_hint(HostOs::Linux).contains("usbmuxd"),
            "{}",
            usbmuxd_hint(HostOs::Linux)
        );
    }

    #[test]
    fn doctor_hint_is_appended_once() {
        let error = with_doctor_hint(AgentError::Internal("adb not found".to_string()));
        assert_eq!(
            error.to_string(),
            "internal error: adb not found (run device-farm-agent --doctor)"
        );
        let again = with_doctor_hint(error);
        assert_eq!(again.to_string().matches("--doctor").count(), 1);
    }
}
