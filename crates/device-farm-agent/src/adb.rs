//! Thin, argument-array-only wrapper around the external `adb` CLI.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::AgentError;

/// Upper bound for best-effort cleanup commands such as `forward --remove`.
const CLEANUP_COMMAND_TIMEOUT: Duration = Duration::from_millis(500);
/// Upper bound for regular adb invocations so a wedged adb cannot hang a
/// session task (or the runtime at shutdown) forever.
const ADB_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum number of stderr characters quoted in an adb error message.
const MAX_ERROR_STDERR_CHARS: usize = 4096;
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Resolved `adb` executable path.
#[derive(Debug, Clone)]
pub struct Adb {
    pub program: PathBuf,
}

/// One attached device reported by `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub model: Option<String>,
    pub device: Option<String>,
}

impl Adb {
    /// Resolve an explicit `adb` path (must exist), find `adb` on `PATH`, or
    /// fall back to standard OS SDK / package-manager locations (important for
    /// macOS `.app` bundles that launch without a shell `PATH`).
    pub fn resolve(explicit: Option<PathBuf>) -> Result<Self, AgentError> {
        if let Some(path) = explicit {
            return Self::resolve_in(Some(path), None);
        }
        if let Ok(found) = Self::resolve_in(None, std::env::var_os("PATH")) {
            return Ok(found);
        }
        for candidate in default_adb_fallbacks() {
            if candidate.is_file() {
                return Ok(Self { program: candidate });
            }
        }
        Err(AgentError::Internal(
            "adb not found on PATH; install Android platform-tools, pass --adb, or set ADB"
                .to_string(),
        ))
    }

