//! Fake device agent for manual server demos:
//! registers, streams synthetic NALs + telemetry, answers Ping with Pong,
//! prints viewer input/control events, and reconnects with backoff.
//!
//! Synthetic NALs are for protocol/tooling tests, not WebCodecs decoding; use
//! `agent-host --file` or the Android app for a browser-viewable stream.
//!
//! ```text
//! cargo run -p farm-server --example fake-device -- --id demo --name "Demo Device"
//! ```

use std::{env, time::Duration};

use anyhow::{Context, Result, bail};
use device_farm_protocol::{
    Frame,
    types::{ControlMsg, Platform},
};
use futures_util::{SinkExt, StreamExt};
use tokio::time::{MissedTickBehavior, interval};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, http::Uri},
};

const USAGE: &str = "\
fake-device [options]
  --server <ws-url>       farm server device endpoint
                          (default ws://127.0.0.1:8080/ws/devices)
  --id <device-id>        device id (default fake-device)
  --name <name>           display name (default Fake Device)
  --width <px>            screen width (default 1080)
  --height <px>           screen height (default 2400)
  --fps <fps>             synthetic video rate (default 10)
  --gop <frames>          keyframe interval (default 20)
  --telemetry-secs <s>    telemetry period (default 5)
  --log-secs <s>          synthetic log period (default 2; 0 disables)
  -h, --help              show this help";

struct Args {
    server: String,
    id: String,
    name: String,
    width: u32,
    height: u32,
    fps: u32,
    gop: u32,
    telemetry_secs: u64,
    log_secs: u64,
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        server: "ws://127.0.0.1:8080/ws/devices".to_string(),
        id: "fake-device".to_string(),
        name: "Fake Device".to_string(),
        width: 1080,
        height: 2400,
        fps: 10,
        gop: 20,
        telemetry_secs: 5,
        log_secs: 2,
    };
    let mut iter = env::args().skip(1);
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--server" => args.server = next_value(&mut iter, "--server")?,
            "--id" => args.id = next_value(&mut iter, "--id")?,
            "--name" => args.name = next_value(&mut iter, "--name")?,
            "--width" => args.width = parse_value(&mut iter, "--width")?,
            "--height" => args.height = parse_value(&mut iter, "--height")?,
            "--fps" => args.fps = parse_value(&mut iter, "--fps")?,
            "--gop" => args.gop = parse_value(&mut iter, "--gop")?,
            "--telemetry-secs" => args.telemetry_secs = parse_value(&mut iter, "--telemetry-secs")?,
            "--log-secs" => args.log_secs = parse_value(&mut iter, "--log-secs")?,
            "-h" | "--help" => return Ok(None),
            other => bail!("unknown argument `{other}`\n\n{USAGE}"),
        }
    }
    if args.id.trim().is_empty() {
        bail!("--id must not be empty");
    }
    if args.width == 0 || args.height == 0 {
        bail!("--width and --height must be > 0");
    }
    if args.fps == 0 || args.fps > 1000 {
        bail!("--fps must be between 1 and 1000");
    }
    if args.gop == 0 || args.telemetry_secs == 0 {
        bail!("--gop and --telemetry-secs must be > 0");
    }
    args.server = normalize_server_url(&args.server)?;
    Ok(Some(args))
}

fn normalize_server_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let uri: Uri = trimmed
        .parse()
        .with_context(|| format!("invalid --server URL `{raw}`"))?;
    let scheme = uri.scheme_str().unwrap_or_default();
    if scheme != "ws" && scheme != "wss" {
        bail!("--server must start with ws:// or wss:// (got `{raw}`)");
    }
    match uri.host() {
        Some(host) if !host.is_empty() => {}
        _ => bail!("--server needs a host (got `{raw}`)"),
    }
    let authority = uri.authority().map(|value| value.as_str()).unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let has_port = if host_port.starts_with('[') {
        host_port.contains("]:")
    } else {
        host_port.contains(':')
    };
    if (has_port && uri.port_u16().is_none()) || uri.port_u16() == Some(0) {
        bail!("invalid --server port (got `{raw}`)");
    }
    Ok(trimmed.to_string())
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next().with_context(|| format!("{flag} needs a value"))
}

fn parse_value<T>(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let raw = next_value(iter, flag)?;
    raw.parse()
        .map_err(|err| anyhow::anyhow!("invalid {flag} value `{raw}`: {err}"))
}

