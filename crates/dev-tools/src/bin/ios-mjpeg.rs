//! Relay the go-ios MJPEG screen stream to H.264 Annex-B on stdout.
//!
//! `go-ios screenshot --stream` serves multipart/x-mixed-replace with
//! `Content-type: image/jpg`; ffmpeg's mpjpeg demuxer rejects that spelling, so
//! this binary parses JPEG parts itself (see `dev_tools::mjpeg`) and pipes them
//! to ffmpeg stdin, forwarding ffmpeg's H.264 stdout.
//!
//! Rust port of the former `scripts/ios-mjpeg.mjs`.

use std::io::{self, Read, Write};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use dev_tools::cli;
use dev_tools::mjpeg::MjpegParser;
use dev_tools::numbers;
use dev_tools::signals;

const NAME: &str = "ios-mjpeg";

const REQUEST_NONE: u8 = 0;
const REQUEST_EXIT_OK: u8 = 1;
const REQUEST_EXIT_ERROR: u8 = 2;

/// Set by the ffmpeg-stdout copier when stdout requests shutdown.
static STDOUT_REQUEST: AtomicU8 = AtomicU8::new(REQUEST_NONE);

const USAGE: &str = "usage: ios-mjpeg [options]

Relay go-ios MJPEG output to H.264 Annex-B on stdout.

Options:
  --host <host>        MJPEG host (default 127.0.0.1)
  --port <port>        MJPEG port (default 3333)
  --fps <fps>          encoder input frame rate (default 2)
  --bitrate <rate>     encoder bitrate (default 4M)
  --max-width <px>     downscale cap width (default 720)
  --max-height <px>    downscale cap height (default 1558)
  --ffmpeg <path>      ffmpeg binary (default ffmpeg)
  --timeout-ms <ms>    connect/header and idle timeout (default 15000)
  -h, --help           show this help";

#[derive(Debug)]
struct Options {
    host: String,
    port: u16,
    fps: f64,
    bitrate: String,
    max_width: u32,
    max_height: u32,
    ffmpeg: String,
    timeout_ms: u64,
}

enum Message {
    Frame(Vec<u8>),
    Error(String),
    End,
}

fn integer_arg(raw: &str, name: &str) -> Result<i64, String> {
    numbers::parse_integer(raw).ok_or_else(|| format!("invalid --{name}: {raw}"))
}

fn parse_cli() -> Result<Option<Options>, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = cli::parse(
        &args,
        &[
            "host",
            "port",
            "fps",
            "bitrate",
            "max-width",
            "max-height",
            "ffmpeg",
            "timeout-ms",
        ],
        &["help"],
    )?;
    if parsed.flag("help") {
        println!("{USAGE}");
        return Ok(None);
    }

    let raw_port = parsed.value("port").unwrap_or("3333");
    let port = integer_arg(raw_port, "port")?;
    if !(1..=65535).contains(&port) {
        return Err(format!("invalid --port: {raw_port}"));
    }

    let raw_fps = parsed.value("fps").unwrap_or("2");
    let fps = numbers::parse_number(raw_fps)
        .filter(|fps| fps.is_finite() && *fps > 0.0 && *fps <= 60.0)
        .ok_or_else(|| format!("invalid --fps: {raw_fps}"))?;

    let raw_max_width = parsed.value("max-width").unwrap_or("720");
    let max_width = integer_arg(raw_max_width, "max-width")?;
    if !(2..=4096).contains(&max_width) {
        return Err(format!("invalid --max-width: {raw_max_width}"));
    }

    let raw_max_height = parsed.value("max-height").unwrap_or("1558");
    let max_height = integer_arg(raw_max_height, "max-height")?;
    if !(2..=4096).contains(&max_height) {
        return Err(format!("invalid --max-height: {raw_max_height}"));
    }

    let bitrate = parsed.value("bitrate").unwrap_or("4M").to_string();
    if bitrate.trim().is_empty() {
        return Err("--bitrate must not be empty".to_string());
    }

    let raw_timeout = parsed.value("timeout-ms").unwrap_or("15000");
    let timeout_ms = integer_arg(raw_timeout, "timeout-ms")?;
    if !(1..=600_000).contains(&timeout_ms) {
        return Err(format!("invalid --timeout-ms: {raw_timeout}"));
    }

    Ok(Some(Options {
        host: parsed.value("host").unwrap_or("127.0.0.1").to_string(),
        port: port as u16,
        fps,
        bitrate,
        max_width: max_width as u32,
        max_height: max_height as u32,
        ffmpeg: parsed.value("ffmpeg").unwrap_or("ffmpeg").to_string(),
        timeout_ms: timeout_ms as u64,
    }))
}

