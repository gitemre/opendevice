//! Device-agent WebSocket endpoint: `GET /ws/devices` (D2).
//!
//! The agent connects and sends `ControlFrame(Register{device_id, name,
//! platform})` as its **first** frame. The server then:
//! - upserts a `DeviceEntry` (status `Idle`; missing screen metadata falls back
//!   to 1080x2400),
//! - spawns a control-write task that owns the WS sender half and drains
//!   `ServerCmd`s (Acquire/Release/Ping) onto the wire (R11),
//! - runs the read loop: `VideoNal` → `VideoState::publish` (GOP cache +
//!   fanout), `TelemetryFrame` → registry update + `last_seen`,
//!   `Ping` → `Pong` reply.
//!
//! Dedup (R2): re-registering the same `device_id` replaces the stale entry and
//! sends `Shutdown` to the old control writer. The server is authoritative for
//! `device_id`.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    extract::{
        ConnectInfo, Extension, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use device_farm_protocol::{
    Frame,
    types::{ControlMsg, DeviceInfo, DeviceStatus, Platform},
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::sync::mpsc;

use crate::state::{
    CONTROL_CHANNEL_CAPACITY, DEFAULT_SCREEN_HEIGHT, DEFAULT_SCREEN_WIDTH, DeviceEntry, Hub,
    ServerCmd, now_millis,
};
use crate::video::StreamMetrics;

/// Maximum inbound WebSocket message/frame size accepted from a device agent
/// (8 MiB — accommodates high-resolution IDR/IRAP access units while bounding RAM).
const MAX_DEVICE_WS_BYTES: usize = 8 * 1024 * 1024;

/// Write half of an accepted device socket.
type WsSender = SplitSink<WebSocket, Message>;
/// Read half of an accepted device socket.
type WsReceiver = SplitStream<WebSocket>;

/// Device endpoint router, merged next to the REST router in [`crate::router`].
pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/ws/devices", get(device_handler))
        .with_state(hub)
}

/// `GET /ws/devices` — upgrade to WebSocket and hand off to the device task.
///
/// Rejects browser `Origin` headers (agents are native processes) and rejects
/// non-loopback peers unless `FARM_AUTH_TOKEN` or `FARM_ALLOW_REMOTE_AGENTS=1`
/// is enabled.
async fn device_handler(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ws: WebSocketUpgrade,
) -> Response {
    if !crate::is_ws_origin_allowed(&headers, false) {
        return (
            StatusCode::FORBIDDEN,
            "browser origins cannot register devices on /ws/devices",
        )
            .into_response();
    }
    if matches!(
        connect_info,
        Some(Extension(ConnectInfo(addr))) if !addr.ip().is_loopback()
    ) && !hub.allow_remote_agents()
    {
        return (
            StatusCode::FORBIDDEN,
            "remote device agents require FARM_AUTH_TOKEN or FARM_ALLOW_REMOTE_AGENTS=1",
        )
            .into_response();
    }
    ws.max_message_size(MAX_DEVICE_WS_BYTES)
        .max_frame_size(MAX_DEVICE_WS_BYTES)
        .on_upgrade(move |socket| handle_device_socket(socket, hub))
        .into_response()
}

