//! Relay session: claim a pairing code, run the browser-side handshake, then
//! decrypt and drain the device stream until the deadline or session end.
//!
//! This is the Rust replacement for `scripts/remote-node-client.mjs`; the
//! handshake math comes from `device-farm-security` (the same primitives
//! `farm-wall` uses), so no JavaScript is needed for hardware validation.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;

use device_farm_protocol::Frame;
use device_farm_protocol::wan::{
    WAN_PROTOCOL_VERSION, WanControl, decode_wan_control, encode_wan_control, is_valid_scope,
};
use device_farm_security::{
    EncryptedChannel, EphemeralSecret, HandshakeTranscript, decode_hex_exact, derive_session_keys,
    device_id_from_public_key, hex_encode, random_bytes, transcript_hash, verify_proof,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::args::RunArgs;

/// The relay closes an unpaired client socket after 10 s; the viewer gives up
/// after 15 s (same budget as `farm-wall`).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Wait before the optional tap so the agent has activated the session.
const TAP_DELAY: Duration = Duration::from_millis(500);
/// Bounded queue between the network loop and the log printer: a full log
/// stream drops lines instead of stalling video.
pub const LOG_QUEUE: usize = 256;
/// Minimum spacing between printed log lines (rate limit).
const LOG_PRINT_INTERVAL: Duration = Duration::from_millis(20);

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// What a relay session was granted when its pairing code was claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    View,
    Control,
    Unknown(u8),
}

impl Scope {
    pub fn from_permissions(permissions: u8) -> Self {
        match permissions {
            device_farm_protocol::wan::SCOPE_CONTROL => Self::Control,
            device_farm_protocol::wan::SCOPE_VIEW => Self::View,
            other => Self::Unknown(other),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Control => "control",
            Self::Unknown(_) => "unknown",
        }
    }

    pub fn allows_input(self) -> bool {
        self == Self::Control
    }
}

/// One validated session request.
#[derive(Clone, PartialEq)]
pub struct SessionConfig {
    pub relay_url: String,
    pub device_id: String,
    pub canonical_code: String,
    pub code_hash: [u8; 32],
    pub seconds: u64,
    pub tap: Option<(f32, f32)>,
    pub dump_h264: Option<PathBuf>,
}

impl SessionConfig {
    pub fn from_args(args: &RunArgs) -> Self {
        Self {
            relay_url: args.relay.clone(),
            device_id: args.device_id.clone(),
            canonical_code: args.canonical_code.clone(),
            code_hash: args.code_hash,
            seconds: args.seconds,
            tap: args.tap,
            dump_h264: args.dump_h264.clone(),
        }
    }
}

// The one-time pairing code must never reach a log line.
impl fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionConfig")
            .field("relay_url", &self.relay_url)
            .field("device_id", &self.device_id)
            .field("code", &"<redacted>")
            .field("seconds", &self.seconds)
            .field("tap", &self.tap)
            .field("dump_h264", &self.dump_h264)
            .finish()
    }
}

/// Counters printed in the closing summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub video_nals: u64,
    pub logs: u64,
    pub telemetry: u64,
    pub control_frames: u64,
    /// Log lines dropped because the printer queue was full.
    pub dropped_log_lines: u64,
    /// Last `StreamInfo` resolution.
    pub stream: Option<(u32, u32)>,
}

/// Result of one session run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub reason: String,
    pub exit_code: u8,
    pub scope: Scope,
    pub stats: SessionStats,
}

impl SessionSummary {
    /// The one-line tail the PowerShell validation script greps for.
    pub fn line(&self) -> String {
        summary_line(&self.reason, &self.stats, self.scope)
    }
}

/// Formats `[reason] video_nals=N logs=M telemetry=K stream=WxH scope=...`.
pub fn summary_line(reason: &str, stats: &SessionStats, scope: Scope) -> String {
    let stream = stats
        .stream
        .map(|(width, height)| format!("{width}x{height}"))
        .unwrap_or_else(|| "none".to_string());
    format!(
        "[{reason}] video_nals={} logs={} telemetry={} stream={stream} scope={}",
        stats.video_nals,
        stats.logs,
        stats.telemetry,
        scope.as_str()
    )
}

/// How a session stopped.
enum End {
    Timeout,
    Closed,
    SessionEnded(String),
    Failed(String),
}

struct Handshake {
    ws: Ws,
    channel: EncryptedChannel,
    scope: Scope,
}

