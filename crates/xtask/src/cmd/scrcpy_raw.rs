//! `xtask scrcpy-raw`: raw H.264 scrcpy-server over an adb-forwarded port.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, bail};

use crate::android;
use crate::process::{self, ChildGuard, WaitOutcome};
use crate::util;

const HELP: &str = "\
usage: cargo xtask scrcpy-raw [serial] [port]

Start scrcpy-server in raw H.264 mode and expose it over an adb-forwarded TCP
port for `agent-host --tcp`. Keeps running until interrupted; cleans up the
forward and stops the server on exit.

Env: SCRCPY_SERVER, SCRCPY_VERSION, MAX_SIZE, MAX_FPS, BITRATE,
     ADB, ANDROID_SERIAL, PORT
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        eprint!("{HELP}");
        return Ok(0);
    }
    let serial = args
        .first()
        .cloned()
        .or_else(|| util::env_opt("ANDROID_SERIAL"))
        .unwrap_or_default();
    let port_arg = args
        .get(1)
        .cloned()
        .or_else(|| util::env_opt("PORT"))
        .unwrap_or_else(|| "27190".to_string());
    let port = util::parse_uint(&port_arg)
        .filter(|port| (1..=65535).contains(port))
        .ok_or_else(|| anyhow::anyhow!("invalid port: {port_arg}"))? as u16;
    let max_size = util::env_or("MAX_SIZE", "0");
    if util::parse_uint(&max_size).is_none() {
        bail!("invalid MAX_SIZE: {max_size}");
    }
    let max_fps = util::env_or("MAX_FPS", "30");
    if !util::parse_number(&max_fps) {
        bail!("invalid MAX_FPS: {max_fps}");
    }
    let bitrate = util::env_or("BITRATE", "8000000");
    if util::parse_uint(&bitrate).is_none() {
        bail!("invalid BITRATE: {bitrate}");
    }

    let adb = if let Some(value) = util::env_opt("ADB") {
        PathBuf::from(value)
    } else if let Some(path) = util::which("adb") {
        path
    } else {
        android::sdk().join("platform-tools/adb")
    };
    if !util::is_executable(&adb) {
        bail!("adb not found (set ADB=/path/to/adb)");
    }

    let serial = if serial.is_empty() {
        let output = Command::new(&adb)
            .arg("devices")
            .output()
            .context("failed to run adb devices")?;
        let devices = parse_adb_devices(&String::from_utf8_lossy(&output.stdout));
        match devices.len() {
            0 => bail!("no connected device (or pass a serial)"),
            1 => devices[0].clone(),
            _ => bail!(
                "multiple devices connected; pass a serial or set ANDROID_SERIAL: {}",
                devices.join(" ")
            ),
        }
    } else {
        serial
    };

    let scrcpy = util::which("scrcpy");
    let mut jar = util::env_opt("SCRCPY_SERVER").map(PathBuf::from);
    let mut version = util::env_opt("SCRCPY_VERSION");
    if jar.is_none() {
        let Some(scrcpy) = scrcpy else {
            bail!("scrcpy not found (or set SCRCPY_SERVER=/path/scrcpy-server)");
        };
        if version.is_none() {
            let output = Command::new(&scrcpy)
                .arg("--version")
                .output()
                .context("failed to run scrcpy --version")?;
            let text = String::from_utf8_lossy(&output.stdout);
            version = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .map(str::to_string);
        }
        let prefix = brew_prefix("scrcpy");
        let Some(prefix) = prefix else {
            bail!("could not locate scrcpy-server; set SCRCPY_SERVER");
        };
        jar = Some(prefix.join("share/scrcpy/scrcpy-server"));
    }
    let jar = jar.expect("jar is set");
    if !jar.is_file() {
        bail!("server jar not found at {}", jar.display());
    }
    let Some(version) = version else {
        bail!("set SCRCPY_VERSION when providing SCRCPY_SERVER");
    };
    if !util::is_dotted_version(&version) {
        bail!("invalid scrcpy version: {version}");
    }

    process::install_signal_handlers()?;
    let mut cleanup = StreamCleanup {
        adb: adb.clone(),
        serial: serial.clone(),
        port,
        server: None,
    };

    let status = Command::new(&adb)
        .args(["-s", &serial, "push"])
        .arg(&jar)
        .arg("/data/local/tmp/scrcpy-server.jar")
        .stdout(std::process::Stdio::null())
        .status()
        .context("failed to run adb push")?;
    if !status.success() {
        bail!("adb push failed");
    }
    let status = Command::new(&adb)
        .args(["-s", &serial, "forward"])
        .arg(format!("tcp:{port}"))
        .arg("localabstract:scrcpy")
        .status()
        .context("failed to run adb forward")?;
    if !status.success() {
        bail!("adb forward failed");
    }

    let remote = format!(
        "CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server \
         {version} tunnel_forward=true audio=false control=false cleanup=true raw_stream=true \
         max_size={max_size} max_fps={max_fps} video_bit_rate={bitrate}"
    );
    let mut command = Command::new(&adb);
    command.args(["-s", &serial, "shell", &remote]);
    let server = ChildGuard::spawn(&mut command)?;
    cleanup.server = Some(server);

    let mut ready = false;
    for _ in 0..50 {
        if let Some(status) = cleanup
            .server
            .as_mut()
            .expect("server is running")
            .try_wait()?
        {
            bail!(
                "scrcpy server exited before opening the raw stream (status {})",
                util::status_code(status)
            );
        }
        let output = Command::new(&adb)
            .args(["-s", &serial, "shell", "cat /proc/net/unix 2>/dev/null"])
            .output()
            .context("failed to query /proc/net/unix")?;
        if String::from_utf8_lossy(&output.stdout).contains("@scrcpy") {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !ready {
        bail!("timed out waiting for scrcpy server socket (serial {serial})");
    }

    let screen_output = Command::new(&adb)
        .args(["-s", &serial, "shell", "wm size"])
        .stderr(std::process::Stdio::null())
        .output()
        .context("failed to query wm size")?;
    let screen = parse_wm_size(&String::from_utf8_lossy(&screen_output.stdout))
        .unwrap_or_else(|| "<W>x<H>".to_string());
    println!("scrcpy raw stream ready: tcp://127.0.0.1:{port} (serial {serial})");
    println!("run: cargo run -p device-agent-android --example agent-host -- \\");
    println!("  --tcp 127.0.0.1:{port} --serial {serial} --screen {screen}");

    let code =
        match process::wait_interruptible(cleanup.server.as_mut().expect("server is running"))? {
            WaitOutcome::Exited(status) => util::status_code(status),
            WaitOutcome::Interrupted(signal) => process::interrupted_code(signal),
        };
    Ok(code)
}

fn brew_prefix(formula: &str) -> Option<PathBuf> {
    util::which("brew")?;
    let output = Command::new("brew")
        .args(["prefix", formula])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let prefix = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if prefix.is_empty() {
        None
    } else {
        Some(PathBuf::from(prefix))
    }
}

/// `adb devices` output: every `device` entry after the header line.
pub fn parse_adb_devices(output: &str) -> Vec<String> {
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?;
            let state = fields.next().unwrap_or("");
            (state == "device").then(|| id.to_string())
        })
        .collect()
}