    /// Like [`Adb::resolve`], but searches `path_env` instead of the process
    /// `PATH` (the doctor probes an explicit PATH in tests).
    pub(crate) fn resolve_in(
        explicit: Option<PathBuf>,
        path_env: Option<OsString>,
    ) -> Result<Self, AgentError> {
        if let Some(path) = explicit {
            if path.is_file() {
                return Ok(Self { program: path });
            }
            return Err(AgentError::Internal(format!(
                "adb not found at {} (pass an existing executable with --adb or ADB)",
                path.display()
            )));
        }

        let names: &[&str] = if cfg!(windows) {
            &["adb.exe", "adb"]
        } else {
            &["adb"]
        };
        if let Some(path_env) = path_env {
            for dir in std::env::split_paths(&path_env) {
                for name in names {
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return Ok(Self { program: candidate });
                    }
                }
            }
        }
        Err(AgentError::Internal(
            "adb not found on PATH; install Android platform-tools, pass --adb, or set ADB"
                .to_string(),
        ))
    }

    /// List attached devices in the `device` state via `adb devices -l`.
    pub fn devices(&self) -> Result<Vec<AdbDevice>, AgentError> {
        let args = vec!["devices".to_string(), "-l".to_string()];
        let output = self.run_capture(&args, "devices")?;
        Ok(parse_devices(&output))
    }

    /// Run `adb -s <serial> shell <args...>` and capture stdout.
    pub fn shell(&self, serial: &str, args: &[String]) -> Result<String, AgentError> {
        let mut argv = vec!["shell".to_string()];
        argv.extend_from_slice(args);
        let argv = exec_args(serial, &argv);
        self.run_capture(&argv, "shell")
    }

    /// Run `adb -s <serial> install -r -t <apk>` within `timeout`.
    pub(crate) fn install(
        &self,
        serial: &str,
        apk: &Path,
        timeout: Duration,
    ) -> Result<(), AgentError> {
        let args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("install"),
            OsString::from("-r"),
            OsString::from("-t"),
            apk.as_os_str().to_os_string(),
        ];
        self.run_command(args, "install", timeout).map(|_| ())
    }

    /// Run `adb -s <serial> push <local> <remote>`.
    pub fn push(&self, serial: &str, local: &Path, remote: &str) -> Result<(), AgentError> {
        let args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("push"),
            local.as_os_str().to_os_string(),
            OsString::from(remote),
        ];
        self.run_command(args, "push", ADB_COMMAND_TIMEOUT)
            .map(|_| ())
    }

    /// Run `adb -s <serial> forward tcp:0 <remote>` and parse the local port.
    pub fn forward_tcp(&self, serial: &str, remote: &str) -> Result<u16, AgentError> {
        let args = exec_args(
            serial,
            &[
                "forward".to_string(),
                "tcp:0".to_string(),
                remote.to_string(),
            ],
        );
        let output = self.run_capture(&args, "forward")?;
        let port_text = output.trim();
        port_text
            .parse::<u16>()
            .map_err(|_| AgentError::Internal(format!("invalid adb forward port: {port_text:?}")))
    }

    /// Best-effort `adb -s <serial> forward --remove tcp:<port>`.
    ///
    /// Bounded so it is safe to call synchronously from a drop guard during
    /// runtime/process shutdown as well as from normal session cleanup.
    pub fn remove_forward(&self, serial: &str, port: u16) {
        let mut cmd = Command::new(&self.program);
        cmd.arg("-s")
            .arg(serial)
            .arg("forward")
            .arg("--remove")
            .arg(format!("tcp:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = match cmd.spawn()
        {
            Ok(child) => child,
            Err(error) => {
                tracing::debug!(
                    serial = %serial,
                    port,
                    error = %error,
                    "adb forward --remove failed to run"
                );
                return;
            }
        };
        let deadline = Instant::now() + CLEANUP_COMMAND_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        tracing::debug!(
                            serial = %serial,
                            port,
                            status = %status,
                            "adb forward --remove failed"
                        );
                    }
                    return;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        tracing::debug!(
                            serial = %serial,
                            port,
                            "adb forward --remove timed out"
                        );
                        return;
                    }
                    std::thread::sleep(COMMAND_POLL_INTERVAL);
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::debug!(
                        serial = %serial,
                        port,
                        error = %error,
                        "adb forward --remove wait failed"
                    );
                    return;
                }
            }
        }
    }

    fn run_capture(&self, args: &[String], label: &str) -> Result<String, AgentError> {
        self.run_command(args, label, ADB_COMMAND_TIMEOUT)
    }

    /// Runs adb while draining stdout/stderr on reader threads, killing the
    /// child once `timeout` expires. `spawn_blocking` closures cannot be
    /// cancelled by tokio, so this deadline is what keeps a wedged adb from
    /// hanging a session task or the runtime at shutdown.
    fn run_command<I, S>(
        &self,
        args: I,
        label: &str,
        timeout: Duration,
    ) -> Result<String, AgentError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd
            .spawn()
            .map_err(|error| AgentError::Internal(format!("failed to run adb {label}: {error}")))?;
        let stdout_reader = spawn_pipe_reader(child.stdout.take());
        let stderr_reader = spawn_pipe_reader(child.stderr.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(AgentError::Internal(format!(
                            "adb command timed out after {timeout:?}: {label}"
                        )));
                    }
                    std::thread::sleep(COMMAND_POLL_INTERVAL);
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AgentError::Internal(format!(
                        "failed to wait for adb {label}: {error}"
                    )));
                }
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        if !status.success() {
            // Bound what a chatty or hostile adb can put into an error that
            // may be logged or surfaced by the admin API.
            let stderr = String::from_utf8_lossy(&stderr);
            let stderr: String = stderr.trim().chars().take(MAX_ERROR_STDERR_CHARS).collect();
            return Err(AgentError::Internal(format!(
                "adb {label} failed ({status}): {stderr}"
            )));
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
}

/// Drains one child pipe to EOF on a background thread.
fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> std::thread::JoinHandle<Vec<u8>> {
    let mut pipe = pipe;
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

/// Parse `adb devices -l` output, keeping only devices in the `device` state.
pub fn parse_devices(output: &str) -> Vec<AdbDevice> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 2 || fields[1] != "device" {
            continue;
        }
        let mut model = None;
        let mut device = None;
        for field in &fields[2..] {
            if let Some(value) = field.strip_prefix("model:") {
                let value = value.replace('_', " ");
                if !value.is_empty() {
                    model = Some(value);
                }
            } else if let Some(value) = field.strip_prefix("device:")
                && !value.is_empty()
            {
                device = Some(value.to_string());
            }
        }
        devices.push(AdbDevice {
            serial: fields[0].to_string(),
            model,
            device,
        });
    }
    devices
}

