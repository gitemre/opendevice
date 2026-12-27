//! `xtask validate-android-windows`: hardware validation orchestration.
//!
//! Port of the former PowerShell script. The orchestration is Windows-only:
//! it drives the built `.exe` binaries, WinGet's scrcpy-server and adb. Other
//! hosts get a clear error; argument parsing and log parsing are testable
//! everywhere.

use anyhow::bail;

const HELP: &str = "\
usage: cargo xtask validate-android-windows [options]

Validate a real Android (or iOS) device end to end on Windows: start farm-relay,
start device-farm-agent, discover the device, issue a control code and tap it
through farm-cli.

Options:
  --backend <android|ios>   device backend (default: android)
  --relay-port <port>       relay/listen port (default: 18141)
  --scrcpy-version <ver>    scrcpy-server version (default: 5.0.1)
  --seconds <n>             tap session length in seconds (default: 15)
  --dump-h264 <path>        also dump the H.264 stream to a file

Runs from the current directory (the repository root). Windows only: it uses
target/debug/*.exe, adb and the WinGet scrcpy-server package.
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub backend: String,
    pub relay_port: String,
    pub scrcpy_version: String,
    pub seconds: u64,
    pub dump_h264: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            backend: "android".to_string(),
            relay_port: "18141".to_string(),
            scrcpy_version: "5.0.1".to_string(),
            seconds: 15,
            dump_h264: String::new(),
        }
    }
}

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{HELP}");
        return Ok(0);
    }
    let options = parse_options(args)?;
    #[cfg(windows)]
    {
        return windows_impl::run(&options);
    }
    #[cfg(not(windows))]
    {
        let _ = options;
        bail!(
            "validate-android-windows requires Windows: it drives target/debug/*.exe, adb and the WinGet scrcpy-server package"
        );
    }
}

pub fn parse_options(args: &[String]) -> anyhow::Result<Options> {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(value) = crate::cli::option_value(arg, "--backend", args, &mut index)? {
            options.backend = value.to_string();
        } else if let Some(value) = crate::cli::option_value(arg, "--relay-port", args, &mut index)?
        {
            options.relay_port = value.to_string();
        } else if let Some(value) =
            crate::cli::option_value(arg, "--scrcpy-version", args, &mut index)?
        {
            options.scrcpy_version = value.to_string();
        } else if let Some(value) = crate::cli::option_value(arg, "--seconds", args, &mut index)? {
            options.seconds = value
                .parse()
                .map_err(|_| anyhow::anyhow!("--seconds must be an integer: {value}"))?;
        } else if let Some(value) = crate::cli::option_value(arg, "--dump-h264", args, &mut index)?
        {
            options.dump_h264 = value.to_string();
        } else {
            bail!("unrecognized argument: {arg}");
        }
        index += 1;
    }
    Ok(options)
}

/// First admin endpoint (`admin CLI: ... --url <url> --token <token>` or
/// legacy `admin UI: <url>#<token>`) found in the agent log.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_admin_url(log: &str) -> Option<String> {
    if let Some(start) = log.find("admin UI: ") {
        let rest = &log[start + "admin UI: ".len()..];
        let end = rest
            .find(|ch: char| ch.is_whitespace())
            .unwrap_or(rest.len());
        if !rest[..end].is_empty() {
            return Some(rest[..end].to_string());
        }
    }
    let start = log.find("admin CLI: ")? + "admin CLI: ".len();
    let line = log[start..].lines().next()?;
    let mut url = None;
    let mut token = None;
    let mut parts = line.split_whitespace();
    while let Some(part) = parts.next() {
        if part == "--url" {
            url = parts.next();
        } else if part == "--token" {
            token = parts.next();
        }
    }
    let (url, token) = (url?, token?);
    Some(format!("{}/#{}", url.trim_end_matches('/'), token))
}

/// `adminUrl` -> (`base` without trailing slash, token after `#`).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn split_admin_url(url: &str) -> Option<(String, String)> {
    let hash = url.find('#')?;
    let base = url[..hash].trim_end_matches('/').to_string();
    let token = url[hash + 1..].to_string();
    Some((base, token))
}

#[cfg(windows)]
mod windows_impl {
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use anyhow::{Context, bail};

    use super::Options;
    use crate::process::ChildGuard;
    use crate::util;

    pub fn run(options: &Options) -> anyhow::Result<i32> {
        match validate(options) {
            Ok(()) => {
                println!("VALIDATION OK");
                Ok(0)
            }
            Err(err) => {
                println!("FAILED: {err}");
                show_logs();
                Ok(1)
            }
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    fn show_logs() {
        for name in [
            "ldf-relay.log",
            "ldf-relay.err",
            "ldf-agent.log",
            "ldf-agent.err",
        ] {
            let path = temp_path(name);
            if path.exists() {
                println!("--- {} ---", path.display());
                for line in util::tail_lines(&path, 40) {
                    println!("{line}");
                }
            }
        }
    }

    fn validate(options: &Options) -> anyhow::Result<()> {
        let root = std::env::current_dir().context("cannot determine the current directory")?;
        let relay_exe = root.join("target/debug/farm-relay.exe");
        let agent_exe = root.join("target/debug/device-farm-agent.exe");
        let cli_exe = root.join("target/debug/farm-cli.exe");
        let relay_log = temp_path("ldf-relay.log");
        let relay_err = temp_path("ldf-relay.err");
        let agent_log = temp_path("ldf-agent.log");
        let agent_err = temp_path("ldf-agent.err");

        let mut relay: Option<ChildGuard> = None;
        let mut agent: Option<ChildGuard> = None;
        let result = (|| -> anyhow::Result<()> {
            let mut relay_command = Command::new(&relay_exe);
            relay_command
                .args(["--enrollment-token", "tok"])
                .env("LDF_BIND", format!("127.0.0.1:{}", options.relay_port))
                .stdout(Stdio::from(File::create(&relay_log)?))
                .stderr(Stdio::from(File::create(&relay_err)?));
            relay = Some(ChildGuard::spawn(&mut relay_command)?);

            let healthy_url = format!("http://127.0.0.1:{}/health", options.relay_port);
            let mut healthy = false;
            for _ in 0..40 {
                if crate::http::get_ok(&healthy_url, Duration::from_secs(1)) {
                    healthy = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            if !healthy {
                bail!("relay did not start");
            }

            let data_dir = temp_path("ldf-hw-data");
            if data_dir.exists() {
                fs::remove_dir_all(&data_dir).ok();
            }
            let mut agent_args: Vec<String> = Vec::new();
            if options.backend == "ios" {
                agent_args.push("--ios".into());
            } else {
                let adb =
                    util::which("adb").ok_or_else(|| anyhow::anyhow!("adb not found on PATH"))?;
                let jar = find_scrcpy_server()
                    .ok_or_else(|| anyhow::anyhow!("scrcpy-server not found"))?;
                println!("adb={}", adb.display());
                println!("scrcpy-server={}", jar.display());
                agent_args.extend([
                    "--android".into(),
                    "--adb".into(),
                    adb.to_string_lossy().into_owned(),
                    "--scrcpy-server".into(),
                    jar.to_string_lossy().into_owned(),
                    "--scrcpy-version".into(),
                    options.scrcpy_version.clone(),
                ]);
            }
            agent_args.extend([
                "--relay".into(),
                format!("ws://127.0.0.1:{}", options.relay_port),
                "--enrollment-token".into(),
                "tok".into(),
                "--data-dir".into(),
                data_dir.to_string_lossy().into_owned(),
                "--bind".into(),
                "127.0.0.1:0".into(),
            ]);
            let mut agent_command = Command::new(&agent_exe);
            agent_command
                .args(&agent_args)
                // PowerShell exported LDF_BIND to every child, including the agent.
                .env("LDF_BIND", format!("127.0.0.1:{}", options.relay_port))
                .stdout(Stdio::from(File::create(&agent_log)?))
                .stderr(Stdio::from(File::create(&agent_err)?));
            agent = Some(ChildGuard::spawn(&mut agent_command)?);

            let mut admin_url = None;
            for _ in 0..160 {
                if let Ok(text) = fs::read_to_string(&agent_log) {
                    if let Some(url) = super::parse_admin_url(&text) {
                        admin_url = Some(url);
                        break;
                    }
                }
                if matches!(
                    agent.as_mut().expect("agent started").try_wait(),
                    Ok(Some(_))
                ) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            let admin_url =
                admin_url.ok_or_else(|| anyhow::anyhow!("agent admin UI did not start"))?;
            let (base, token) = super::split_admin_url(&admin_url)
                .ok_or_else(|| anyhow::anyhow!("cannot parse admin UI URL: {admin_url}"))?;
            let headers = [("X-Admin-Token", token.as_str())];

            let mut status: Option<serde_json::Value> = None;
            for _ in 0..80 {
                if let Ok((code, body)) = crate::http::get_with_headers(
                    &format!("{base}/api/status"),
                    &headers,
                    Duration::from_secs(2),
                ) {
                    if (200..300).contains(&code) {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
                            let has_devices = value
                                .get("devices")
                                .and_then(serde_json::Value::as_array)
                                .map(|devices| !devices.is_empty())
                                .unwrap_or(false);
                            let relay_connected = value
                                .get("devices")
                                .and_then(serde_json::Value::as_array)
                                .and_then(|devices| devices.first())
                                .and_then(|device| device.get("relay_connected"))
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            status = Some(value);
                            if has_devices && relay_connected {
                                break;
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            let status = status
                .filter(|value| {
                    value
                        .get("devices")
                        .and_then(serde_json::Value::as_array)
                        .map(|devices| !devices.is_empty())
                        .unwrap_or(false)
                })
                .ok_or_else(|| anyhow::anyhow!("no device discovered"))?;
            println!("{}", serde_json::to_string_pretty(&status)?);

            let device_id = status
                .get("devices")
                .and_then(serde_json::Value::as_array)
                .and_then(|devices| devices.first())
                .and_then(|device| device.get("device_id"))
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("device_id missing from status"))?
                .to_string();
            let issued_url = format!("{base}/api/devices/{device_id}/codes");
            let mut issued_headers = headers.to_vec();
            issued_headers.push(("Content-Type", "application/json"));
            let (code, body) = crate::http::post_json(
                &issued_url,
                &issued_headers,
                "{\"scope\":\"control\"}",
                Duration::from_secs(2),
            )
            .map_err(anyhow::Error::msg)?;
            if !(200..300).contains(&code) {
                bail!("issuing a control code failed: HTTP {code} {body}");
            }
            let issued: serde_json::Value =
                serde_json::from_str(&body).context("invalid JSON from the code endpoint")?;
            println!("{}", serde_json::to_string_pretty(&issued)?);
            let issued_code = issued
                .get("code")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("code missing from the issued response"))?;

            let mut client_args = vec![
                "--relay".to_string(),
                format!("ws://127.0.0.1:{}", options.relay_port),
                "--device-id".to_string(),
                device_id,
                "--code".to_string(),
                issued_code.to_string(),
                "--tap".to_string(),
                "0.5,0.5".to_string(),
                "--seconds".to_string(),
                options.seconds.to_string(),
            ];
            if !options.dump_h264.is_empty() {
                client_args.push("--dump-h264".to_string());
                client_args.push(options.dump_h264.clone());
            }
            let cli_status = Command::new(&cli_exe)
                .args(&client_args)
                .status()
                .context("failed to run farm-cli")?;
            if !cli_status.success() {
                bail!("farm-cli failed with {}", util::status_code(cli_status));
            }
            Ok(())
        })();

        if let Some(mut child) = agent.take() {
            child.terminate();
        }
        if let Some(mut child) = relay.take() {
            child.terminate();
        }
        std::thread::sleep(Duration::from_millis(800));
        if options.backend != "ios" {
            let _ = Command::new("adb")
                .args(["forward", "--remove-all"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        result
    }

    fn find_scrcpy_server() -> Option<PathBuf> {
        let local = util::env_opt("LOCALAPPDATA")?;
        let packages = Path::new(&local).join("Microsoft/WinGet/Packages");
        for entry in fs::read_dir(packages).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("Genymobile.scrcpy_") {
                continue;
            }
            for sub in fs::read_dir(entry.path()).ok()?.flatten() {
                let sub_name = sub.file_name().to_string_lossy().into_owned();
                if sub_name.starts_with("scrcpy-win64-") {
                    let jar = sub.path().join("scrcpy-server");
                    if jar.is_file() {
                        return Some(jar);
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        assert_eq!(parse_options(&[]).unwrap(), Options::default());
    }

    #[test]
    fn all_flags() {
        let args: Vec<String> = [
            "--backend",
            "ios",
            "--relay-port=19000",
            "--scrcpy-version",
            "5.0.1",
            "--seconds",
            "3",
            "--dump-h264",
            "/tmp/out.h264",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect();
        let options = parse_options(&args).unwrap();
        assert_eq!(options.backend, "ios");
        assert_eq!(options.relay_port, "19000");
        assert_eq!(options.seconds, 3);
        assert_eq!(options.dump_h264, "/tmp/out.h264");
    }

    #[test]
    fn rejects_unknown() {
        assert!(parse_options(&["--nope".to_string()]).is_err());
    }

    #[test]
    fn admin_url() {
        let log = "noise\nagent admin UI: http://127.0.0.1:9000/#token123 more\n";
        assert_eq!(
            parse_admin_url(log).as_deref(),
            Some("http://127.0.0.1:9000/#token123")
        );
        let cli_log = "admin API: http://127.0.0.1:9001/\nadmin CLI: device-farm-agent admin --url http://127.0.0.1:9001 --token abc999 status\n";
        assert_eq!(
            parse_admin_url(cli_log).as_deref(),
            Some("http://127.0.0.1:9001/#abc999")
        );
        assert_eq!(parse_admin_url("nothing here"), None);
    }

    #[test]
    fn admin_url_split() {
        let (base, token) = split_admin_url("http://127.0.0.1:9000/#token123").unwrap();
        assert_eq!(base, "http://127.0.0.1:9000");
        assert_eq!(token, "token123");
        assert!(split_admin_url("http://127.0.0.1:9000/").is_none());
    }
}
