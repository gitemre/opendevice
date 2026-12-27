//! Reconnecting WebSocket client (device → farm server).
//!
//! One `connect_once` covers a single socket: register, relay video from the
//! encoder channel, answer pings with pongs, send telemetry, surface control
//! messages. `FarmClient::run` wraps it with exponential backoff.

use anyhow::{Context, Result};
use device_farm_protocol::{
    Frame,
    frame::VideoNal,
    types::{ControlMsg, DevSettingAction, InputEvent, Key},
};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval_at},
};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

use crate::{config::AgentConfig, logs::sanitize_log_line, telemetry::TelemetryState};

/// Events surfaced to the Android/host layer.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    Connected,
    Disconnected {
        error: String,
    },
    Acquire {
        session_id: String,
    },
    Release {
        session_id: String,
    },
    KeyframeRequested,
    Input(InputEvent),
    Key(Key),
    Text(String),
    AppCommand {
        action: device_farm_protocol::types::AppAction,
        bundle_id: String,
    },
    /// Viewer asked for a whitelisted developer setting (read/set/preset/reset).
    DevSettingRequest {
        request_id: u64,
        action: DevSettingAction,
    },
}

/// Stateless handle: all state lives in the run loop.
pub struct FarmClient;

impl FarmClient {
    /// Connect forever, reconnecting with exponential backoff (initial → max).
    pub async fn run(
        config: AgentConfig,
        video_rx: mpsc::Receiver<VideoNal>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) {
        Self::run_with_telemetry(config, video_rx, event_tx, TelemetryState::new()).await;
    }

    /// Like [`Self::run`] but sends the latest measured telemetry from `telemetry`
    /// (falling back to synthetic values until a measurement arrives).
    pub async fn run_with_telemetry(
        config: AgentConfig,
        video_rx: mpsc::Receiver<VideoNal>,
        event_tx: mpsc::Sender<AgentEvent>,
        telemetry: TelemetryState,
    ) {
        Self::run_with_telemetry_and_logs(config, video_rx, event_tx, telemetry, None).await;
    }

    /// Like [`Self::run_with_telemetry`] plus an optional stream of device log
    /// lines (already rate-limited by the source; sanitized and bounded here).
    pub async fn run_with_telemetry_and_logs(
        config: AgentConfig,
        video_rx: mpsc::Receiver<VideoNal>,
        event_tx: mpsc::Sender<AgentEvent>,
        telemetry: TelemetryState,
        log_rx: Option<mpsc::Receiver<String>>,
    ) {
        Self::run_with_outbox(config, video_rx, event_tx, telemetry, log_rx, None).await;
    }