/// Standard SDK and package-manager locations checked when `adb` is not on
/// `PATH` (for example, macOS `.app` bundles launched from Finder/Dock).
fn default_adb_fallbacks() -> Vec<PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut paths = Vec::new();
    for env_key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(root) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
            paths.push(PathBuf::from(root).join("platform-tools").join(exe));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            paths.push(
                PathBuf::from(home)
                    .join("Library")
                    .join("Android")
                    .join("sdk")
                    .join("platform-tools")
                    .join(exe),
            );
        }
        paths.push(PathBuf::from("/opt/homebrew/bin").join(exe));
        paths.push(PathBuf::from("/usr/local/bin").join(exe));
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            paths.push(
                PathBuf::from(&local)
                    .join("Android")
                    .join("Sdk")
                    .join("platform-tools")
                    .join(exe),
            );
            let winget = PathBuf::from(local)
                .join("Microsoft")
                .join("WinGet")
                .join("Packages");
            if let Ok(entries) = std::fs::read_dir(winget) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with("Google.PlatformTools") {
                        paths.push(entry.path().join("platform-tools").join(exe));
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            paths.push(
                PathBuf::from(home)
                    .join("Android")
                    .join("Sdk")
                    .join("platform-tools")
                    .join(exe),
            );
        }
        paths.push(PathBuf::from("/usr/bin").join(exe));
        paths.push(PathBuf::from("/usr/local/bin").join(exe));
    }
    paths
}

/// Prefix `adb` arguments with `-s <serial>`.
pub fn exec_args(serial: &str, args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    out.push("-s".to_string());
    out.push(serial.to_string());
    out.extend(args.iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_devices_keeps_ready_devices_and_skips_other_states() {
        let output = "\
List of devices attached
emulator-5554          device product:sdk_gphone64_x86_64 model:Pixel_8_Pro device:emu64xa transport_id:1
R58N123ABC             device usb:1-1 product:beyond1q model:SM_G973F device:beyond1q transport_id:2
192.168.1.20:5555      offline transport_id:3
R58N999XYZ             unauthorized usb:1-2 transport_id:4
????????????           no permissions (user in plugdev group); see [http://developer.android.com/tools/device.html] usb:1-3 transport_id:5
R58N000AAA             device transport_id:6
";
        let devices = parse_devices(output);
        assert_eq!(
            devices,
            vec![
                AdbDevice {
                    serial: "emulator-5554".to_string(),
                    model: Some("Pixel 8 Pro".to_string()),
                    device: Some("emu64xa".to_string()),
                },
                AdbDevice {
                    serial: "R58N123ABC".to_string(),
                    model: Some("SM G973F".to_string()),
                    device: Some("beyond1q".to_string()),
                },
                AdbDevice {
                    serial: "R58N000AAA".to_string(),
                    model: None,
                    device: None,
                },
            ]
        );
    }

    #[test]
    fn parse_devices_ignores_header_and_blank_lines() {
        assert!(parse_devices("List of devices attached\n\n").is_empty());
        assert!(parse_devices("").is_empty());
    }

    #[test]
    fn exec_args_prefixes_serial() {
        let args = vec!["shell".to_string(), "wm".to_string(), "size".to_string()];
        assert_eq!(
            exec_args("emulator-5554", &args),
            vec!["-s", "emulator-5554", "shell", "wm", "size"]
        );
        assert_eq!(exec_args("SER", &[]), vec!["-s", "SER"]);
    }

    #[test]
    fn resolve_rejects_missing_explicit_path() {
        let missing = std::env::temp_dir().join(format!(
            "device-farm-agent-missing-adb-{}",
            uuid::Uuid::new_v4()
        ));
        let error = Adb::resolve(Some(missing)).expect_err("missing adb path must fail");
        assert!(matches!(error, AgentError::Internal(_)));
        assert!(error.to_string().contains("adb not found"));
    }

    #[cfg(unix)]
    #[test]
    fn run_capture_times_out_and_kills_wedged_adb() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-adb-timeout-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("adb");
        let pid_file = dir.join("pid");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nwhile true; do sleep 1; done\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let adb = Adb { program: script };
        let started = Instant::now();
        let error = adb
            .run_command(&["devices".to_string()], "devices", Duration::from_secs(1))
            .expect_err("wedged adb must time out");
        assert!(matches!(error, AgentError::Internal(_)));
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));

        // The script writes its pid as its first action; allow for slow
        // process startup on loaded machines before reading it.
        let pid_deadline = Instant::now() + Duration::from_secs(2);
        let pid = loop {
            if let Ok(content) = std::fs::read_to_string(&pid_file) {
                let pid = content.trim().to_string();
                if !pid.is_empty() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < pid_deadline,
                "fake adb never wrote its pid"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let status = Command::new("kill").arg("-0").arg(&pid).status().unwrap();
        assert!(!status.success(), "wedged adb child {pid} was not killed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