impl Args {
    fn register_msg(&self) -> ControlMsg {
        ControlMsg::Register {
            device_id: self.id.clone(),
            name: self.name.clone(),
            platform: Platform::Android,
            model: Some("Fake Device".to_string()),
            os_version: Some("15".to_string()),
            serial: Some("fake-serial".to_string()),
            screen_width: Some(self.width),
            screen_height: Some(self.height),
            density_dpi: Some(420),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = match parse_args()? {
        Some(args) => args,
        None => {
            println!("{USAGE}");
            return Ok(());
        }
    };

    let mut backoff = Duration::from_secs(1);
    loop {
        match run_connection(&args).await {
            Ok(()) => {
                backoff = Duration::from_secs(1);
                println!("disconnected; reconnecting in {}s", backoff.as_secs());
                tokio::time::sleep(backoff).await;
            }
            Err(err) => {
                let delay = backoff;
                println!(
                    "connection error: {err:#}; retrying in {}s",
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
                backoff = (backoff * 2).min(Duration::from_secs(4));
            }
        }
    }
}

async fn next_log_tick(tick: &mut Option<tokio::time::Interval>) {
    match tick {
        Some(tick) => {
            tick.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn run_connection(args: &Args) -> Result<()> {
    println!("connecting to {}", args.server);
    let (ws, _) = connect_async(&args.server)
        .await
        .with_context(|| format!("connect {}", args.server))?;
    let (mut sink, mut stream) = ws.split();

    let register = Frame::control(args.register_msg()).encode();
    sink.send(Message::Binary(register))
        .await
        .context("send Register")?;
    println!("registered {} ({})", args.id, args.name);

    let frame_period = Duration::from_micros(1_000_000 / u64::from(args.fps));
    let mut video_tick = interval(frame_period);
    video_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut telemetry_tick = interval(Duration::from_secs(args.telemetry_secs));
    telemetry_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut log_tick = (args.log_secs > 0).then(|| {
        let mut tick = interval(Duration::from_secs(args.log_secs));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tick
    });
    let mut log_index: u64 = 0;

    let mut frame_index: u64 = 0;
    loop {
        tokio::select! {
            _ = video_tick.tick() => {
                let keyframe = frame_index.is_multiple_of(u64::from(args.gop));
                let data = if keyframe {
                    vec![0x65, 0x88, 0x84]
                } else {
                    vec![0x41, 0x9a]
                };
                let pts_us = frame_index.saturating_mul(1_000_000) / u64::from(args.fps);
                let frame = Frame::video(data, pts_us, keyframe);
                sink.send(Message::Binary(frame.encode())).await.context("send video")?;
                frame_index += 1;
            }
            _ = telemetry_tick.tick() => {
                let frame = Frame::telemetry(
                    args.id.clone(),
                    Some(0.77),
                    Some(31.0),
                    Some(args.fps),
                );
                sink.send(Message::Binary(frame.encode())).await.context("send telemetry")?;
            }
            _ = next_log_tick(&mut log_tick) => {
                let line = format!(
                    "fake-device[{}] seq={} level=Info msg=\"synthetic log for viewer panel\"",
                    args.id, log_index
                );
                sink.send(Message::Binary(Frame::device_log(line).encode()))
                    .await
                    .context("send device log")?;
                log_index += 1;
            }
            message = stream.next() => {
                match message {
                    None => {
                        println!("server closed connection");
                        return Ok(());
                    }
                    Some(Err(err)) => return Err(err).context("websocket read"),
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Some(frame) = Frame::decode(&bytes) {
                            match frame.decode_control() {
                                Some(ControlMsg::Ping) => {
                                    let pong = Frame::control(ControlMsg::Pong).encode();
                                    sink.send(Message::Binary(pong)).await.context("send Pong")?;
                                }
                                Some(ControlMsg::Acquire { session_id }) => {
                                    println!("acquire session={session_id}");
                                }
                                Some(ControlMsg::Release { session_id }) => {
                                    println!("release session={session_id}");
                                }
                                _ => {}
                            }
                            match frame {
                                Frame::InputEvent(event) => println!(
                                    "input {:?} x={:.3} y={:.3} pointer={}",
                                    event.kind, event.x, event.y, event.pointer_id
                                ),
                                Frame::KeyEvent(key) => println!("key {key:?}"),
                                Frame::TextInput(text) => println!("text {text:?}"),
                                Frame::AppCommand {
                                    action,
                                    bundle_id,
                                } => println!("app {action:?} {bundle_id}"),
                                Frame::KeyframeReq => println!("keyframe request"),
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        match frame {
                            Some(frame) => println!(
                                "server closed connection ({} {})",
                                u16::from(frame.code),
                                frame.reason
                            ),
                            None => println!("server closed connection"),
                        }
                        return Ok(());
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        sink.send(Message::Pong(payload)).await.context("reply to Ping")?;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}
