//! Lightweight, non-blocking host readiness checks shown in the empty state
//! so first-time users immediately see whether iOS USB, Android USB, and
//! Direct P2P are ready — and the exact 1-step fix if something is missing
//! (such as `adb`, Windows Apple Devices / `usbmuxd`, or an unauthorized
//! Android USB Debugging prompt).

#[cfg(target_os = "windows")]
use std::{net::TcpStream, time::Duration};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

/// One row in the empty-state Host Readiness checklist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadinessItem {
    pub(crate) label: &'static str,
    pub(crate) ok: bool,
    pub(crate) detail: String,
    /// Optional actionable command or instruction shown when `!ok`.
    pub(crate) hint: Option<String>,
    /// True when `hint` is a runnable terminal command (shows 1-click Copy).
    pub(crate) hint_is_command: bool,
}

/// Snapshot of the local computer's USB & P2P readiness.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostReadiness {
    pub(crate) checked: bool,
    pub(crate) items: Vec<ReadinessItem>,
}

/// Non-blocking background runner for [`HostReadiness`].
#[derive(Clone, Default)]
pub(crate) struct ReadinessClient {
    inner: Arc<ReadinessInner>,
}

#[derive(Default)]
struct ReadinessInner {
    snapshot: Mutex<Option<HostReadiness>>,
    dirty: Mutex<bool>,
    waker: Mutex<Option<rune::Waker>>,
}

impl ReadinessClient {
    pub(crate) fn set_waker(&self, waker: rune::Waker) {
        *self
            .inner
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }

