//! `xtask ios-capture`: stream a physical iPhone screen as H.264 Annex-B.
//!
//! Preferred path (DeviceKit runner healthy):
//!   go-ios userspace tunnel -> DeviceKit /h264 stream (~25 fps) -> Rust relay
//! Fallback path (DeviceKit missing/unhealthy or IOS_INPUT=0):
//!   go-ios userspace tunnel -> screenshotr MJPEG (port 3333) -> Rust relay -> ffmpeg

use std::fs::{self, File};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::cmd::ios_devicekit::DEFAULT_BUNDLE_ID;
use crate::ios;
use crate::process::{self, ChildGuard, ParentWatchdog, WaitOutcome};
use crate::util;

const HELP: &str = "\
usage: cargo xtask ios-capture <udid>

Streams the USB-connected iPhone screen as H.264 Annex-B on stdout.
Uses DeviceKit's ~25 fps H.264 stream when available, falling back to the
go-ios MJPEG screenshot + ffmpeg relay (~2-10 fps). Requires cargo xtask
ios-setup; the iPhone must be connected, trusted and unlocked.

Env: GOIOS, IOS_FPS (2), IOS_BITRATE (4M), IOS_MAX_WIDTH (720),
     IOS_MAX_HEIGHT (1558), IOS_READY_TIMEOUT (20), IOS_INPUT (1),
     IOS_INPUT_PORT (12004), IOS_INPUT_TIMEOUT (15), IOS_BUNDLE_ID,
     IOS_H264_FPS (30), IOS_H264_SCALE (50), IOS_H264_BITRATE (4000000),
     IOS_H264_QUALITY (60), FFMPEG (ffmpeg), DEV_TOOLS_BIN (dir with built
     dev-tools binaries; default: target/debug, target/release, then build)
";

#[derive(Clone)]
struct Options {
    udid: String,
    fps: String,
    bitrate: String,
    max_width: String,
    max_height: String,
    ready_timeout: u64,
    input: bool,
    input_port: u16,
    input_timeout: u64,
    h264_fps: u32,
    h264_scale: u32,
    h264_bitrate: u32,
    h264_quality: u32,
    bundle_id: String,
    ffmpeg: String,
    goios: PathBuf,
}

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if args.is_empty() || crate::cli::help_requested(args) {
        eprint!("{HELP}");
        return Ok(if args.is_empty() { 1 } else { 0 });
    }
    let options = parse_options(args)?;
    let mut context = CaptureContext::new(options)?;
    let result = context.run_inner();
    let status = match &result {
        Ok(code) => *code,
        Err(_) => 1,
    };
    context.cleanup(status);
    result
}