/// Runs one relay session to completion and prints the closing summary.
pub async fn run_session(config: SessionConfig) -> SessionSummary {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(config.seconds);
    let mut stats = SessionStats::default();
    let mut scope = Scope::Unknown(0);
    let handshake_deadline = deadline.min(tokio::time::Instant::now() + HANDSHAKE_TIMEOUT);

    let end = match tokio::time::timeout_at(handshake_deadline, handshake(&config)).await {
        Err(_) => End::Timeout,
        Ok(Err(end)) => end,
        Ok(Ok(handshake)) => {
            scope = handshake.scope;
            println!("handshake complete (scope={})", scope.as_str());
            stream(&config, handshake, deadline, &mut stats).await
        }
    };

    let (reason, exit_code) = match end {
        End::Timeout => ("timeout".to_string(), 0),
        End::Closed => ("closed".to_string(), 0),
        End::SessionEnded(reason) => (format!("session ended: {reason}"), 0),
        End::Failed(reason) => (reason, 1),
    };
    let summary = SessionSummary {
        reason,
        exit_code,
        scope,
        stats,
    };
    println!("\n{}", summary.line());
    summary
}

async fn send_control(ws: &mut Ws, message: &WanControl) -> Result<(), End> {
    let bytes =
        encode_wan_control(message).map_err(|err| End::Failed(format!("encode control: {err}")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| End::Failed("control message is not UTF-8".to_string()))?;
    ws.send(Message::Text(text))
        .await
        .map_err(|err| End::Failed(format!("send control: {err}")))
}

/// Next JSON control message, skipping binary payloads and keepalives.
async fn next_control(ws: &mut Ws) -> Result<WanControl, End> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Some(message) = decode_wan_control(text.as_bytes()) {
                    return Ok(message);
                }
            }
            Some(Ok(Message::Ping(_))) => {
                // tungstenite queues the pong; flush it without blocking the loop.
                let _ = ws.flush().await;
            }
            Some(Ok(Message::Close(_))) | None => return Err(End::Closed),
            Some(Err(err)) => return Err(End::Failed(format!("relay socket: {err}"))),
            Some(Ok(_)) => {}
        }
    }
}

async fn handshake(config: &SessionConfig) -> Result<Handshake, End> {
    let url = format!("{}/ws/client", config.relay_url.trim_end_matches('/'));
    let (mut ws, _) = tokio_tungstenite::connect_async_with_config(&url, None, true)
        .await
        .map_err(|err| End::Failed(format!("relay unreachable: {err}")))?;

    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: config.device_id.clone(),
            code_hash: hex_encode(&config.code_hash),
        },
    )
    .await?;

    let (session_id_hex, permissions, device_public_key_hex) = loop {
        match next_control(&mut ws).await? {
            WanControl::ClaimAccepted {
                session_id,
                device_id,
                permissions,
                device_public_key,
            } => {
                if device_id != config.device_id || !is_valid_scope(permissions) {
                    return Err(End::Failed("pairing failed".to_string()));
                }
                break (session_id, permissions, device_public_key);
            }
            WanControl::ClaimRejected { reason } => {
                return Err(End::Failed(format!("claim rejected: {reason}")));
            }
            WanControl::SessionEnd { reason, .. } => return Err(End::SessionEnded(reason)),
            WanControl::Error { reason } => {
                return Err(End::Failed(format!("relay error: {reason}")));
            }
            _ => {}
        }
    };

    let session_id = decode_hex_exact::<16>(&session_id_hex).ok_or_else(malformed_claim)?;
    let device_public_key =
        decode_hex_exact::<32>(&device_public_key_hex).ok_or_else(malformed_claim)?;
    if device_id_from_public_key(&device_public_key) != config.device_id {
        return Err(End::Failed(
            "device ID does not match the advertised public key".to_string(),
        ));
    }

    let ephemeral = EphemeralSecret::generate();
    let browser_public_key = ephemeral.public_key_bytes();
    let browser_nonce = random_bytes::<32>();
    send_control(
        &mut ws,
        &WanControl::BrowserHello {
            session_id: session_id_hex.clone(),
            ephemeral_public_key: hex_encode(&browser_public_key),
            nonce: hex_encode(&browser_nonce),
        },
    )
    .await?;

    let (agent_public_key, agent_nonce, received_proof) = loop {
        match next_control(&mut ws).await? {
            WanControl::AgentHello {
                session_id,
                ephemeral_public_key,
                nonce,
                proof,
            } => {
                if session_id != session_id_hex {
                    return Err(End::Failed("agent_hello session mismatch".to_string()));
                }
                let agent_public_key = decode_hex_exact::<65>(&ephemeral_public_key)
                    .ok_or_else(malformed_agent_hello)?;
                let agent_nonce =
                    decode_hex_exact::<32>(&nonce).ok_or_else(malformed_agent_hello)?;
                let proof = decode_hex_exact::<32>(&proof).ok_or_else(malformed_agent_hello)?;
                break (agent_public_key, agent_nonce, proof);
            }
            WanControl::SessionEnd { reason, .. } => return Err(End::SessionEnded(reason)),
            WanControl::Error { reason } => {
                return Err(End::Failed(format!("relay error: {reason}")));
            }
            _ => {}
        }
    };

    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id,
        device_id: config.device_id.clone(),
        permissions,
        device_public_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let shared = ephemeral
        .shared_secret(&agent_public_key)
        .map_err(|err| End::Failed(format!("handshake failed: {err}")))?;
    let keys = derive_session_keys(&shared, &config.canonical_code, &transcript)
        .map_err(|err| End::Failed(format!("handshake failed: {err}")))?;
    let hash = transcript_hash(&transcript);
    if !verify_proof(&keys.agent_proof(&hash), &received_proof) {
        return Err(End::Failed("agent proof mismatch".to_string()));
    }
    send_control(
        &mut ws,
        &WanControl::BrowserFinish {
            session_id: session_id_hex,
            proof: hex_encode(&keys.browser_proof(&hash)),
        },
    )
    .await?;

    Ok(Handshake {
        ws,
        channel: EncryptedChannel::new_browser(&keys),
        scope: Scope::from_permissions(permissions),
    })
}