    /// Full run loop: like [`Self::run_with_telemetry_and_logs`] plus an
    /// optional outbox of agent-originated frames (for example developer
    /// setting results) that are written to the server socket.
    pub async fn run_with_outbox(
        config: AgentConfig,
        mut video_rx: mpsc::Receiver<VideoNal>,
        event_tx: mpsc::Sender<AgentEvent>,
        telemetry: TelemetryState,
        mut log_rx: Option<mpsc::Receiver<String>>,
        mut outbox_rx: Option<mpsc::Receiver<Frame>>,
    ) {
        let mut backoff = config.reconnect_initial;
        loop {
            match connect_once(
                &config,
                &mut video_rx,
                &event_tx,
                &telemetry,
                &mut log_rx,
                &mut outbox_rx,
            )
            .await
            {
                Ok(()) => backoff = config.reconnect_initial,
                Err(err) => {
                    tracing::warn!(%err, "farm connection failed");
                    let _ = event_tx
                        .send(AgentEvent::Disconnected {
                            error: err.to_string(),
                        })
                        .await;
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(config.reconnect_max);
        }
    }
}

/// Wait for the next log line; hang forever once the channel is closed/absent
/// so the select branch is effectively disabled without busy-looping.
async fn next_log_line(log_rx: &mut Option<mpsc::Receiver<String>>) -> Option<String> {
    match log_rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Wait for the next agent-originated frame; like [`next_log_line`], a closed
/// or absent outbox disables the branch instead of spinning.
async fn next_outbox_frame(outbox_rx: &mut Option<mpsc::Receiver<Frame>>) -> Option<Frame> {
    match outbox_rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// One connection lifetime. Returns when the server closes or the socket dies.
async fn connect_once(
    config: &AgentConfig,
    video_rx: &mut mpsc::Receiver<VideoNal>,
    event_tx: &mpsc::Sender<AgentEvent>,
    telemetry: &TelemetryState,
    log_rx: &mut Option<mpsc::Receiver<String>>,
    outbox_rx: &mut Option<mpsc::Receiver<Frame>>,
) -> Result<()> {
    crate::tls::ensure_crypto_provider();
    let (ws, _) = connect_async_with_config(&config.server_url, None, true)
        .await
        .with_context(|| format!("connect {}", config.server_url))?;
    let (mut sink, mut stream) = ws.split();

    let register = Frame::control(config.register_msg()).encode();
    sink.send(Message::Binary(register)).await?;
    let _ = event_tx.send(AgentEvent::Connected).await;

    // Wait one interval before the first telemetry frame so the device layer
    // can publish real battery/temperature before the connection's first tick.
    let mut telemetry_tick = interval_at(
        tokio::time::Instant::now() + config.telemetry_interval,
        config.telemetry_interval,
    );
    telemetry_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        let Some(frame) = Frame::decode(&bytes) else { continue };
                        match frame.decode_control() {
                            Some(ControlMsg::Ping) => {
                                let pong = Frame::control(ControlMsg::Pong).encode();
                                sink.send(Message::Binary(pong)).await?;
                            }
                            Some(ControlMsg::Acquire { session_id }) => {
                                let _ = event_tx.send(AgentEvent::Acquire { session_id }).await;
                            }
                            Some(ControlMsg::Release { session_id }) => {
                                let _ = event_tx.send(AgentEvent::Release { session_id }).await;
                            }
                            Some(ControlMsg::DevSettingRequest { request_id, action }) => {
                                let _ = event_tx
                                    .send(AgentEvent::DevSettingRequest { request_id, action })
                                    .await;
                            }
                            _ => {}
                        }
                        match frame {
                            Frame::KeyframeReq => {
                                let _ = event_tx.send(AgentEvent::KeyframeRequested).await;
                            }
                            Frame::InputEvent(event) => {
                                let _ = event_tx.send(AgentEvent::Input(event)).await;
                            }
                            Frame::KeyEvent(key) => {
                                let _ = event_tx.send(AgentEvent::Key(key)).await;
                            }
                            Frame::TextInput(text) => {
                                let _ = event_tx.send(AgentEvent::Text(text)).await;
                            }
                            Frame::AppCommand {
                                action,
                                bundle_id,
                            } => {
                                let _ = event_tx
                                    .send(AgentEvent::AppCommand { action, bundle_id })
                                    .await;
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        sink.send(Message::Pong(payload)).await?;
                    }
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    Some(Err(err)) => return Err(err.into()),
                    _ => {}
                }
            }
            Some(video) = video_rx.recv() => {
                let frame = Frame::video(video.data, video.pts_us, video.is_keyframe);
                sink.send(Message::Binary(frame.encode())).await?;
            }
            line = next_log_line(log_rx) => {
                match line {
                    Some(raw) => {
                        if let Some(line) = sanitize_log_line(&raw) {
                            sink.send(Message::Binary(Frame::device_log(line).encode())).await?;
                        }
                    }
                    None => {
                        *log_rx = None;
                        tracing::debug!("device log source closed");
                    }
                }
            }
            frame = next_outbox_frame(outbox_rx) => {
                match frame {
                    Some(frame) => sink.send(Message::Binary(frame.encode())).await?,
                    None => {
                        *outbox_rx = None;
                        tracing::debug!("agent outbox closed");
                    }
                }
            }
            _ = telemetry_tick.tick() => {
                let frame = telemetry.frame(config);
                sink.send(Message::Binary(frame.encode())).await?;
            }
        }
    }
}
