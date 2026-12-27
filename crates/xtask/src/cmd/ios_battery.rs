//! `xtask ios-battery`: print go-ios batterycheck JSON.

use std::process::Command;
use std::time::{Duration, Instant};

use crate::ios;
use crate::process::{self, ChildGuard, ParentWatchdog};
use crate::util;

const HELP: &str = "\
usage: cargo xtask ios-battery <udid>

Prints go-ios batterycheck JSON for the attached iPhone.
Requires cargo xtask ios-setup and an active ios-capture tunnel.
Env: GOIOS (binary override), IOS_BATTERY_TIMEOUT (5 seconds, 1-10).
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
    let timeout_arg = util::env_or("IOS_BATTERY_TIMEOUT", "5");
    let timeout = util::parse_uint(&timeout_arg)
        .filter(|seconds| (1..=10).contains(seconds))
        .ok_or_else(|| {
            anyhow::anyhow!("IOS_BATTERY_TIMEOUT must be an integer from 1 to 10 (seconds)")
        })?;
    let goios = ios::resolve_goios()?;

    process::install_signal_handlers()?;
    let work = tempfile::Builder::new().prefix("ios-battery.").tempdir()?;
    let _watchdog = ParentWatchdog::start();

    let mut command = Command::new(&goios);
    command
        .args(["batterycheck", "--udid", udid])
        .current_dir(work.path());
    let mut child = ChildGuard::spawn(&mut command)?;

    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut timed_out = false;
    let mut interrupted = None;
    let mut status = None;
    loop {
        if let Some(signal) = process::pending_signal() {
            interrupted = Some(signal);
            break;
        }
        if let Some(exit) = child.try_wait()? {
            status = Some(exit);
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if let Some(signal) = interrupted {
        child.terminate();
        return Ok(process::interrupted_code(signal));
    }
    if timed_out {
        child.terminate();
        eprintln!("error: batterycheck timed out after {timeout}s");
        return Ok(124);
    }
    Ok(status.map(util::status_code).unwrap_or(1))
}
