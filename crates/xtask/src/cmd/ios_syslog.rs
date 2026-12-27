//! `xtask ios-syslog`: stream go-ios syslog JSON lines.

use std::process::Command;

use anyhow::bail;

use crate::ios;
use crate::process::{self, ChildGuard, ParentWatchdog, WaitOutcome};
use crate::util;

const HELP: &str = "\
usage: cargo xtask ios-syslog <udid>

Streams go-ios syslog JSON lines for the attached iPhone to stdout.
Requires cargo xtask ios-setup and an active ios-capture tunnel.
Env: GOIOS (binary override).
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        eprint!("{HELP}");
        return Ok(0);
    }
    let Some(udid) = args.first() else {
        eprint!("{HELP}");
        return Ok(1);
    };
    if !valid_udid(udid) {
        bail!("invalid UDID: {udid}");
    }
    let goios = ios::resolve_goios()?;

    process::install_signal_handlers()?;
    let work = tempfile::Builder::new().prefix("ios-syslog.").tempdir()?;
    let _watchdog = ParentWatchdog::start();

    let mut command = Command::new(&goios);
    command
        .args(["syslog", "--udid", udid])
        .current_dir(work.path());
    let mut child = ChildGuard::spawn(&mut command)?;
    match process::wait_interruptible(&mut child)? {
        WaitOutcome::Exited(status) => Ok(util::status_code(status)),
        WaitOutcome::Interrupted(signal) => {
            child.terminate();
            Ok(process::interrupted_code(signal))
        }
    }
}

/// `^[A-Za-z0-9][A-Za-z0-9._-]*$` (never a flag).
pub fn valid_udid(udid: &str) -> bool {
    let mut chars = udid.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::valid_udid;

    #[test]
    fn udids() {
        assert!(valid_udid("00008110-001A2C3D4E5F6G78"));
        assert!(valid_udid("R58M12ABC"));
        assert!(!valid_udid(""));
        assert!(!valid_udid("--udid"));
        assert!(!valid_udid("abc def"));
        assert!(!valid_udid("abc/def"));
    }
}