fn malformed_claim() -> End {
    End::Failed("malformed claim_accepted".to_string())
}

fn malformed_agent_hello() -> End {
    End::Failed("malformed agent_hello".to_string())
}

async fn stream(
    config: &SessionConfig,
    handshake: Handshake,
    deadline: tokio::time::Instant,
    stats: &mut SessionStats,
) -> End {
    let Handshake {
        mut ws,
        mut channel,
        scope,
    } = handshake;

    let mut dump = match open_dump(config.dump_h264.as_ref()) {
        Ok(dump) => dump,
        Err(err) => return End::Failed(format!("cannot open --dump-h264: {err}")),
    };
    let (log_tx, log_rx) = mpsc::channel::<String>(LOG_QUEUE);
    let _printer = spawn_log_printer(log_rx);

    // The tap is one extra encrypted frame; view-only sessions skip it.
    let mut tap_at = if config.tap.is_some() && scope.allows_input() {
        Some(tokio::time::Instant::now() + TAP_DELAY)
    } else {
        None
    };
    if config.tap.is_some() && !scope.allows_input() {
        println!("tap skipped: view-only scope");
    }

    let end = loop {
        tokio::select! {
            message = ws.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    let plaintext = match channel.open(&bytes) {
                        Ok(plaintext) => plaintext,
                        Err(err) => break End::Failed(format!("decrypt failed: {err}")),
                    };
                    let Some(frame) = Frame::decode(&plaintext) else { continue };
                    if let Err(err) = handle_frame(frame, stats, &log_tx, dump.as_mut()) {
                        break End::Failed(err);
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Some(message) = decode_wan_control(text.as_bytes()) {
                        match message {
                            WanControl::SessionEnd { reason, .. } => {
                                break End::SessionEnded(reason);
                            }
                            WanControl::Error { reason } => {
                                break End::Failed(format!("relay error: {reason}"));
                            }
                            _ => {}
                        }
                    }
                }
                Some(Ok(Message::Ping(_))) => {
                    // tungstenite queues the pong; flush it without blocking the loop.
                    let _ = ws.flush().await;
                }
                Some(Ok(Message::Close(_))) | None => break End::Closed,
                Some(Err(err)) => break End::Failed(format!("relay socket: {err}")),
                Some(Ok(_)) => {}
            },
            _ = tokio::time::sleep_until(tap_at.unwrap_or(deadline)), if tap_at.is_some() => {
                tap_at = None;
                if let Some((x, y)) = config.tap {
                    match channel.seal(&Frame::tap(x, y).encode()) {
                        Ok(envelope) => {
                            if ws.send(Message::Binary(envelope)).await.is_err() {
                                break End::Failed("relay socket closed".to_string());
                            }
                            println!("tap sent {x},{y}");
                        }
                        Err(err) => break End::Failed(format!("seal failed: {err}")),
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => break End::Timeout,
        }
    };

    if let Some(dump) = dump.as_mut() {
        let _ = dump.flush();
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
    end
}

fn open_dump(path: Option<&PathBuf>) -> std::io::Result<Option<BufWriter<File>>> {
    match path {
        Some(path) => Ok(Some(BufWriter::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(path)?,
        ))),
        None => Ok(None),
    }
}

/// Prints log lines on its own thread, at most one per [`LOG_PRINT_INTERVAL`].
/// The bounded channel means a blocked terminal can never stall the video path.
fn spawn_log_printer(mut rx: mpsc::Receiver<String>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut last: Option<std::time::Instant> = None;
        let mut suppressed: u64 = 0;
        while let Some(line) = rx.blocking_recv() {
            let due = match last {
                None => true,
                Some(at) => at.elapsed() >= LOG_PRINT_INTERVAL,
            };
            if due {
                println!("log {line}");
                last = Some(std::time::Instant::now());
                if suppressed > 0 {
                    println!("... {suppressed} log line(s) suppressed");
                    suppressed = 0;
                }
            } else {
                suppressed += 1;
            }
        }
        if suppressed > 0 {
            println!("... {suppressed} log line(s) suppressed");
        }
    })
}