fn ffmpeg_args(options: &Options) -> Vec<String> {
    let filter = format!(
        "scale={}:{}:force_original_aspect_ratio=decrease,\
         scale=in_range=full:out_range=limited,format=yuv420p",
        options.max_width, options.max_height
    );
    let gop = (options.fps * 2.0).round().max(1.0) as i64;
    [
        "-hide_banner",
        "-loglevel",
        "error",
        "-analyzeduration",
        "0",
        "-probesize",
        "32",
        "-f",
        "mjpeg",
        "-framerate",
        &options.fps.to_string(),
        "-i",
        "pipe:0",
        "-vf",
        &filter,
        "-c:v",
        "h264_videotoolbox",
        "-realtime",
        "true",
        "-allow_sw",
        "1",
        "-profile:v",
        "high",
        "-pix_fmt",
        "yuv420p",
        "-color_range",
        "tv",
        "-g",
        &gop.to_string(),
        "-b:v",
        &options.bitrate,
        "-flush_packets",
        "1",
        "-f",
        "h264",
        "pipe:1",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn read_stream(host: &str, port: u16, timeout: Duration, sender: SyncSender<Message>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .redirects(0)
        .build();
    let url = format!("http://{}/", authority(host, port));
    let response = match agent.get(&url).call() {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) => {
            let _ = sender.send(Message::Error(format!("MJPEG server returned HTTP {code}")));
            return;
        }
        Err(ureq::Error::Transport(transport)) => {
            let message = if transport_was_timeout(&transport) {
                format!("MJPEG request timed out after {}ms", timeout.as_millis())
            } else {
                format!("MJPEG request failed: {transport}")
            };
            let _ = sender.send(Message::Error(message));
            return;
        }
    };
    if response.status() != 200 {
        let _ = sender.send(Message::Error(format!(
            "MJPEG server returned HTTP {}",
            response.status()
        )));
        return;
    }

    let mut reader = response.into_reader();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut parser = MjpegParser::default();
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                let _ = sender.send(Message::End);
                return;
            }
            Ok(read) => {
                for frame in parser.feed(&buffer[..read]) {
                    if sender.send(Message::Frame(frame)).is_err() {
                        return;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::TimedOut
                    || error.kind() == io::ErrorKind::WouldBlock =>
            {
                let _ = sender.send(Message::Error(format!(
                    "MJPEG stream idle for {}ms",
                    timeout.as_millis()
                )));
                return;
            }
            Err(error) => {
                let _ = sender.send(Message::Error(format!("MJPEG stream read failed: {error}")));
                return;
            }
        }
    }
}

fn transport_was_timeout(transport: &ureq::Transport) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> =
        std::error::Error::source(transport);
    while let Some(cause) = source {
        if let Some(io_error) = cause.downcast_ref::<io::Error>() {
            return io_error.kind() == io::ErrorKind::TimedOut;
        }
        source = cause.source();
    }
    false
}

fn copy_ffmpeg_stdout(mut source: ChildStdout) {
    let mut stdout = io::stdout().lock();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match source.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                if let Err(error) = stdout
                    .write_all(&buffer[..read])
                    .and_then(|()| stdout.flush())
                {
                    let request = if error.kind() == io::ErrorKind::BrokenPipe {
                        REQUEST_EXIT_OK
                    } else {
                        REQUEST_EXIT_ERROR
                    };
                    STDOUT_REQUEST.store(request, Ordering::SeqCst);
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                STDOUT_REQUEST.store(REQUEST_EXIT_ERROR, Ordering::SeqCst);
                return;
            }
        }
    }
}

fn signal_label(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        3 => "SIGQUIT".to_string(),
        6 => "SIGABRT".to_string(),
        9 => "SIGKILL".to_string(),
        11 => "SIGSEGV".to_string(),
        13 => "SIGPIPE".to_string(),
        15 => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
}

fn status_label(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return code.to_string();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return signal_label(signal);
        }
    }
    "unknown".to_string()
}