/// Prefer the `Override size:` from `wm size`, else the physical one.
pub fn parse_wm_size(output: &str) -> Option<String> {
    let mut override_size = None;
    let mut physical = None;
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if line.contains("Override size:")
            && let Some(value) = fields.get(2)
        {
            override_size = Some((*value).to_string());
        } else if line.contains("Physical size:")
            && let Some(value) = fields.get(2)
        {
            physical = Some((*value).to_string());
        }
    }
    override_size.or(physical)
}

/// Kills the server on drop and then removes the adb forward (trap order).
struct StreamCleanup {
    adb: PathBuf,
    serial: String,
    port: u16,
    server: Option<ChildGuard>,
}

impl Drop for StreamCleanup {
    fn drop(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.terminate();
        }
        let _ = Command::new(&self.adb)
            .args(["-s", &self.serial, "forward", "--remove"])
            .arg(format!("tcp:{}", self.port))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_adb_devices, parse_wm_size};

    #[test]
    fn lists_only_ready_devices() {
        let output =
            "List of devices attached\nemulator-5554\tdevice\nabc\toffline\nxyz\tunauthorized\n";
        assert_eq!(parse_adb_devices(output), vec!["emulator-5554"]);
        assert!(parse_adb_devices("List of devices attached\n").is_empty());
    }

    #[test]
    fn wm_size_prefers_override() {
        let output = "Physical size: 1080x2400\r\nOverride size: 720x1600\r\n";
        assert_eq!(parse_wm_size(output).as_deref(), Some("720x1600"));
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\n").as_deref(),
            Some("1080x2400")
        );
        assert_eq!(parse_wm_size(""), None);
    }
}
