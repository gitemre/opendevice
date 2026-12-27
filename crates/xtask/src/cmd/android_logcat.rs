//! `xtask android-logcat`: stream adb logcat as a self-cleaning child.

use std::path::PathBuf;
use std::process::Command;

use anyhow::bail;

use crate::android;
use crate::process::{self, ChildGuard, ParentWatchdog, WaitOutcome};
use crate::util;

const HELP: &str = "\
usage: cargo xtask android-logcat [serial]

Streams `adb [-s serial] logcat -v brief -T 1` to stdout.
Env: ADB (binary override), ANDROID_SERIAL (used by adb when no serial arg).
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        eprint!("{HELP}");
        return Ok(0);
    }
    let serial = args.first().cloned().unwrap_or_default();
    if !serial.is_empty() && !valid_serial(&serial) {
        bail!("invalid adb serial: {serial}");
    }
    let adb = resolve_adb()?;

    process::install_signal_handlers()?;
    let work = tempfile::Builder::new()
        .prefix("android-logcat.")
        .tempdir()?;
    let _watchdog = ParentWatchdog::start();

    let mut command = Command::new(&adb);
    if !serial.is_empty() {
        command.args(["-s", &serial]);
    }
    command
        .args(["logcat", "-v", "brief", "-T", "1"])
        .current_dir(work.path());
    let mut child = ChildGuard::spawn(&mut command)?;
    match process::wait_interruptible(&mut child)? {
        WaitOutcome::Exited(status) => Ok(util::status_code(status)),
        WaitOutcome::Interrupted(signal) => {
            // The shell trap killed logcat before exiting with 128+signal.
            child.terminate();
            Ok(process::interrupted_code(signal))
        }
    }
}

/// `^[A-Za-z0-9][A-Za-z0-9._:-]*$` and never a flag.
pub fn valid_serial(serial: &str) -> bool {
    let mut chars = serial.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-'))
}

fn resolve_adb() -> anyhow::Result<PathBuf> {
    let value = if let Some(value) = util::env_opt("ADB") {
        value
    } else if let Some(path) = util::which("adb") {
        path.to_string_lossy().into_owned()
    } else {
        let candidate = android::sdk().join("platform-tools/adb");
        if util::is_executable(&candidate) {
            candidate.to_string_lossy().into_owned()
        } else {
            bail!("adb not found (put platform-tools on PATH or set ADB=/path/to/adb)");
        }
    };
    let resolved =
        util::resolve_command(&value).ok_or_else(|| anyhow::anyhow!("adb not found: {value}"))?;
    if !util::is_executable(&resolved) {
        bail!("adb is not executable: {}", resolved.display());
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::valid_serial;

    #[test]
    fn accepts_typical_serials() {
        assert!(valid_serial("emulator-5554"));
        assert!(valid_serial("298d33310013"));
        assert!(valid_serial("192.168.1.2:5555"));
        assert!(valid_serial("R58M12ABC_N"));
    }

    #[test]
    fn rejects_flags_and_junk() {
        assert!(!valid_serial("-s"));
        assert!(!valid_serial(""));
        assert!(!valid_serial(" device"));
        assert!(!valid_serial("device;rm"));
    }
}
