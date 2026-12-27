//! Fake browser viewer for manual server demos: connects to `/ws/stream` or
//! `/ws/preview`, prints StreamInfo/NALs, optionally sends taps/keys/keyframe
//! requests, and can auto-exit after `--seconds`.
//!
//! ```text
//! cargo run -p farm-server --example fake-viewer -- --device demo --seconds 3 \
//!     --tap 0.25,0.75 --key Home --keyframe
//! ```

use std::{env, time::Duration};

use anyhow::{Context, Result, bail};
use device_farm_protocol::{
    Frame,
    types::{AppAction, ControlMsg, DevSettingAction, Key},
};
use farm_server::url::viewer_url;
use futures_util::{SinkExt, StreamExt};
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

const USAGE: &str = "\
fake-viewer [options]
  --server <ws-base>      farm server base URL (default ws://127.0.0.1:8080)
  --device <device-id>    device to view (default fake-device)
  --preview               use /ws/preview (read-only, multi-client)
  --tap <x>,<y>           send a normalized tap after StreamInfo (repeatable)
  --key <name>            Back|Home|Recents|VolumeUp|VolumeDown|Power|Menu|Search
                          (repeatable)
  --text <value>          send text input after StreamInfo (repeatable)
  --launch <bundle-id>    launch app after StreamInfo (repeatable)
  --terminate <bundle-id> terminate app after StreamInfo (repeatable)
  --dev <action>          developer settings: read|qa|reset|set:<key>=<value>
                          (repeatable; prints the agent's result)
  --keyframe              send a keyframe request after StreamInfo
  --seconds <secs>        exit after N seconds (default: until closed/Ctrl-C)
  -h, --help              show this help";

type WsSink = futures_util::stream::SplitSink<
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

struct Args {
    server: String,
    device: String,
    preview: bool,
    taps: Vec<(f32, f32)>,
    keys: Vec<Key>,
    texts: Vec<String>,
    apps: Vec<(device_farm_protocol::types::AppAction, String)>,
    dev: Vec<DevSettingAction>,
    keyframe: bool,
    seconds: Option<Duration>,
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        server: "ws://127.0.0.1:8080".to_string(),
        device: "fake-device".to_string(),
        preview: false,
        taps: Vec::new(),
        keys: Vec::new(),
        texts: Vec::new(),
        apps: Vec::new(),
        dev: Vec::new(),
        keyframe: false,
        seconds: None,
    };
    let mut iter = env::args().skip(1);
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--server" => args.server = next_value(&mut iter, "--server")?,
            "--device" => args.device = next_value(&mut iter, "--device")?,
            "--preview" => args.preview = true,
            "--tap" => {
                let raw = next_value(&mut iter, "--tap")?;
                let (x, y) = raw
                    .split_once(',')
                    .with_context(|| format!("--tap expects x,y (got `{raw}`)"))?;
                let x: f32 = x
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid tap x in `{raw}`"))?;
                let y: f32 = y
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid tap y in `{raw}`"))?;
                if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
                    bail!("--tap coordinates must be in 0..1 (got `{raw}`)");
                }
                args.taps.push((x, y));
            }
            "--key" => {
                let raw = next_value(&mut iter, "--key")?;
                args.keys.push(parse_key(&raw)?);
            }
            "--text" => {
                let raw = next_value(&mut iter, "--text")?;
                if raw.is_empty() {
                    bail!("--text must not be empty");
                }
                if raw.len() > device_farm_protocol::frame::MAX_TEXT_INPUT_BYTES {
                    bail!(
                        "--text is too long (max {} bytes)",
                        device_farm_protocol::frame::MAX_TEXT_INPUT_BYTES
                    );
                }
                args.texts.push(raw);
            }
            "--launch" => {
                let raw = next_value(&mut iter, "--launch")?;
                if !device_farm_protocol::frame::is_valid_bundle_id(&raw) {
                    bail!("invalid bundle id `{raw}`");
                }
                args.apps.push((AppAction::Launch, raw));
            }
            "--terminate" => {
                let raw = next_value(&mut iter, "--terminate")?;
                if !device_farm_protocol::frame::is_valid_bundle_id(&raw) {
                    bail!("invalid bundle id `{raw}`");
                }
                args.apps.push((AppAction::Terminate, raw));
            }
            "--dev" => {
                let raw = next_value(&mut iter, "--dev")?;
                args.dev.push(parse_dev_action(&raw)?);
            }
            "--keyframe" => args.keyframe = true,
            "--seconds" => {
                let raw = next_value(&mut iter, "--seconds")?;
                let seconds: f64 = raw
                    .parse()
                    .with_context(|| format!("invalid --seconds value `{raw}`"))?;
                if !seconds.is_finite() || seconds <= 0.0 {
                    bail!("--seconds must be a positive finite number");
                }
                let duration = Duration::try_from_secs_f64(seconds)
                    .map_err(|err| anyhow::anyhow!("invalid --seconds value `{raw}`: {err}"))?;
                args.seconds = Some(duration);
            }
            "-h" | "--help" => return Ok(None),
            other => bail!("unknown argument `{other}`\n\n{USAGE}"),
        }
    }
    if args.device.trim().is_empty() {
        bail!("--device must not be empty");
    }
    Ok(Some(args))
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next().with_context(|| format!("{flag} needs a value"))
}

fn parse_dev_action(raw: &str) -> Result<DevSettingAction> {
    Ok(match raw {
        "read" => DevSettingAction::Read,
        "qa" => DevSettingAction::QaPreset,
        "reset" => DevSettingAction::Reset,
        other => {
            let pair = other
                .strip_prefix("set:")
                .with_context(|| format!("unknown --dev action `{other}`"))?;
            let (key, value) = pair
                .split_once('=')
                .with_context(|| format!("--dev set expects set:<key>=<value>, got `{other}`"))?;
            DevSettingAction::Set {
                key: key.to_string(),
                value: value.to_string(),
            }
        }
    })
}