/// Owns one device connection end to end: handshake, read loop, teardown.
async fn handle_device_socket(socket: WebSocket, hub: Arc<Hub>) {
    let (mut sender, mut receiver) = socket.split();

    // The first frame must be a control-frame Register; anything else closes.
    let register = match tokio::time::timeout(
        hub.device_handshake_timeout(),
        wait_for_register(&mut receiver),
    )
    .await
    {
        Ok(Some(msg)) => msg,
        Ok(None) => {
            tracing::warn!("device connection closed before sending Register");
            return;
        }
        Err(_) => {
            tracing::warn!("device handshake timed out before Register");
            let _ = sender.send(Message::Close(None)).await;
            return;
        }
    };

    let ControlMsg::Register {
        device_id,
        name,
        platform,
        model,
        os_version,
        serial,
        screen_width,
        screen_height,
        density_dpi,
    } = register
    else {
        tracing::warn!("handshake control message was not a Register");
        return;
    };

    // Split the socket: the write task owns the sender half, this task keeps
    // the receiver half (R11).
    let (control_tx, control_rx) = mpsc::channel::<ServerCmd>(CONTROL_CHANNEL_CAPACITY);
    tokio::spawn(control_write_task(control_rx, sender));

    let entry = DeviceEntry::with_control(
        build_device_info(RegisterMeta {
            device_id: device_id.clone(),
            name,
            platform,
            model,
            os_version,
            serial,
            screen_width,
            screen_height,
            density_dpi,
        }),
        control_tx.clone(),
    );
    let conn_id = entry.conn_id;
    let video = entry.video.clone();

    if let Some(stale) = hub.register_device(entry) {
        tracing::warn!(
            device_id = %device_id,
            stale_name = %stale.name,
            "device re-registered; replacing stale entry",
        );
    }

    // Read loop.
    let mut metrics = StreamMetrics::default();
    while let Some(msg) = receiver.next().await {
        let msg = match msg {
            Ok(msg) => {
                // Any traffic (video, telemetry, pong) proves liveness (A5).
                hub.touch_device(&device_id, conn_id);
                msg
            }
            Err(err) => {
                tracing::debug!(device_id = %device_id, %err, "device socket read error");
                break;
            }
        };
        match msg {
            Message::Binary(bytes) => {
                let frame = match Frame::decode(&bytes) {
                    Some(frame) => frame,
                    None => {
                        tracing::debug!(
                            device_id = %device_id,
                            len = bytes.len(),
                            "undecodable frame"
                        );
                        continue;
                    }
                };
                match frame {
                    Frame::VideoNal(nal) => {
                        if let Some(report) = metrics.observe(&nal) {
                            tracing::debug!(
                                device_id = %device_id,
                                frames = report.frames,
                                keyframes = report.keyframes,
                                max_nal_bytes = report.max_nal_bytes,
                                avg_nal_bytes = report.avg_nal_bytes,
                                idr_interval_ms = report.idr_interval_ms,
                                "video stream metrics"
                            );
                        }
                        // Update the GOP cache and fan out atomically (A4).
                        let mut state = video.lock().unwrap_or_else(|error| error.into_inner());
                        state.publish(Frame::VideoNal(nal));
                    }
                    Frame::TelemetryFrame(payload) => {
                        hub.apply_telemetry(&payload, conn_id);
                    }
                    Frame::DeviceLog(line) => {
                        hub.append_log(&device_id, conn_id, line);
                    }
                    Frame::ControlFrame(_) => {
                        match frame.decode_control() {
                            Some(ControlMsg::Ping) => {
                                let _ = control_tx.try_send(ServerCmd::Control(ControlMsg::Pong));
                            }
                            Some(ControlMsg::PreparingDisplay) => {
                                video
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .publish(Frame::control(ControlMsg::PreparingDisplay));
                            }
                            Some(ControlMsg::CaptureUnavailable { message }) => {
                                let mut state =
                                    video.lock().unwrap_or_else(|error| error.into_inner());
                                state.publish(Frame::control(ControlMsg::CaptureUnavailable {
                                    message: message.chars().take(320).collect(),
                                }));
                            }
                            Some(result @ ControlMsg::DevSettingResult { .. }) => {
                                // Agent answers travel back to the controlling
                                // viewer through the per-device results fanout.
                                hub.publish_dev_result(&device_id, conn_id, result);
                            }
                            Some(hint @ ControlMsg::EncoderHint { .. }) => {
                                // ABR hints are advisory telemetry for the
                                // viewer; a slow viewer must never block the
                                // device read loop, so the fanout is bounded
                                // and a full channel simply drops this hint.
                                hub.publish_dev_result(&device_id, conn_id, hint);
                            }
                            Some(ControlMsg::InstallAppResult {
                                request_id,
                                ok,
                                message,
                            }) => {
                                hub.complete_install(request_id, ok, message);
                            }
                            _ => {}
                        }
                    }
                    Frame::StreamInfo(info)
                        if hub.apply_stream_info(&device_id, conn_id, &info) =>
                    {
                        let mut state = video.lock().unwrap_or_else(|error| error.into_inner());
                        state.publish(Frame::StreamInfo(info));
                    }
                    // KeyframeReq/InputEvent never originate from a device agent.
                    _ => {}
                }
            }
            Message::Text(text) => {
                // Control-plane JSON sent as a text frame.
                if let Ok(ControlMsg::Ping) = serde_json::from_str::<ControlMsg>(&text) {
                    let _ = control_tx.try_send(ServerCmd::Control(ControlMsg::Pong));
                }
            }
            Message::Ping(_) => {
                let _ = control_tx.try_send(ServerCmd::Control(ControlMsg::Pong));
            }
            Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    // Teardown: keep the entry listed, refresh last_seen (the A5 reaper will
    // eventually flag it Offline). Only act if this connection is still current
    // (a newer Register may have replaced it — R2).
    if hub.mark_disconnected(&device_id, conn_id) {
        tracing::info!(device_id = %device_id, "device disconnected");
    }
    // Stop the control writer and release its socket half even if this
    // connection was already replaced (no task/fd leak).
    let _ = control_tx.try_send(ServerCmd::Shutdown);
}

/// Read frames until the first decodes to `ControlMsg::Register`; returns it,
/// or `None` if the socket closed first.
async fn wait_for_register(receiver: &mut WsReceiver) -> Option<ControlMsg> {
    while let Some(msg) = receiver.next().await {
        let msg = match msg {
            Ok(msg) => msg,
            Err(err) => {
                tracing::debug!(%err, "device socket read error during handshake");
                return None;
            }
        };
        match msg {
            Message::Binary(bytes) => {
                match Frame::decode(&bytes).and_then(|f| f.decode_control()) {
                    Some(reg @ ControlMsg::Register { .. }) => return Some(reg),
                    _ => tracing::debug!("non-register frame during handshake"),
                }
            }
            Message::Text(text) => {
                if let Ok(reg @ ControlMsg::Register { .. }) =
                    serde_json::from_str::<ControlMsg>(&text)
                {
                    return Some(reg);
                }
            }
            _ => {}
        }
    }
    None
}

/// Drain `ServerCmd`s and write encoded frames to the device socket.
///
/// Exits when the command channel closes (entry replaced/removed) or the
/// socket write fails (device gone).
async fn control_write_task(mut rx: mpsc::Receiver<ServerCmd>, mut sender: WsSender) {
    while let Some(cmd) = rx.recv().await {
        let frame = match cmd {
            ServerCmd::Control(msg) => Frame::control(msg),
            ServerCmd::Raw(frame) => frame,
            ServerCmd::Shutdown => {
                let _ = sender.send(Message::Close(None)).await;
                break;
            }
        };
        let bytes = frame.encode();
        if sender.send(Message::binary(bytes)).await.is_err() {
            break;
        }
    }
}

/// Register fields that feed `DeviceInfo` (all optional ones use D5 defaults).
struct RegisterMeta {
    device_id: String,
    name: String,
    platform: Platform,
    model: Option<String>,
    os_version: Option<String>,
    serial: Option<String>,
    screen_width: Option<u32>,
    screen_height: Option<u32>,
    density_dpi: Option<u16>,
}

/// Build registry metadata for a freshly registered device.
///
/// Missing screen metadata falls back to 1080x2400 (D5) so old agents keep
/// working; `serial` defaults to "unknown".
fn build_device_info(meta: RegisterMeta) -> DeviceInfo {
    let now = now_millis();
    DeviceInfo {
        id: meta.device_id,
        name: meta.name,
        platform: meta.platform,
        model: meta.model,
        os_version: meta.os_version,
        serial: meta.serial.unwrap_or_else(|| "unknown".to_string()),
        status: DeviceStatus::Idle,
        screen_width: meta.screen_width.unwrap_or(DEFAULT_SCREEN_WIDTH),
        screen_height: meta.screen_height.unwrap_or(DEFAULT_SCREEN_HEIGHT),
        density_dpi: meta.density_dpi,
        battery_level: None,
        temperature_celsius: None,
        connected_at: now,
        last_seen: now,
    }
}
