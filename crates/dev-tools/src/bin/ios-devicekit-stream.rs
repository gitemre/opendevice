//! Relay DeviceKit's H.264 screen stream (GET /h264) to stdout as Annex-B H.264.
//!
//! DeviceKit's /h264 endpoint already serves Annex-B H.264; this binary only
//! opens the HTTP stream, applies backpressure to stdout, and handles shutdown
//! and error cases cleanly (diagnostics on stderr, video bytes only on stdout).
//!
//! Rust port of the former `scripts/ios-devicekit-stream.mjs`.

use std::io::{self, Read, Write};
use std::process::exit;
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::Duration;

use dev_tools::cli;
use dev_tools::numbers;
use dev_tools::signals;

const NAME: &str = "ios-devicekit-stream";

const USAGE: &str = "usage: ios-devicekit-stream [options]

Relay DeviceKit's H.264 screen stream to Annex-B H.264 on stdout.

Options:
  --host <host>        DeviceKit host (default 127.0.0.1)
  --port <port>        DeviceKit port (default 12004)
  --fps <fps>          stream FPS 1-60 (default 30)
  --scale <percent>    scale percent 10-100 (default 50)
  --bitrate <bps>      target bitrate 100000-10000000 (default 4000000)
  --quality <percent>  encoder quality 1-100 (default 60)
  --timeout-ms <ms>    connect/header and idle timeout (default 15000)
  -h, --help           show this help";

#[derive(Debug)]
struct Options {
    host: String,
    port: u16,
    fps: u32,
    scale: u32,
    bitrate: u64,
    quality: u32,
    timeout_ms: u64,
    started_file: Option<String>,
}

enum Message {
    Chunk(Vec<u8>),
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
            "scale",
            "bitrate",
            "quality",
            "timeout-ms",
            "started-file",
        ],
        &["help"],
    )?;
    if parsed.flag("help") {
        println!("{USAGE}");
        return Ok(None);
    }

    let host = parsed
        .value("host")
        .unwrap_or("127.0.0.1")
        .trim()
        .to_string();
    if host.is_empty() {
        return Err("--host must not be empty".to_string());
    }

    let raw_port = parsed.value("port").unwrap_or("12004");
    let port = integer_arg(raw_port, "port")?;
    if !(1..=65535).contains(&port) {
        return Err(format!("invalid --port: {raw_port}"));
    }

    let raw_fps = parsed.value("fps").unwrap_or("30");
    let fps = integer_arg(raw_fps, "fps")?;
    if !(1..=60).contains(&fps) {
        return Err(format!("invalid --fps: {raw_fps}"));
    }

    let raw_scale = parsed.value("scale").unwrap_or("50");
    let scale = integer_arg(raw_scale, "scale")?;
    if !(10..=100).contains(&scale) {
        return Err(format!("invalid --scale: {raw_scale}"));
    }

    let raw_bitrate = parsed.value("bitrate").unwrap_or("4000000");
    let bitrate = integer_arg(raw_bitrate, "bitrate")?;
    if !(100_000..=10_000_000).contains(&bitrate) {
        return Err(format!("invalid --bitrate: {raw_bitrate}"));
    }

    let raw_quality = parsed.value("quality").unwrap_or("60");
    let quality = integer_arg(raw_quality, "quality")?;
    if !(1..=100).contains(&quality) {
        return Err(format!("invalid --quality: {raw_quality}"));
    }

    let raw_timeout = parsed.value("timeout-ms").unwrap_or("15000");
    let timeout_ms = integer_arg(raw_timeout, "timeout-ms")?;
    if !(1..=600_000).contains(&timeout_ms) {
        return Err(format!("invalid --timeout-ms: {raw_timeout}"));
    }

    Ok(Some(Options {
        host,
        port: port as u16,
        fps: fps as u32,
        scale: scale as u32,
        bitrate: bitrate as u64,
        quality: quality as u32,
        timeout_ms: timeout_ms as u64,
        started_file: parsed.value("started-file").map(str::to_string),
    }))
}