fn parse_options(args: &[String]) -> anyhow::Result<Options> {
    let udid = args[0].clone();
    let root = util::workspace_root();
    let goios = ios::resolve_goios()?;
    if util::which("lsof").is_none() {
        bail!("lsof is required to check ports");
    }
    let ready_arg = util::env_or("IOS_READY_TIMEOUT", "20");
    let ready_timeout = util::parse_uint(&ready_arg)
        .filter(|value| *value >= 1)
        .ok_or_else(|| anyhow::anyhow!("IOS_READY_TIMEOUT must be a positive integer (seconds)"))?;
    let input_arg = util::env_or("IOS_INPUT", "1");
    if input_arg != "0" && input_arg != "1" {
        bail!("IOS_INPUT must be 0 or 1");
    }
    let input = input_arg == "1";
    let mut input_port = 12004;
    let mut input_timeout = 15;
    let mut h264_fps = 30;
    let mut h264_scale = 50;
    let mut h264_bitrate = 4_000_000;
    let mut h264_quality = 60;
    if input {
        let port_arg = util::env_or("IOS_INPUT_PORT", "12004");
        input_port = util::parse_uint(&port_arg)
            .filter(|value| (1..=65535).contains(value))
            .ok_or_else(|| anyhow::anyhow!("IOS_INPUT_PORT must be a port number (1-65535)"))?
            as u16;
        let timeout_arg = util::env_or("IOS_INPUT_TIMEOUT", "15");
        input_timeout = util::parse_uint(&timeout_arg)
            .filter(|value| *value >= 1)
            .ok_or_else(|| {
                anyhow::anyhow!("IOS_INPUT_TIMEOUT must be a positive integer (seconds)")
            })?;
        let fps_arg = util::env_or("IOS_H264_FPS", "30");
        h264_fps = util::parse_uint(&fps_arg)
            .filter(|value| (1..=60).contains(value))
            .ok_or_else(|| anyhow::anyhow!("IOS_H264_FPS must be an integer from 1 to 60"))?
            as u32;
        let scale_arg = util::env_or("IOS_H264_SCALE", "50");
        h264_scale = util::parse_uint(&scale_arg)
            .filter(|value| (10..=100).contains(value))
            .ok_or_else(|| anyhow::anyhow!("IOS_H264_SCALE must be an integer from 10 to 100"))?
            as u32;
        let bitrate_arg = util::env_or("IOS_H264_BITRATE", "4000000");
        h264_bitrate = util::parse_uint(&bitrate_arg)
            .filter(|value| (100_000..=10_000_000).contains(value))
            .ok_or_else(|| {
                anyhow::anyhow!("IOS_H264_BITRATE must be an integer from 100000 to 10000000")
            })? as u32;
        let quality_arg = util::env_or("IOS_H264_QUALITY", "60");
        h264_quality = util::parse_uint(&quality_arg)
            .filter(|value| (1..=100).contains(value))
            .ok_or_else(|| anyhow::anyhow!("IOS_H264_QUALITY must be an integer from 1 to 100"))?
            as u32;
        if ios::port_in_use(input_port) {
            bail!(
                "input port {input_port} is already in use; set IOS_INPUT_PORT to a free port (also for agent-host) or IOS_INPUT=0 for screen-only"
            );
        }
    }
    let mut bundle_id = util::env_opt("IOS_BUNDLE_ID").unwrap_or_default();
    if bundle_id.is_empty()
        && let Ok(text) = fs::read_to_string(root.join("target/tools/ios-ui/bundle-id"))
    {
        bundle_id = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    }
    if bundle_id.is_empty() {
        bundle_id = DEFAULT_BUNDLE_ID.to_string();
    }
    Ok(Options {
        udid,
        fps: util::env_or("IOS_FPS", "2"),
        bitrate: util::env_or("IOS_BITRATE", "4M"),
        max_width: util::env_or("IOS_MAX_WIDTH", "720"),
        max_height: util::env_or("IOS_MAX_HEIGHT", "1558"),
        ready_timeout,
        input,
        input_port,
        input_timeout,
        h264_fps,
        h264_scale,
        h264_bitrate,
        h264_quality,
        bundle_id,
        ffmpeg: util::env_or("FFMPEG", "ffmpeg"),
        goios,
    })
}

struct CaptureContext {
    options: Options,
    root: PathBuf,
    log_dir: Option<tempfile::TempDir>,
    log_path: PathBuf,
    watchdog: Option<ParentWatchdog>,
    tunnel: Option<ChildGuard>,
    stream: Option<ChildGuard>,
    relay: Option<ChildGuard>,
    ui: Option<ChildGuard>,
}

impl CaptureContext {
    fn new(options: Options) -> anyhow::Result<Self> {
        let root = util::workspace_root();
        let log_dir = tempfile::Builder::new().prefix("ios-capture.").tempdir()?;
        let log_path = log_dir.path().to_path_buf();
        Ok(Self {
            options,
            root,
            log_dir: Some(log_dir),
            log_path,
            watchdog: None,
            tunnel: None,
            stream: None,
            relay: None,
            ui: None,
        })
    }

