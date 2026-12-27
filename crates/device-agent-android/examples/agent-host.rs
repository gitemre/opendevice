//! Host prototype agent (B3).
//!
//! Splits Annex-B video from a source (`--fake`, `--file`, raw TCP from
//! `cargo xtask scrcpy-raw`, physical iPhone via `cargo xtask ios-capture`, or
//! the legacy `scrcpy --raw-stream` CLI) into NALs and streams them through
//! `FarmClient`. Android viewer input is injected via `adb`; physical iPhone
//! input is injected via DeviceKit JSON-RPC (tap/drag and Home/Power/Volume
//! keys; unsupported iOS keys log a warning).
//!
//! ```text
//! cargo run -p device-agent-android --example agent-host -- --fake
//! cargo run -p device-agent-android --example agent-host -- \
//!     --tcp 127.0.0.1:27190 --serial ABC123 \
//!     --device-id pixel-8 --server ws://127.0.0.1:8080/ws/devices
//! cargo run -p device-agent-android --example agent-host -- \
//!     --ios 00008101-... --device-id iphone-12 --screen 390x844
//! ```

use std::{
    collections::VecDeque,
    io::Read,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use device_agent_android::{
    client::{AgentEvent, FarmClient},
    config::AgentConfig,
    dev_settings::AdbDevSettings,
    input::{AdbInputInjector, InputInjector},
    ios_input::IosInputInjector,
    ios_metadata::parse_devicectl_device_info,
    logs::{
        BoundedLineReader, LOG_CHANNEL_CAPACITY, LOG_LINES_PER_SECOND, LOG_SOURCE_MAX_LINE_BYTES,
        LogRateLimiter, parse_ios_syslog_line, sanitize_log_line,
    },
    source,
    splitter::NalSplitter,
    tcp_source::spawn_tcp_source,
    telemetry::{TelemetryState, parse_go_ios_battery_level},
};
use device_farm_protocol::{
    Frame,
    frame::VideoNal,
    types::{ControlMsg, Platform},
};
use tokio::{
    process::{Child as TokioChild, Command as TokioCommand},
    sync::mpsc,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const USAGE: &str = "\
agent-host [options]
  --server <ws-url>      farm server (default ws://127.0.0.1:8080/ws/devices)
  --device-id <id>       stable device id (default host-agent)
  --name <name>          display name (default Host Agent)
  --serial <adb-serial>  pass -s to scrcpy/adb
  --screen <WxH>         screen size for coordinate mapping (default 1080x2400)
  --fake                 synthetic NAL source instead of scrcpy
  --file <annexb.h264>   replay an Annex-B file at 30 fps
  --tcp <host:port>      consume a raw H.264 TCP stream (scrcpy-server raw_stream)
  --ios <udid>           physical iPhone screen via cargo xtask ios-capture
  -h, --help             show this help";

struct Args {
    server: String,
    device_id: String,
    name: String,
    serial: Option<String>,
    screen_width: u32,
    screen_height: u32,
    screen_set: bool,
    fake: bool,
    file: Option<String>,
    tcp: Option<String>,
    ios: Option<String>,
}

fn parse_args() -> Result<Args> {
    let mut parsed = Args {
        server: "ws://127.0.0.1:8080/ws/devices".to_string(),
        device_id: "host-agent".to_string(),
        name: "Host Agent".to_string(),
        serial: None,
        screen_width: 1080,
        screen_height: 2400,
        screen_set: false,
        fake: false,
        file: None,
        tcp: None,
        ios: None,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => parsed.server = args.next().context("--server needs a value")?,
            "--device-id" => parsed.device_id = args.next().context("--device-id needs a value")?,
            "--name" => parsed.name = args.next().context("--name needs a value")?,
            "--serial" => parsed.serial = Some(args.next().context("--serial needs a value")?),
            "--screen" => {
                let value = args.next().context("--screen needs WxH")?;
                let (width, height) = value.split_once('x').context("--screen expects WxH")?;
                parsed.screen_width = width.parse().context("invalid screen width")?;
                parsed.screen_height = height.parse().context("invalid screen height")?;
                parsed.screen_set = true;
            }
            "--fake" => parsed.fake = true,
            "--file" => parsed.file = Some(args.next().context("--file needs a path")?),
            "--tcp" => parsed.tcp = Some(args.next().context("--tcp needs host:port")?),
            "--ios" => parsed.ios = Some(args.next().context("--ios needs a UDID")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument `{other}`\n\n{USAGE}"),
        }
    }
    if let Some(addr) = &parsed.tcp {
        validate_tcp_addr(addr)?;
    }
    Ok(parsed)
}

fn validate_tcp_addr(addr: &str) -> Result<()> {
    let (host, port) = addr
        .rsplit_once(':')
        .with_context(|| format!("--tcp expects host:port, got `{addr}`"))?;
    if host.is_empty() {
        bail!("--tcp host is empty in `{addr}`");
    }
    let port: u16 = port
        .parse()
        .with_context(|| format!("--tcp has invalid port in `{addr}`"))?;
    if port == 0 {
        bail!("--tcp port must be non-zero in `{addr}`");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "device_agent_android=info,agent_host=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let args = parse_args()?;
    let mut config = AgentConfig::new(
        args.server.clone(),
        args.device_id.clone(),
        args.name.clone(),
    );
    let is_ios = args.ios.is_some();
    if is_ios && !args.screen_set {
        config.screen_width = 390;
        config.screen_height = 844;
    } else {
        config.screen_width = args.screen_width;
        config.screen_height = args.screen_height;
    }
    config.platform = if is_ios {
        Platform::Ios
    } else {
        Platform::Android
    };
    if let Some(udid) = &args.ios {
        config.serial = Some(udid.clone());
    } else {
        config.serial = args.serial.clone();
    }

    let injector: Box<dyn InputInjector> = if is_ios {
        let endpoint = match (
            std::env::var("IOS_INPUT_ENDPOINT"),
            std::env::var("IOS_INPUT_PORT"),
        ) {
            (Ok(endpoint), _) if !endpoint.trim().is_empty() => endpoint,
            (_, Ok(port)) if !port.trim().is_empty() => {
                format!("127.0.0.1:{}", port.trim())
            }
            _ => device_agent_android::ios_input::DEFAULT_ENDPOINT.to_string(),
        };
        Box::new(IosInputInjector::with_endpoint(
            endpoint,
            config.screen_width,
            config.screen_height,
        ))
    } else {
        Box::new(AdbInputInjector::new(
            args.serial.clone(),
            config.screen_width,
            config.screen_height,
        ))
    };
    // Developer settings are an adb feature: the iOS path answers unsupported.
    let dev_settings = (!is_ios).then(|| AdbDevSettings::new(args.serial.clone()));
    let (video_tx, video_rx) = mpsc::channel::<VideoNal>(256);
    let (_source, _tcp_task): (Option<Child>, Option<tokio::task::JoinHandle<()>>) =
        if let Some(addr) = &args.tcp {
            (None, Some(spawn_tcp_source(addr.clone(), video_tx)))
        } else if let Some(path) = &args.file {
            spawn_file_source(path, video_tx)?;
            (None, None)
        } else if args.fake {
            spawn_fake_source(video_tx);
            (None, None)
        } else if let Some(udid) = &args.ios {
            (Some(spawn_ios_source(udid, video_tx)?), None)
        } else {
            (Some(spawn_scrcpy(args.serial.as_deref(), video_tx)?), None)
        };

    if let Some(udid) = &args.ios
        && let Some(meta) = query_ios_metadata(udid).await
    {
        if config.model.is_none() {
            config.model = meta.model;
        }
        if config.os_version.is_none() {
            config.os_version = meta.os_version;
        }
    }

    let telemetry = TelemetryState::new();
    if let Some(udid) = &args.ios {
        let telemetry = telemetry.clone();
        let (program, argv) = xtask_argv("ios-battery", std::slice::from_ref(udid));
        tokio::spawn(poll_ios_battery(program, argv, telemetry));
    }

    // Log sources mirror the selected video source: real iPhone capture uses
    // go-ios syslog, Android host capture uses adb logcat. Synthetic/file
    // sources have no device log stream.
    let use_ios_logs =
        args.tcp.is_none() && args.file.is_none() && !args.fake && args.ios.is_some();
    let use_android_logs =
        args.tcp.is_some() || (args.file.is_none() && !args.fake && args.ios.is_none());
    let log_source = if use_ios_logs {
        let udid = args.ios.clone().expect("checked above");
        let (program, argv) = xtask_argv("ios-syslog", &[udid]);
        Some(LogSource {
            label: "iOS syslog",
            program,
            args: argv,
            parse: parse_ios_syslog_line,
        })
    } else if use_android_logs {
        let mut extra = Vec::new();
        if let Some(serial) = &args.serial {
            extra.push(serial.clone());
        }
        let (program, argv) = xtask_argv("android-logcat", &extra);
        Some(LogSource {
            label: "Android logcat",
            program,
            args: argv,
            parse: sanitize_log_line,
        })
    } else {
        None
    };
    let log_rx = if let Some(source) = log_source {
        let (log_tx, log_rx) = mpsc::channel::<String>(LOG_CHANNEL_CAPACITY);
        drop(spawn_log_source(source, log_tx));
        Some(log_rx)
    } else {
        None
    };

    let (event_tx, mut event_rx) = mpsc::channel(32);
    // Agent-originated frames (developer setting results) go back over the
    // same server socket.
    let (outbox_tx, outbox_rx) = mpsc::channel::<Frame>(16);
    tokio::spawn(FarmClient::run_with_outbox(
        config,
        video_rx,
        event_tx,
        telemetry,
        log_rx,
        Some(outbox_rx),
    ));

    while let Some(event) = event_rx.recv().await {
        match event {
            AgentEvent::Connected => tracing::info!("connected to farm server"),
            AgentEvent::Disconnected { error } => {
                tracing::warn!(%error, "disconnected; reconnecting");
            }
            AgentEvent::Acquire { session_id } => {
                injector.cancel_gesture();
                tracing::info!(%session_id, "session acquired");
            }
            AgentEvent::Release { session_id } => {
                injector.cancel_gesture();
                tracing::info!(%session_id, "session released");
            }
            AgentEvent::KeyframeRequested => {
                tracing::debug!("keyframe requested; waiting for the next natural IDR");
            }
            AgentEvent::Input(event) => {
                if let Err(err) = injector.inject(&event) {
                    tracing::warn!(%err, "input injection failed");
                }
            }
            AgentEvent::Key(key) => {
                if let Err(err) = injector.inject_key(key) {
                    tracing::warn!(%err, "key injection failed");
                }
            }
            AgentEvent::Text(text) => {
                if let Err(err) = injector.inject_text(&text) {
                    tracing::warn!(%err, "text injection failed");
                }
            }
            AgentEvent::AppCommand { action, bundle_id } => {
                if let Err(err) = injector.inject_app(action, &bundle_id) {
                    tracing::warn!(%err, %bundle_id, "app command failed");
                }
            }
            AgentEvent::DevSettingRequest { request_id, action } => {
                let Some(dev) = dev_settings.clone() else {
                    let result = ControlMsg::DevSettingResult {
                        request_id,
                        ok: false,
                        message: "developer settings are not supported on the iOS path".to_string(),
                        values: Vec::new(),
                    };
                    let _ = outbox_tx.send(Frame::control(result)).await;
                    continue;
                };
                let outbox = outbox_tx.clone();
                // adb calls block; keep video and input flowing meanwhile.
                tokio::task::spawn_blocking(move || {
                    let outcome = dev.handle(&action);
                    let result = ControlMsg::DevSettingResult {
                        request_id,
                        ok: outcome.ok,
                        message: outcome.message,
                        values: outcome.values,
                    };
                    let _ = outbox.blocking_send(Frame::control(result));
                });
            }
        }
    }
    Ok(())
}

/// Replay an Annex-B file in a loop at ~30 fps.
fn spawn_file_source(path: &str, tx: mpsc::Sender<VideoNal>) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| format!("read {path}"))?;
    let nals = source::parse_annex_b(&bytes);
    if nals.is_empty() {
        bail!("no NAL units found in {path}");
    }
    tracing::info!(path, nals = nals.len(), "replaying Annex-B file");

    tokio::spawn(async move {
        let start = Instant::now();
        let mut index = 0usize;
        loop {
            let nal = &nals[index % nals.len()];
            let vcl = source::is_vcl(&nal.data);
            let frame = VideoNal {
                data: nal.data.clone(),
                pts_us: start.elapsed().as_micros() as u64,
                is_keyframe: nal.is_keyframe,
            };
            if tx.send(frame).await.is_err() {
                return;
            }
            index += 1;
            // Parameter sets stay in the same frame burst as their slice.
            if vcl {
                tokio::time::sleep(Duration::from_millis(33)).await;
            }
        }
    });
    Ok(())
}

/// Synthetic source: IDR every 30 frames at ~30 fps.
fn spawn_fake_source(tx: mpsc::Sender<VideoNal>) {
    tokio::spawn(async move {
        let start = Instant::now();
        let mut index = 0u64;
        loop {
            let is_keyframe = index.is_multiple_of(30);
            let data = if is_keyframe {
                vec![0x65, 0x88, 0x84]
            } else {
                vec![0x41, 0x9a]
            };
            let nal = VideoNal {
                data,
                pts_us: start.elapsed().as_micros() as u64,
                is_keyframe,
            };
            if tx.send(nal).await.is_err() {
                return;
            }
            index += 1;
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    });
}

/// Spawn scrcpy with a raw H.264 stdout stream and pump NALs into `tx`.
fn spawn_scrcpy(serial: Option<&str>, tx: mpsc::Sender<VideoNal>) -> Result<Child> {
    let mut command = Command::new("scrcpy");
    if let Some(serial) = serial {
        command.args(["-s", serial]);
    }
    command
        .args([
            "--raw-stream",
            "--no-control",
            "--no-audio",
            "--video-bitrate",
            "8M",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    spawn_process_stdout(command, tx)
        .context("failed to spawn scrcpy (requires scrcpy >= 2.7 with --raw-stream)")
}

/// Locate the xtask binary for a host task that used to be a shell script.
/// Prefers the sibling binary next to this example (target/<profile>/xtask)
/// and falls back to `cargo run -p xtask` when it has not been built yet.
fn xtask_argv(subcommand: &str, args: &[String]) -> (String, Vec<String>) {
    let binary = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .and_then(|examples| examples.parent())
                .map(|dir| dir.join("xtask"))
        })
        .filter(|path| path.is_file());
    match binary {
        Some(path) => {
            let mut argv = vec![subcommand.to_string()];
            argv.extend(args.iter().cloned());
            (path.to_string_lossy().into_owned(), argv)
        }
        None => {
            let mut argv = vec![
                "run".to_string(),
                "-q".to_string(),
                "-p".to_string(),
                "xtask".to_string(),
                "--".to_string(),
                subcommand.to_string(),
            ];
            argv.extend(args.iter().cloned());
            ("cargo".to_string(), argv)
        }
    }
}

/// Spawn the physical-iPhone capture helper (DeviceKit H.264 / go-ios MJPEG).
fn spawn_ios_source(udid: &str, tx: mpsc::Sender<VideoNal>) -> Result<Child> {
    let (program, argv) = xtask_argv("ios-capture", &[udid.to_string()]);
    let mut command = Command::new(&program);
    command
        .args(&argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    spawn_process_stdout(command, tx).with_context(|| {
        format!(
            "failed to start {program} {}. Run cargo xtask ios-setup and check the iPhone connection",
            argv.join(" ")
        )
    })
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) {
    // SAFETY: kill(2) with a negative pid signals only the process group created
    // for the probe via process_group(0); no memory is accessed.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

async fn query_ios_metadata(
    udid: &str,
) -> Option<device_agent_android::ios_metadata::IosDeviceMetadata> {
    const TIMEOUT: Duration = Duration::from_secs(3);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "landevicefarm-devicectl-{}-{stamp}",
        std::process::id()
    ));
    if let Err(err) = std::fs::create_dir(&dir) {
        tracing::debug!(%err, "iOS metadata: temp dir unavailable");
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join("devices.json");
    let mut command = tokio::process::Command::new("xcrun");
    command
        .args(["devicectl", "list", "devices", "--json-output"])
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            tracing::debug!(%err, "iOS metadata: failed to run devicectl");
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return None;
        }
    };
    let pid = child.id();
    let handle = tokio::spawn(async move { child.wait().await });
    let metadata = match tokio::time::timeout(TIMEOUT, handle).await {
        Ok(Ok(Ok(status))) if status.success() => match tokio::fs::read_to_string(&path).await {
            Ok(json) => parse_devicectl_device_info(&json, udid),
            Err(err) => {
                tracing::debug!(%err, "iOS metadata: devicectl output unreadable");
                None
            }
        },
        Ok(Ok(Ok(status))) => {
            tracing::debug!(%status, "iOS metadata: devicectl list failed");
            None
        }
        Ok(Ok(Err(err))) => {
            tracing::debug!(%err, "iOS metadata: devicectl exited with error");
            None
        }
        Ok(Err(err)) => {
            tracing::debug!(%err, "iOS metadata: devicectl task failed");
            None
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = pid {
                signal_process_group(pid, libc::SIGTERM);
                tokio::time::sleep(Duration::from_millis(300)).await;
                signal_process_group(pid, libc::SIGKILL);
            }
            tracing::debug!("iOS metadata: devicectl list timed out");
            None
        }
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    metadata
}

async fn read_ios_battery(program: &str, args: &[String]) -> Result<f32> {
    const TIMEOUT: Duration = Duration::from_secs(15);
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let child = command
        .spawn()
        .with_context(|| format!("run {program} {}", args.join(" ")))?;
    let pid = child.id();
    let handle = tokio::spawn(async move { child.wait_with_output().await });
    let output = match tokio::time::timeout(TIMEOUT, handle).await {
        Ok(result) => result
            .context("battery probe task panicked")?
            .with_context(|| format!("run {program} {}", args.join(" ")))?,
        Err(_) => {
            // Ask the task to clean up via its TERM handler, then kill the whole
            // process group if it does not exit.
            #[cfg(unix)]
            if let Some(pid) = pid {
                signal_process_group(pid, libc::SIGTERM);
                tokio::time::sleep(Duration::from_millis(500)).await;
                signal_process_group(pid, libc::SIGKILL);
            }
            bail!("ios-battery timed out after {}s", TIMEOUT.as_secs());
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{} failed ({}): {}", program, output.status, stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_go_ios_battery_level(&stdout)
        .with_context(|| format!("invalid batterycheck JSON: {}", stdout.trim()))
}

/// Poll go-ios batterycheck for the iPhone: retry every 1-2 s until the first
/// sample (the capture tunnel may still be starting), then refresh every 10
/// seconds. Only battery level is published; go-ios reports no usable
/// temperature on this device.
async fn poll_ios_battery(program: String, args: Vec<String>, telemetry: TelemetryState) {
    let mut delay = Duration::from_secs(1);
    let mut has_sample = false;
    let mut warned = false;
    let mut attempts_without_sample = 0u32;
    loop {
        tokio::time::sleep(delay).await;
        match read_ios_battery(&program, &args).await {
            Ok(level) => {
                if telemetry.update_parts(Some(level), None) {
                    if warned {
                        tracing::info!(battery = level, "iOS battery telemetry recovered");
                    } else {
                        tracing::debug!(battery = level, "iOS battery telemetry updated");
                    }
                    warned = false;
                    has_sample = true;
                    attempts_without_sample = 0;
                    delay = Duration::from_secs(10);
                } else {
                    if !warned {
                        tracing::warn!(
                            battery = level,
                            "iOS battery value out of range; ignoring sample"
                        );
                        warned = true;
                    }
                    delay = if has_sample {
                        Duration::from_secs(10)
                    } else {
                        Duration::from_secs(1)
                    };
                }
            }
            Err(err) => {
                if has_sample {
                    if !warned {
                        tracing::warn!(%err, "iOS battery telemetry unavailable; retrying");
                        warned = true;
                    } else {
                        tracing::debug!(%err, "iOS battery telemetry still unavailable");
                    }
                    delay = Duration::from_secs(10);
                } else {
                    attempts_without_sample += 1;
                    if attempts_without_sample < 5 {
                        tracing::debug!(%err, "waiting for iOS battery telemetry");
                    } else if !warned {
                        tracing::warn!(%err, "iOS battery telemetry unavailable; retrying");
                        warned = true;
                    } else {
                        tracing::debug!(%err, "iOS battery telemetry still unavailable");
                    }
                    delay = if warned {
                        Duration::from_secs(2)
                    } else {
                        Duration::from_secs(1)
                    };
                }
            }
        }
    }
}

struct LogSource {
    label: &'static str,
    program: String,
    args: Vec<String>,
    parse: fn(&str) -> Option<String>,
}

/// Run a device log source command, retrying after failures. Lines pass
/// through the source parser, a 40 lines/s token-bucket limiter, and a bounded
/// `try_send` channel so high-volume syslog/logcat can never stall video or
/// input forwarding.
fn spawn_log_source(source: LogSource, tx: mpsc::Sender<String>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut limiter = LogRateLimiter::new(LOG_LINES_PER_SECOND);
        let mut announced = false;
        let mut warned = false;
        let mut attempts_without_lines = 0u32;
        let mut dropped: u64 = 0;

        loop {
            if tx.is_closed() {
                return;
            }
            let mut command = TokioCommand::new(&source.program);
            command
                .args(&source.args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            {
                command.process_group(0);
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(err) => {
                    attempts_without_lines += 1;
                    if !warned && attempts_without_lines >= 5 {
                        tracing::warn!(
                            source = source.label,
                            %err,
                            "device log source unavailable; retrying"
                        );
                        warned = true;
                    } else {
                        tracing::debug!(
                            source = source.label,
                            %err,
                            "device log source failed to start"
                        );
                    }
                    if !sleep_before_retry(&tx).await {
                        return;
                    }
                    continue;
                }
            };
            let Some(stdout) = child.stdout.take() else {
                tracing::debug!(source = source.label, "device log source stdout missing");
                terminate_child(&mut child).await;
                if !sleep_before_retry(&tx).await {
                    return;
                }
                continue;
            };
            let mut stderr_task = child
                .stderr
                .take()
                .map(|stderr| tokio::spawn(drain_stderr_tail(stderr)));
            let mut lines = BoundedLineReader::new(stdout, LOG_SOURCE_MAX_LINE_BYTES);
            let mut got_line = false;
            let mut closed_by_consumer = false;

            loop {
                tokio::select! {
                    _ = tx.closed() => {
                        closed_by_consumer = true;
                        break;
                    }
                    line = lines.next_line() => {
                        match line {
                            Ok(Some(raw)) => {
                                got_line = true;
                                attempts_without_lines = 0;
                                if !announced {
                                    tracing::info!(source = source.label, "device log source connected");
                                    announced = true;
                                }
                                if let Some(line) = (source.parse)(&raw) {
                                    if !limiter.allow() {
                                        dropped = dropped.saturating_add(1);
                                    } else {
                                        match tx.try_send(line) {
                                            Ok(()) => {}
                                            Err(mpsc::error::TrySendError::Full(_)) => {
                                                dropped = dropped.saturating_add(1);
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                closed_by_consumer = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                tracing::debug!(source = source.label, %err, "device log source read error");
                                break;
                            }
                        }
                    }
                }
            }

            if closed_by_consumer {
                terminate_child(&mut child).await;
                if let Some(task) = stderr_task.take() {
                    task.abort();
                }
                return;
            }

            let status = match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(status) => status.ok(),
                Err(_) => {
                    terminate_child(&mut child).await;
                    None
                }
            };
            let stderr_tail = take_stderr_tail(stderr_task.take()).await;

            if got_line {
                attempts_without_lines = 0;
                if !warned {
                    tracing::warn!(
                        source = source.label,
                        ?status,
                        stderr = %stderr_tail,
                        "device log source ended; retrying"
                    );
                    warned = true;
                } else {
                    tracing::debug!(
                        source = source.label,
                        ?status,
                        stderr = %stderr_tail,
                        dropped,
                        "device log source ended; retrying"
                    );
                }
            } else {
                attempts_without_lines += 1;
                if !warned && attempts_without_lines >= 5 {
                    tracing::warn!(
                        source = source.label,
                        ?status,
                        stderr = %stderr_tail,
                        "device log source unavailable; retrying"
                    );
                    warned = true;
                } else {
                    tracing::debug!(
                        source = source.label,
                        ?status,
                        stderr = %stderr_tail,
                        "device log source exited before producing lines"
                    );
                }
            }

            if !sleep_before_retry(&tx).await {
                return;
            }
        }
    })
}

async fn sleep_before_retry(tx: &mpsc::Sender<String>) -> bool {
    tokio::select! {
        _ = tx.closed() => false,
        _ = tokio::time::sleep(Duration::from_secs(2)) => true,
    }
}

async fn drain_stderr_tail(stderr: tokio::process::ChildStderr) -> String {
    const MAX_TAIL_LINES: usize = 8;
    const MAX_TAIL_BYTES: usize = 4096;
    let mut lines = BoundedLineReader::new(stderr, 1024);
    let mut tail = VecDeque::new();
    let mut tail_bytes = 0usize;
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        tail_bytes = tail_bytes.saturating_add(line.len());
        tail.push_back(line);
        while tail.len() > MAX_TAIL_LINES || tail_bytes > MAX_TAIL_BYTES {
            let Some(old) = tail.pop_front() else {
                break;
            };
            tail_bytes = tail_bytes.saturating_sub(old.len());
        }
    }
    tail.into_iter().collect::<Vec<_>>().join("\n")
}

async fn take_stderr_tail(task: Option<tokio::task::JoinHandle<String>>) -> String {
    let Some(mut task) = task else {
        return String::new();
    };
    match tokio::time::timeout(Duration::from_secs(1), &mut task).await {
        Ok(Ok(tail)) => tail,
        _ => {
            task.abort();
            String::new()
        }
    }
}

/// Stop a log source process group cleanly (TERM, then KILL its group).
async fn terminate_child(child: &mut TokioChild) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id();
    #[cfg(unix)]
    if let Some(pid) = pid {
        signal_process_group(pid, libc::SIGTERM);
    }
    // The wrapper scripts wait up to ~1 s for go-ios/adb before exiting and
    // removing their temp directory; give them time to finish cleanup.
    if tokio::time::timeout(Duration::from_millis(1500), child.wait())
        .await
        .is_ok()
    {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = pid {
        signal_process_group(pid, libc::SIGKILL);
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Read Annex-B H.264 from a child's stdout and forward NALs into `tx`.
fn spawn_process_stdout(mut command: Command, tx: mpsc::Sender<VideoNal>) -> Result<Child> {
    let mut child = command.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .context("video source stdout unavailable")?;

    std::thread::spawn(move || {
        let mut splitter = NalSplitter::new();
        let start = Instant::now();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for nal in splitter.feed(&buf[..n]) {
                        let video = VideoNal {
                            data: nal.data,
                            pts_us: start.elapsed().as_micros() as u64,
                            is_keyframe: nal.is_keyframe,
                        };
                        if tx.blocking_send(video).is_err() {
                            return;
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "video source read error");
                    break;
                }
            }
        }
        tracing::info!("video source ended");
    });

    Ok(child)
}