fn describe_ffmpeg_exit(status: &ExitStatus) -> String {
    if status.success() {
        "ffmpeg stdin closed".to_string()
    } else {
        format!("ffmpeg exited with status {}", status_label(status))
    }
}

#[cfg(unix)]
fn send_signal(child: &Child, signal: i32) {
    // SAFETY: kill(2) on the child's pid; the child handle owns that process.
    unsafe {
        libc::kill(child.id() as libc::pid_t, signal);
    }
}

#[cfg(not(unix))]
fn send_signal(child: &Child, _signal: i32) {
    let _ = child.kill();
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Close stdin, then give ffmpeg a brief chance to exit before escalating to
/// SIGTERM and finally SIGKILL (the Node script did the same so a normal
/// shutdown does not print muxer errors).
fn finish_ffmpeg(child: &mut Child) {
    if wait_timeout(child, Duration::from_millis(300)).is_some() {
        return;
    }
    send_signal(child, 15);
    if wait_timeout(child, Duration::from_millis(1500)).is_some() {
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn relay(options: Options) -> Result<i32, String> {
    signals::install();
    let mut child = Command::new(&options.ffmpeg)
        .args(ffmpeg_args(&options))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("failed to start ffmpeg ({}): {error}", options.ffmpeg))?;
    let mut stdin = child.stdin.take().expect("ffmpeg stdin is piped");
    let stdout = child.stdout.take().expect("ffmpeg stdout is piped");
    thread::spawn(move || copy_ffmpeg_stdout(stdout));

    let timeout = Duration::from_millis(options.timeout_ms);
    let (sender, receiver) = sync_channel::<Message>(8);
    {
        let host = options.host;
        let port = options.port;
        thread::spawn(move || read_stream(&host, port, timeout, sender));
    }

    let exit_code = loop {
        if let Some(signal) = signals::pending() {
            break signals::exit_code(signal);
        }
        match STDOUT_REQUEST.load(Ordering::SeqCst) {
            REQUEST_EXIT_OK => break 0,
            REQUEST_EXIT_ERROR => break 1,
            _ => {}
        }
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(Message::Frame(frame)) => {
                if let Err(error) = stdin.write_all(&frame) {
                    if error.kind() == io::ErrorKind::BrokenPipe {
                        eprintln!("{NAME}: ffmpeg stdin closed");
                    } else {
                        eprintln!("{NAME}: ffmpeg stdin error: {error}");
                    }
                    break 1;
                }
            }
            Ok(Message::Error(message)) => {
                eprintln!("{NAME}: {message}");
                break 1;
            }
            Ok(Message::End) => {
                eprintln!("{NAME}: MJPEG stream ended unexpectedly");
                break 1;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                eprintln!("{NAME}: MJPEG stream ended unexpectedly");
                break 1;
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            eprintln!("{NAME}: {}", describe_ffmpeg_exit(&status));
            break 1;
        }
    };

    drop(receiver);
    drop(stdin);
    finish_ffmpeg(&mut child);
    Ok(exit_code)
}

fn main() {
    let options = match parse_cli() {
        Ok(Some(options)) => options,
        Ok(None) => return,
        Err(error) => {
            eprintln!("{NAME}: {error}\n\n{USAGE}");
            std::process::exit(1);
        }
    };
    match relay(options) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("{NAME}: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_arguments_match_the_node_script() {
        let options = Options {
            host: "127.0.0.1".to_string(),
            port: 3333,
            fps: 2.0,
            bitrate: "4M".to_string(),
            max_width: 720,
            max_height: 1558,
            ffmpeg: "ffmpeg".to_string(),
            timeout_ms: 15_000,
        };
        assert_eq!(
            ffmpeg_args(&options),
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-analyzeduration",
                "0",
                "-probesize",
                "32",
                "-f",
                "mjpeg",
                "-framerate",
                "2",
                "-i",
                "pipe:0",
                "-vf",
                "scale=720:1558:force_original_aspect_ratio=decrease,\
                 scale=in_range=full:out_range=limited,format=yuv420p",
                "-c:v",
                "h264_videotoolbox",
                "-realtime",
                "true",
                "-allow_sw",
                "1",
                "-profile:v",
                "high",
                "-pix_fmt",
                "yuv420p",
                "-color_range",
                "tv",
                "-g",
                "4",
                "-b:v",
                "4M",
                "-flush_packets",
                "1",
                "-f",
                "h264",
                "pipe:1",
            ]
        );
    }
}