fn handle_frame(
    frame: Frame,
    stats: &mut SessionStats,
    log_tx: &mpsc::Sender<String>,
    dump: Option<&mut BufWriter<File>>,
) -> Result<(), String> {
    match frame {
        Frame::VideoNal(nal) => {
            stats.video_nals += 1;
            if let Some(writer) = dump {
                writer
                    .write_all(&[0, 0, 0, 1])
                    .and_then(|()| writer.write_all(&nal.data))
                    .map_err(|err| format!("dump write failed: {err}"))?;
            }
            if stats.video_nals <= 3 || stats.video_nals.is_multiple_of(30) {
                println!(
                    "video nal #{} key={} len={}",
                    stats.video_nals,
                    nal.is_keyframe,
                    nal.data.len()
                );
            }
        }
        Frame::DeviceLog(line) => {
            stats.logs += 1;
            if log_tx.try_send(line).is_err() {
                stats.dropped_log_lines += 1;
            }
        }
        Frame::TelemetryFrame(telemetry) => {
            stats.telemetry += 1;
            println!(
                "telemetry battery={} fps={}",
                opt_f32(telemetry.battery_level),
                opt_u32(telemetry.fps_streaming)
            );
        }
        Frame::StreamInfo(info) => {
            stats.stream = Some((info.screen_width, info.screen_height));
            println!(
                "stream {} {}x{} session={}",
                info.device_id,
                info.screen_width,
                info.screen_height,
                short_session(&info.session_id)
            );
        }
        Frame::ControlFrame(_) => stats.control_frames += 1,
        _ => {}
    }
    Ok(())
}

fn opt_f32(value: Option<f32>) -> String {
    value.map_or_else(|| "null".to_string(), |value| value.to_string())
}

fn opt_u32(value: Option<u32>) -> String {
    value.map_or_else(|| "null".to_string(), |value| value.to_string())
}

fn short_session(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_follows_permissions() {
        assert_eq!(Scope::from_permissions(1), Scope::View);
        assert_eq!(Scope::from_permissions(2), Scope::Control);
        assert_eq!(Scope::from_permissions(0), Scope::Unknown(0));
        assert_eq!(Scope::from_permissions(9), Scope::Unknown(9));
        assert!(!Scope::View.allows_input());
        assert!(Scope::Control.allows_input());
        assert!(!Scope::Unknown(9).allows_input());
        assert_eq!(Scope::Control.as_str(), "control");
        assert_eq!(Scope::View.as_str(), "view");
        assert_eq!(Scope::Unknown(9).as_str(), "unknown");
    }

    #[test]
    fn summary_matches_the_node_tail_shape() {
        let stats = SessionStats {
            video_nals: 12,
            logs: 3,
            telemetry: 2,
            stream: Some((1080, 2400)),
            ..SessionStats::default()
        };
        assert_eq!(
            summary_line("closed", &stats, Scope::Control),
            "[closed] video_nals=12 logs=3 telemetry=2 stream=1080x2400 scope=control"
        );
        assert_eq!(
            summary_line("timeout", &SessionStats::default(), Scope::View),
            "[timeout] video_nals=0 logs=0 telemetry=0 stream=none scope=view"
        );
    }

    #[test]
    fn optional_values_print_like_the_javascript_client() {
        assert_eq!(opt_f32(Some(0.5)), "0.5");
        assert_eq!(opt_f32(None), "null");
        assert_eq!(opt_u32(Some(30)), "30");
        assert_eq!(opt_u32(None), "null");
        assert_eq!(short_session("0011223344556677"), "00112233");
        assert_eq!(short_session("abc"), "abc");
    }
}