fn parse_key(raw: &str) -> Result<Key> {
    Ok(match raw {
        "Back" => Key::Back,
        "Home" => Key::Home,
        "Recents" => Key::Recents,
        "VolumeUp" => Key::VolumeUp,
        "VolumeDown" => Key::VolumeDown,
        "Power" => Key::Power,
        "Menu" => Key::Menu,
        "Search" => Key::Search,
        other => bail!(
            "unknown key `{other}` (expected Back, Home, Recents, VolumeUp, \
             VolumeDown, Power, Menu, Search)"
        ),
    })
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

    let url = viewer_url(&args.server, &args.device, args.preview);
    let deadline = match args.seconds {
        Some(seconds) => Some(
            Instant::now()
                .checked_add(seconds)
                .context("--seconds is too large")?,
        ),
        None => None,
    };
    println!("connecting to {url}");
    let connect = connect_async(&url);
    let (ws, _) = match deadline {
        Some(deadline) => timeout_at(deadline, connect)
            .await
            .map_err(|_| anyhow::anyhow!("timed out connecting to {url}"))?
            .with_context(|| format!("connect {url}"))?,
        None => connect.await.with_context(|| format!("connect {url}"))?,
    };
    let (mut sink, mut stream) = ws.split();
    let mut nals: u64 = 0;

    loop {
        tokio::select! {
            message = stream.next() => {
                match message {
                    None => {
                        println!("connection closed");
                        break;
                    }
                    Some(Err(err)) => return Err(err).context("websocket read"),
                    Some(Ok(Message::Binary(bytes))) => {
                        let Some(frame) = Frame::decode(&bytes) else {
                            continue;
                        };
                        match frame {
                            Frame::StreamInfo(info) => {
                                println!(
                                    "stream device={} session={} size={}x{}",
                                    info.device_id,
                                    info.session_id,
                                    info.screen_width,
                                    info.screen_height
                                );
                                send_actions(&args, &mut sink).await?;
                            }
                            Frame::VideoNal(nal) => {
                                nals += 1;
                                println!(
                                    "nal pts={} key={} len={}",
                                    nal.pts_us,
                                    nal.is_keyframe,
                                    nal.data.len()
                                );
                            }
                            Frame::TelemetryFrame(t) => println!(
                                "telemetry battery={:?} temp={:?}",
                                t.battery_level, t.temperature_celsius
                            ),
                            Frame::DeviceLog(line) => println!("log {line}"),
                            Frame::ControlFrame(_) => {
                                if let Some(ControlMsg::DevSettingResult {
                                    request_id,
                                    ok,
                                    message,
                                    values,
                                }) = frame.decode_control()
                                {
                                    println!("dev result #{request_id} ok={ok}: {message}");
                                    for value in values {
                                        println!(
                                            "  {} = {}",
                                            value.key,
                                            value.value.as_deref().unwrap_or("<unreadable>")
                                        );
                                    }
                                }
                            }
                            other => println!("frame tag=0x{:02x}", other.tag()),
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        match frame {
                            Some(frame) => {
                                let code = u16::from(frame.code);
                                if code == 1013 {
                                    println!("session ended: {}", frame.reason);
                                } else {
                                    println!("closed code={code} reason={}", frame.reason);
                                }
                            }
                            None => println!("connection closed"),
                        }
                        break;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        sink.send(Message::Pong(payload)).await.context("reply to Ping")?;
                    }
                    Some(Ok(_)) => {}
                }
            }
            _ = sleep_until_opt(deadline) => {
                println!("timeout reached");
                break;
            }
        }
    }
    println!("received {nals} NALs");
    Ok(())
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn send_actions(args: &Args, sink: &mut WsSink) -> Result<()> {
    if args.preview {
        if !args.taps.is_empty()
            || !args.keys.is_empty()
            || !args.texts.is_empty()
            || !args.apps.is_empty()
            || !args.dev.is_empty()
            || args.keyframe
        {
            println!("preview mode: ignoring input/key/text/app/dev/keyframe actions");
        }
        return Ok(());
    }
    for &(x, y) in &args.taps {
        let frame = Frame::tap(x, y);
        sink.send(Message::Binary(frame.encode()))
            .await
            .context("send tap")?;
        println!("-> tap {x:.3},{y:.3}");
    }
    for &key in &args.keys {
        let frame = Frame::key(key);
        sink.send(Message::Binary(frame.encode()))
            .await
            .context("send key")?;
        println!("-> key {key:?}");
    }
    for text in &args.texts {
        let frame = Frame::text_input(text.clone());
        sink.send(Message::Binary(frame.encode()))
            .await
            .context("send text")?;
        println!("-> text {text:?}");
    }
    for (action, bundle_id) in &args.apps {
        let frame = match action {
            AppAction::Launch => Frame::app_launch(bundle_id.clone()),
            AppAction::Terminate => Frame::app_terminate(bundle_id.clone()),
        };
        sink.send(Message::Binary(frame.encode()))
            .await
            .context("send app command")?;
        println!("-> app {action:?} {bundle_id}");
    }
    for (index, action) in args.dev.iter().enumerate() {
        let msg = ControlMsg::DevSettingRequest {
            request_id: index as u64 + 1,
            action: action.clone(),
        };
        sink.send(Message::Binary(Frame::control(msg).encode()))
            .await
            .context("send dev setting request")?;
        println!("-> dev {action:?}");
    }
    if args.keyframe {
        sink.send(Message::Binary(Frame::keyframe_req().encode()))
            .await
            .context("send keyframe request")?;
        println!("-> keyframe request");
    }
    Ok(())
}