fn stream_path(options: &Options) -> String {
    format!(
        "/h264?fps={}&bitrate={}&quality={}&scale={}",
        options.fps, options.bitrate, options.quality, options.scale
    )
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn stream_http(url: &str, timeout: Duration, sender: SyncSender<Message>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .redirects(0)
        .build();
    let response = match agent.get(url).call() {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) => {
            let _ = sender.send(Message::Error(format!(
                "DeviceKit H.264 stream returned HTTP {code}"
            )));
            return;
        }
        Err(ureq::Error::Transport(transport)) => {
            let message = if transport_was_timeout(&transport) {
                format!(
                    "DeviceKit request timed out after {}ms",
                    timeout.as_millis()
                )
            } else {
                format!("DeviceKit request failed: {transport}")
            };
            let _ = sender.send(Message::Error(message));
            return;
        }
    };
    if response.status() != 200 {
        let _ = sender.send(Message::Error(format!(
            "DeviceKit H.264 stream returned HTTP {}",
            response.status()
        )));
        return;
    }

    let mut reader = response.into_reader();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                let _ = sender.send(Message::End);
                return;
            }
            Ok(read) => {
                if sender
                    .send(Message::Chunk(buffer[..read].to_vec()))
                    .is_err()
                {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::TimedOut
                    || error.kind() == io::ErrorKind::WouldBlock =>
            {
                let _ = sender.send(Message::Error(format!(
                    "DeviceKit H.264 stream idle for {}ms",
                    timeout.as_millis()
                )));
                return;
            }
            Err(error) => {
                let _ = sender.send(Message::Error(format!(
                    "DeviceKit stream read failed: {error}"
                )));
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

fn relay(options: Options) -> Result<(), String> {
    signals::install();
    let timeout = Duration::from_millis(options.timeout_ms);
    let url = format!(
        "http://{}{}",
        authority(&options.host, options.port),
        stream_path(&options)
    );

    let (sender, receiver) = sync_channel::<Message>(8);
    thread::spawn(move || stream_http(&url, timeout, sender));

    let mut stdout = io::stdout().lock();
    let mut started_file = options.started_file;
    loop {
        if let Some(signal) = signals::pending() {
            let _ = stdout.flush();
            exit(signals::exit_code(signal));
        }
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(Message::Chunk(chunk)) => {
                if let Some(path) = started_file.take() {
                    // Best-effort diagnostic marker, like the Node version.
                    let _ = std::fs::write(path, "1");
                }
                match stdout.write_all(&chunk).and_then(|()| stdout.flush()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => exit(0),
                    Err(error) => return Err(format!("stdout error: {error}")),
                }
            }
            Ok(Message::Error(message)) => return Err(message),
            Ok(Message::End) => {
                return Err("DeviceKit H.264 stream ended unexpectedly".to_string());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("DeviceKit H.264 stream ended unexpectedly".to_string());
            }
        }
    }
}

fn main() {
    let options = match parse_cli() {
        Ok(Some(options)) => options,
        Ok(None) => return,
        Err(error) => {
            eprintln!("{NAME}: {error}\n\n{USAGE}");
            exit(1);
        }
    };
    if let Err(error) = relay(options) {
        eprintln!("{NAME}: {error}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            host: "127.0.0.1".to_string(),
            port: 12004,
            fps: 30,
            scale: 50,
            bitrate: 4_000_000,
            quality: 60,
            timeout_ms: 15_000,
            started_file: None,
        }
    }

    #[test]
    fn stream_path_matches_the_node_parameter_order() {
        assert_eq!(
            stream_path(&options()),
            "/h264?fps=30&bitrate=4000000&quality=60&scale=50"
        );
    }

    #[test]
    fn authority_brackets_ipv6_hosts() {
        assert_eq!(authority("127.0.0.1", 12004), "127.0.0.1:12004");
        assert_eq!(authority("::1", 12004), "[::1]:12004");
    }
}