    pub(crate) fn take_update(&self) -> Option<HostReadiness> {
        let mut dirty = self
            .inner
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*dirty {
            return None;
        }
        *dirty = false;
        self.inner
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Runs the native host readiness probe on a background thread and wakes
    /// the UI when ready. Safe to call on startup and on manual re-check.
    pub(crate) fn probe(&self) {
        let client = self.clone();
        std::thread::Builder::new()
            .name("opendevice-readiness".to_string())
            .spawn(move || {
                let result = collect_readiness();
                *client
                    .inner
                    .snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                *client
                    .inner
                    .dirty
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                if let Some(waker) = client
                    .inner
                    .waker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                {
                    waker();
                }
            })
            .ok();
    }
}

fn collect_readiness() -> HostReadiness {
    HostReadiness {
        checked: true,
        items: vec![check_ios_usb(), check_android_usb(), check_p2p()],
    }
}

fn check_ios_usb() -> ReadinessItem {
    #[cfg(target_os = "macos")]
    {
        if Path::new("/var/run/usbmuxd").exists() {
            ReadinessItem {
                label: "iOS USB",
                ok: true,
                detail: "Tap Trust & enable Developer Mode on iPhone".to_string(),
                hint: None,
                hint_is_command: false,
            }
        } else {
            ReadinessItem {
                label: "iOS USB",
                ok: false,
                detail: "Apple usbmuxd socket not found".to_string(),
                hint: Some("Restart your Mac or reconnect the USB cable".to_string()),
                hint_is_command: false,
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let addr: std::net::SocketAddr = "127.0.0.1:27015".parse().expect("valid loopback");
        if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
            ReadinessItem {
                label: "iOS USB",
                ok: true,
                detail: "Tap Trust & enable Developer Mode on iPhone".to_string(),
                hint: None,
                hint_is_command: false,
            }
        } else {
            ReadinessItem {
                label: "iOS USB",
                ok: false,
                detail: "Apple Mobile Device Support not running".to_string(),
                hint: Some("Install 'Apple Devices' from Microsoft Store for iPhone USB".to_string()),
                hint_is_command: false,
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if Path::new("/var/run/usbmuxd").exists() {
            ReadinessItem {
                label: "iOS USB",
                ok: true,
                detail: "usbmuxd active".to_string(),
                hint: None,
                hint_is_command: false,
            }
        } else {
            ReadinessItem {
                label: "iOS USB",
                ok: false,
                detail: "usbmuxd not running".to_string(),
                hint: Some("Install and start usbmuxd for iPhone USB".to_string()),
                hint_is_command: false,
            }
        }
    }
}

fn check_android_usb() -> ReadinessItem {
    let adb = find_adb();
    let scrcpy = find_scrcpy_server();

    let Some(adb_path) = adb else {
        let (hint, is_cmd) = if cfg!(target_os = "macos") {
            ("brew install --cask android-platform-tools", true)
        } else if cfg!(target_os = "windows") {
            ("winget install Google.PlatformTools", true)
        } else {
            ("Install android-tools-adb via your package manager", false)
        };
        return ReadinessItem {
            label: "Android USB",
            ok: false,
            detail: "adb (Android Platform Tools) not installed".to_string(),
            hint: Some(hint.to_string()),
            hint_is_command: is_cmd,
        };
    };

    if scrcpy.is_none() {
        let (hint, is_cmd) = if cfg!(target_os = "macos") {
            ("brew install scrcpy", true)
        } else if cfg!(target_os = "windows") {
            ("winget install Genymobile.scrcpy", true)
        } else {
            ("Install scrcpy via your package manager", false)
        };
        return ReadinessItem {
            label: "Android USB",
            ok: false,
            detail: "scrcpy-server not found".to_string(),
            hint: Some(hint.to_string()),
            hint_is_command: is_cmd,
        };
    }

    if let Some(unauth) = detect_unauthorized_android(&adb_path) {
        return ReadinessItem {
            label: "Android USB",
            ok: false,
            detail: format!("Phone {unauth} is waiting for USB approval"),
            hint: Some("Unlock your Android phone and tap 'Allow USB debugging'".to_string()),
            hint_is_command: false,
        };
    }

    ReadinessItem {
        label: "Android USB",
        ok: true,
        detail: "Enable USB Debugging on your Android phone".to_string(),
        hint: None,
        hint_is_command: false,
    }
}

fn check_p2p() -> ReadinessItem {
    ReadinessItem {
        label: "Direct P2P",
        ok: true,
        detail: "Zero-server 9-digit sharing ready (no USB needed to join)".to_string(),
        hint: None,
        hint_is_command: false,
    }
}

fn detect_unauthorized_android(adb: &Path) -> Option<String> {
    let mut cmd = Command::new(adb);
    cmd.arg("devices")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines().skip(1) {
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        if parts.next() == Some("unauthorized") {
            return Some(serial.to_string());
        }
    }
    None
}

fn find_adb() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("ADB") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let bin = if cfg!(windows) { "adb.exe" } else { "adb" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join(bin);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let sdk = PathBuf::from(&home).join("Library/Android/sdk/platform-tools/adb");
            if sdk.is_file() {
                return Some(sdk);
            }
        }
        for p in ["/opt/homebrew/bin/adb", "/usr/local/bin/adb"] {
            let path = PathBuf::from(p);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            for rel in [
                r"Android\Sdk\platform-tools\adb.exe",
                r"Microsoft\WinGet\Links\adb.exe",
            ] {
                let p = PathBuf::from(&local).join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let scoop = PathBuf::from(profile).join(r"scoop\shims\adb.exe");
            if scoop.is_file() {
                return Some(scoop);
            }
        }
        let direct = PathBuf::from(r"C:\platform-tools\adb.exe");
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

fn find_scrcpy_server() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("SCRCPY_SERVER") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for p in [
            dir.join("scrcpy-server.jar"),
            dir.join("scrcpy-server"),
            dir.parent()
                .map(|parent| parent.join("Resources").join("scrcpy-server.jar"))
                .unwrap_or_default(),
        ] {
            if p.is_file() {
                return Some(p);
            }
        }
    }
    #[cfg(debug_assertions)]
    {
        let repo_local = PathBuf::from("target/tools/android/scrcpy-server.jar");
        if repo_local.is_file() {
            return Some(repo_local);
        }
    }
    #[cfg(target_os = "macos")]
    {
        for p in [
            "/opt/homebrew/share/scrcpy/scrcpy-server",
            "/usr/local/share/scrcpy/scrcpy-server",
        ] {
            let path = PathBuf::from(p);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let winget = PathBuf::from(local).join(r"Microsoft\WinGet\Packages");
            if let Ok(entries) = std::fs::read_dir(winget) {
                for entry in entries.flatten() {
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("Genymobile.scrcpy")
                        && let Ok(sub) = std::fs::read_dir(entry.path())
                    {
                        for child in sub.flatten() {
                            for name in ["scrcpy-server", "scrcpy-server.jar"] {
                                let p = child.path().join(name);
                                if p.is_file() {
                                    return Some(p);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}