    fn run_inner(&mut self) -> anyhow::Result<i32> {
        let options = self.options.clone();
        let log_dir = self.log_path.clone();
        process::install_signal_handlers()?;
        self.watchdog = Some(ParentWatchdog::start());

        eprintln!(
            "ios-capture: starting go-ios userspace tunnel ({})",
            options.udid
        );
        let tunnel_log = log_dir.join("tunnel.log");
        let mut tunnel_command = Command::new(&options.goios);
        tunnel_command
            .args(["tunnel", "start", "--userspace", "--udid", &options.udid])
            .current_dir(&log_dir);
        self.tunnel = Some(spawn_logged(&mut tunnel_command, &tunnel_log)?);

        let ready_steps = options.ready_timeout * 5;
        let tunnel = self.tunnel.as_mut().expect("tunnel started");
        for _ in 0..ready_steps {
            if log_contains(&tunnel_log, "userspace tunnel negotiated") {
                break;
            }
            if tunnel.try_wait()?.is_some() {
                bail!("go-ios tunnel exited; see {}", tunnel_log.display());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if !log_contains(&tunnel_log, "userspace tunnel negotiated") {
            bail!(
                "go-ios tunnel did not become ready within {}s (unlock/untrusted phone or Developer Mode off?); see {}",
                options.ready_timeout,
                tunnel_log.display()
            );
        }

        if options.input {
            eprintln!(
                "ios-capture: starting DeviceKit runner on port {} (bundle {})",
                options.input_port, options.bundle_id
            );
            let ui_log = log_dir.join("ui.log");
            let mut ui_command = Command::new(&options.goios);
            ui_command
                .args([
                    "ui",
                    "run",
                    "devicekit",
                    "--udid",
                    &options.udid,
                    "--bundleid",
                    &options.bundle_id,
                    "--host-port",
                    &options.input_port.to_string(),
                    "--log-output",
                ])
                .arg(log_dir.join("devicekit-xctest.log"))
                .current_dir(&log_dir);
            self.ui = Some(spawn_logged(&mut ui_command, &ui_log)?);

            let deadline = Instant::now() + Duration::from_secs(options.input_timeout);
            let mut input_ready = false;
            let health = format!("http://127.0.0.1:{}/health", options.input_port);
            loop {
                if Instant::now() >= deadline {
                    break;
                }
                if devicekit_healthy(&health) {
                    input_ready = true;
                    break;
                }
                let ui = self.ui.as_mut().expect("ui started");
                if ui.try_wait()?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            let ui_alive = matches!(self.ui.as_mut().expect("ui started").try_wait(), Ok(None));

            if input_ready {
                eprintln!(
                    "ios-capture: DeviceKit runner ready on port {}; using DeviceKit H.264 stream ({} fps, scale {}%, {} bps, quality {})",
                    options.input_port,
                    options.h264_fps,
                    options.h264_scale,
                    options.h264_bitrate,
                    options.h264_quality
                );
                let started_file = log_dir.join("devicekit-stream.started");
                let _ = fs::remove_file(&started_file);
                self.relay = Some(self.dev_tool(
                    "ios-devicekit-stream",
                    &[
                        "--host".into(),
                        "127.0.0.1".into(),
                        "--port".into(),
                        options.input_port.to_string(),
                        "--fps".into(),
                        options.h264_fps.to_string(),
                        "--scale".into(),
                        options.h264_scale.to_string(),
                        "--bitrate".into(),
                        options.h264_bitrate.to_string(),
                        "--quality".into(),
                        options.h264_quality.to_string(),
                        "--started-file".into(),
                        started_file.to_string_lossy().into_owned(),
                    ],
                )?);

                match self.wait_relay()? {
                    RelayEnd::Interrupted(code) => return Ok(code),
                    RelayEnd::Exited(code) => {
                        if code == 0 {
                            return Ok(0);
                        }
                        if !started_file.exists() {
                            eprintln!(
                                "ios-capture: warning: DeviceKit H.264 stream failed before video (exit {code}); falling back to go-ios MJPEG stream"
                            );
                        } else {
                            bail!(
                                "DeviceKit H.264 stream failed after video started (exit {code})"
                            );
                        }
                    }
                }
            } else {
                if ui_alive {
                    eprintln!(
                        "ios-capture: warning: DeviceKit runner not ready after {}s; falling back to go-ios MJPEG stream",
                        options.input_timeout
                    );
                } else {
                    eprintln!(
                        "ios-capture: warning: DeviceKit runner exited; falling back to go-ios MJPEG stream (run cargo xtask ios-setup for high-fps stream + input)"
                    );
                }
                if fs::metadata(&ui_log)
                    .map(|meta| meta.len() > 0)
                    .unwrap_or(false)
                {
                    ios::tail_to_stderr(&ui_log, 5);
                }
            }
        }

        {
            let ffmpeg = resolve_ffmpeg(&options.ffmpeg)?;
            if ios::port_in_use(3333) {
                bail!("port 3333 is already in use (another legacy iOS stream?)");
            }
            eprintln!("ios-capture: starting go-ios MJPEG stream on port 3333");
            let stream_log = log_dir.join("stream.log");
            let mut stream_command = Command::new(&options.goios);
            stream_command
                .args(["screenshot", "--stream", "--udid", &options.udid])
                .current_dir(&log_dir);
            self.stream = Some(spawn_logged(&mut stream_command, &stream_log)?);

            let stream = self.stream.as_mut().expect("stream started");
            for _ in 0..ready_steps {
                if port_open(3333) {
                    break;
                }
                if stream.try_wait()?.is_some() {
                    bail!("go-ios stream exited; see {}", stream_log.display());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            if !port_open(3333) {
                bail!(
                    "MJPEG stream did not open port 3333 within {}s (phone locked/not trusted?); see {}",
                    options.ready_timeout,
                    stream_log.display()
                );
            }

            eprintln!(
                "ios-capture: relaying MJPEG -> H.264 ({} nominal fps, {})",
                options.fps, options.bitrate
            );
            self.relay = Some(self.dev_tool(
                "ios-mjpeg",
                &[
                    "--host".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    "3333".into(),
                    "--fps".into(),
                    options.fps.clone(),
                    "--bitrate".into(),
                    options.bitrate.clone(),
                    "--max-width".into(),
                    options.max_width.clone(),
                    "--max-height".into(),
                    options.max_height.clone(),
                    "--ffmpeg".into(),
                    ffmpeg.to_string_lossy().into_owned(),
                ],
            )?);
        }

        match self.wait_relay()? {
            RelayEnd::Interrupted(code) => Ok(code),
            RelayEnd::Exited(code) => Ok(code),
        }
    }

    fn dev_tool(&self, name: &str, args: &[String]) -> anyhow::Result<ChildGuard> {
        if let Some(dir) = util::env_opt("DEV_TOOLS_BIN") {
            let binary = PathBuf::from(dir).join(name);
            if !util::is_executable(&binary) {
                bail!("dev-tools binary not executable: {}", binary.display());
            }
            return spawn_plain(&binary, args);
        }
        for dir in [
            self.root.join("target/debug"),
            self.root.join("target/release"),
        ] {
            let binary = dir.join(name);
            if util::is_executable(&binary) {
                return spawn_plain(&binary, args);
            }
        }
        if util::which("cargo").is_none() {
            bail!("cargo not found; build dev-tools first (cargo build -p dev-tools)");
        }
        let cargo = util::env_opt("CARGO").unwrap_or_else(|| "cargo".to_string());
        let status = Command::new(&cargo)
            .args([
                "build",
                "-q",
                "--manifest-path",
                &self.root.join("Cargo.toml").to_string_lossy(),
                "-p",
                "dev-tools",
                "--bin",
                name,
            ])
            .status()
            .context("failed to run cargo build -p dev-tools")?;
        if !status.success() {
            bail!("failed to build dev-tools binary: {name}");
        }
        spawn_plain(&self.root.join("target/debug").join(name), args)
    }

    fn wait_relay(&mut self) -> anyhow::Result<RelayEnd> {
        let mut relay = self.relay.take().expect("relay started");
        let outcome = process::wait_interruptible(&mut relay)?;
        match outcome {
            WaitOutcome::Interrupted(signal) => {
                self.relay = Some(relay);
                Ok(RelayEnd::Interrupted(process::interrupted_code(signal)))
            }
            WaitOutcome::Exited(status) => Ok(RelayEnd::Exited(util::status_code(status))),
        }
    }

    /// Kill every child (relay first, then the rest), give them two seconds,
    /// then SIGKILL; keep or delete the log directory based on the exit status.
    fn cleanup(&mut self, status: i32) {
        self.watchdog = None;

        let relay_children: Vec<u32> = self
            .relay
            .as_ref()
            .and_then(ChildGuard::pid)
            .map(process::child_pids)
            .unwrap_or_default();
        let mut children: Vec<&mut ChildGuard> = Vec::new();
        for child in [
            &mut self.relay,
            &mut self.stream,
            &mut self.tunnel,
            &mut self.ui,
        ]
        .into_iter()
        .flatten()
        {
            children.push(child);
        }
        if !children.is_empty() {
            for child in &children {
                if let Some(pid) = child.pid() {
                    process::send_signal(pid, process::term_signal());
                }
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let mut alive = children
                    .iter_mut()
                    .any(|child| matches!(child.try_wait(), Ok(None)));
                if !alive && !relay_children.is_empty() {
                    alive = relay_children
                        .iter()
                        .any(|pid| process::process_alive(*pid as i32));
                }
                if !alive {
                    break;
                }
                if Instant::now() >= deadline {
                    for child in children.iter_mut() {
                        if let Some(pid) = child.pid() {
                            process::send_signal(pid, process::kill_signal());
                        }
                    }
                    for pid in &relay_children {
                        process::send_signal(*pid, process::kill_signal());
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            for child in children {
                let _ = child.wait();
            }
        }

        if status != 0
            && status != 130
            && status != 143
            && let Some(dir) = self.log_dir.take()
        {
            let path = dir.keep();
            eprintln!(
                "ios-capture: failed (exit {status}); logs: {}",
                path.display()
            );
            for name in ["tunnel", "stream", "ui"] {
                let log = path.join(format!("{name}.log"));
                if fs::metadata(&log)
                    .map(|meta| meta.len() > 0)
                    .unwrap_or(false)
                {
                    eprintln!("--- {name}.log ---");
                    ios::tail_to_stderr(&log, 20);
                }
            }
        }
    }
}

enum RelayEnd {
    Exited(i32),
    Interrupted(i32),
}

fn spawn_plain(binary: &Path, args: &[String]) -> anyhow::Result<ChildGuard> {
    let mut command = Command::new(binary);
    command.args(args);
    ChildGuard::spawn(&mut command).map_err(Into::into)
}

fn spawn_logged(command: &mut Command, log: &Path) -> anyhow::Result<ChildGuard> {
    let file =
        File::create(log).with_context(|| format!("cannot create log file {}", log.display()))?;
    command
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    ChildGuard::spawn(command).map_err(Into::into)
}

fn log_contains(path: &Path, needle: &str) -> bool {
    fs::read_to_string(path)
        .map(|text| text.contains(needle))
        .unwrap_or(false)
}

fn devicekit_healthy(url: &str) -> bool {
    matches!(
        crate::http::get(url, Duration::from_secs(1)),
        Ok((status, body)) if (200..400).contains(&status) && body.trim() == "OK"
    )
}

fn port_open(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok()
}

fn resolve_ffmpeg(value: &str) -> anyhow::Result<PathBuf> {
    if value.contains('/') {
        let path = PathBuf::from(value);
        if !util::is_executable(&path) {
            bail!("ffmpeg is not executable: {value}");
        }
        return Ok(path);
    }
    util::which(value).ok_or_else(|| {
        anyhow::anyhow!(
            "ffmpeg not found (required for the MJPEG fallback); run cargo xtask ios-setup"
        )
    })
}
