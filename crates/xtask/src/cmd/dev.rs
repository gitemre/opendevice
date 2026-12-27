//! `xtask dev`: one-command local dev stack (farm-server + device + wall).

use std::process::Command;
use std::time::Duration;

use crate::process::{self, ChildGuard, WaitOutcome};
use crate::util;

const HELP: &str = "\
usage: cargo xtask dev [stream]

One-command local dev stack: farm-server, one device, and the native wall.

  cargo xtask dev                  # synthetic device (no phone needed)
  cargo xtask dev /tmp/sample.h264  # replay an Annex-B H.264 file
  PORT=8081 cargo xtask dev        # another port

Env: PORT (8080), DEVICE_ID (demo), DEVICE_NAME (Demo Phone),
     SCREEN (720x1280), STREAM. Ctrl-C stops everything.
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{HELP}");
        return Ok(0);
    }
    let port = util::env_or("PORT", "8080");
    let device_id = util::env_or("DEVICE_ID", "demo");
    let device_name = util::env_or("DEVICE_NAME", "Demo Phone");
    let screen = util::env_or("SCREEN", "720x1280");
    let stream = args.first().cloned().or_else(|| util::env_opt("STREAM"));

    let root = util::workspace_root();
    let cargo = util::env_opt("CARGO").unwrap_or_else(|| "cargo".to_string());
    // The shell script left its `mktemp -d` recordings directory behind on exit.
    let recordings = tempfile::Builder::new()
        .prefix("device-farm-recordings.")
        .tempdir()?
        .keep();

    process::install_signal_handlers()?;

    println!("==> farm-server on 127.0.0.1:{port}");
    let mut server_command = Command::new(&cargo);
    server_command
        .args(["run", "-q", "-p", "farm-server"])
        .current_dir(&root)
        .env("FARM_BIND", format!("127.0.0.1:{port}"))
        .env("FARM_RECORDINGS", &recordings);
    let _server = ChildGuard::spawn(&mut server_command)?;

    let health = format!("http://127.0.0.1:{port}/health");
    for _ in 0..120 {
        if crate::http::get_ok(&health, Duration::from_secs(1)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    let _device = if let Some(stream) = &stream {
        println!("==> replaying {stream} as device {device_id}");
        let mut command = Command::new(&cargo);
        command
            .args([
                "run",
                "-q",
                "-p",
                "device-agent-android",
                "--example",
                "agent-host",
                "--",
                "--file",
                stream,
                "--server",
                &format!("ws://127.0.0.1:{port}/ws/devices"),
                "--device-id",
                &device_id,
                "--name",
                &device_name,
                "--screen",
                &screen,
            ])
            .current_dir(&root);
        ChildGuard::spawn(&mut command)?
    } else {
        println!("==> synthetic device {device_id} (no phone needed)");
        let mut command = Command::new(&cargo);
        command
            .args([
                "run",
                "-q",
                "-p",
                "farm-server",
                "--example",
                "fake-device",
                "--",
                "--server",
                &format!("ws://127.0.0.1:{port}/ws/devices"),
                "--id",
                &device_id,
                "--name",
                &device_name,
            ])
            .current_dir(&root);
        ChildGuard::spawn(&mut command)?
    };

    println!("==> wall (FARM_WALL_SERVER=http://127.0.0.1:{port})");
    let mut wall_command = Command::new(&cargo);
    wall_command
        .args(["run", "-q", "-p", "farm-wall"])
        .current_dir(&root)
        .env("FARM_WALL_SERVER", format!("http://127.0.0.1:{port}"));
    let mut wall = ChildGuard::spawn(&mut wall_command)?;

    let code = match process::wait_interruptible(&mut wall)? {
        WaitOutcome::Exited(status) => util::status_code(status),
        WaitOutcome::Interrupted(signal) => process::interrupted_code(signal),
    };
    Ok(code)
}
