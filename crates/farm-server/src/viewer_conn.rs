//! Viewer WebSocket endpoint: `GET /ws/stream?device_id=<id>` (D2/D3).
//!
//! Opening a stream attaches a viewer session to an online device, sends
//! `StreamInfo` as the first frame, then forwards the device's video fanout.
//! Multiple viewers may attach to the same device concurrently and relay input
//! frames verbatim to the device control channel. The agent receives
//! `ControlMsg::Acquire` when the first viewer joins and `ControlMsg::Release`
//! only when the last viewer disconnects.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{
        Query, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use device_farm_protocol::{
    Frame,
    types::{ControlMsg, StreamInfo},
};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use crate::{
    state::{Hub, ServerCmd, SessionLease},
    video::is_annexb_au,
};

/// Write half of an accepted viewer socket.
type WsSender = SplitSink<WebSocket, Message>;

/// Minimum spacing between viewer media-stats frames. The viewer sends one
/// every 500 ms; anything faster is spam and is dropped before it reaches the
/// device agent.
const VIEWER_STATS_MIN_INTERVAL: Duration = Duration::from_millis(100);
/// Upper bound for the JSON body of a viewer stats control frame.
const MAX_VIEWER_STATS_BYTES: usize = 512;
/// Maximum inbound WebSocket message/frame size accepted from a viewer (64 KiB).
const MAX_VIEWER_WS_BYTES: usize = 64 * 1024;

/// Viewer endpoint router, merged next to the REST/device routers.
pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/ws/stream", get(stream_handler))
        .route("/ws/preview", get(preview_handler))
        .with_state(hub)
}

#[derive(Debug, serde::Deserialize)]
struct StreamQuery {
    device_id: String,
}

#[derive(Debug, serde::Deserialize)]
struct PreviewQuery {
    device_id: String,
    logs: Option<String>,
}

/// `logs` query value: only `0` opts out; `1` and absent keep logs. Anything
/// else is treated as the default (logs on) with a debug log.
fn preview_logs_enabled(logs: Option<&str>) -> bool {
    match logs {
        Some("0") => false,
        Some("1") | None => true,
        Some(_) => {
            tracing::debug!("invalid preview logs parameter; defaulting to logs on");
            true
        }
    }
}

/// `GET /ws/stream?device_id=X` — upgrade and hand off to the viewer task.
async fn stream_handler(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(query): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !crate::is_ws_origin_allowed(&headers, true) {
        return (StatusCode::FORBIDDEN, "cross-origin WebSocket rejected").into_response();
    }
    ws.max_message_size(MAX_VIEWER_WS_BYTES)
        .max_frame_size(MAX_VIEWER_WS_BYTES)
        .on_upgrade(move |socket| handle_viewer_socket(socket, hub, query.device_id))
        .into_response()
}

/// `GET /ws/preview?device_id=X&logs=0` — read-only, no session/control.
async fn preview_handler(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(query): Query<PreviewQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !crate::is_ws_origin_allowed(&headers, true) {
        return (StatusCode::FORBIDDEN, "cross-origin WebSocket rejected").into_response();
    }
    let logs = preview_logs_enabled(query.logs.as_deref());
    ws.max_message_size(MAX_VIEWER_WS_BYTES)
        .max_frame_size(MAX_VIEWER_WS_BYTES)
        .on_upgrade(move |socket| handle_preview_socket(socket, hub, query.device_id, logs))
        .into_response()
}

/// Read-only wall preview. Multiple previews may watch the same device.
async fn handle_preview_socket(socket: WebSocket, hub: Arc<Hub>, device_id: String, logs: bool) {
    let (mut sender, mut receiver) = socket.split();

    let Some(lease) = hub.preview_lease(&device_id) else {
        reject(&mut sender, "unknown device").await;
        return;
    };
    if !lease.cached_video.iter().any(is_keyframe_frame) {
        let _ = lease
            .control_tx
            .try_send(ServerCmd::Raw(Frame::KeyframeReq));
    }
    let (close_tx, close_rx) = watch::channel(());
    let info = StreamInfo {
        device_id: device_id.clone(),
        session_id: "preview".to_string(),
        screen_width: lease.device.screen_width,
        screen_height: lease.device.screen_height,
        codec: lease.codec,
    };
    let mut write_task = tokio::spawn(viewer_write_task(
        sender,
        lease.video_rx,
        lease.log_rx,
        info,
        close_rx,
        lease.cached_logs,
        lease.cached_video,
        logs,
        None,
        lease.control_tx,
    ));

    let idle = hub.viewer_idle_timeout();
    // The select polls the JoinHandle: once it completes here it must not be
    // polled again (a second poll panics with "JoinHandle polled after
    // completion"), so the timeout below only runs when it is still pending.
    let mut write_done = false;
    loop {
        tokio::select! {
            _ = &mut write_task => {
                write_done = true;
                break;
            }
            message = tokio::time::timeout(idle, receiver.next()) => {
                match message {
                    Err(_) | Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => break,
                    Ok(Some(Ok(_))) => {}
                }
            }
        }
    }

    // Ask the writer to flush a 1013 close frame before waiting.
    let _ = close_tx.send(());
    if !write_done
        && tokio::time::timeout(Duration::from_secs(1), &mut write_task)
            .await
            .is_err()
    {
        write_task.abort();
    }
    tracing::debug!(device_id = %device_id, "preview disconnected");
}

/// Owns one viewer connection: attach, stream, relay input, release.
async fn handle_viewer_socket(socket: WebSocket, hub: Arc<Hub>, device_id: String) {
    let (mut sender, mut receiver) = socket.split();

    // Attach to any online device (`Idle` or `Busy`). Multiple viewers share
    // the stream and control channel concurrently; the lease binds input and
    // teardown to this exact device connection.
    let session_id = Uuid::new_v4().to_string();
    let Some(lease) = hub.acquire_session(&device_id, session_id, None) else {
        reject(&mut sender, "device offline").await;
        return;
    };
    let SessionLease {
        session,
        device,
        codec,
        conn_id,
        control_tx,
        first_viewer,
        cached_video,
        video_rx,
        cached_logs,
        log_rx,
        dev_rx,
    } = lease;

    // External teardown (reaper/reconnect) must close the viewer instead of
    // leaving it waiting on a fanout nobody feeds anymore.
    let Some(close_rx) = hub.session_close_receiver(&session.id) else {
        hub.release_session(&session.id);
        reject(&mut sender, "session lost").await;
        return;
    };
    let mut read_close = close_rx.clone();

    if first_viewer {
        if control_tx
            .try_send(ServerCmd::Control(ControlMsg::Acquire {
                session_id: session.id.clone(),
            }))
            .is_err()
        {
            hub.release_session(&session.id);
            reject(&mut sender, "device gone").await;
            return;
        }
    } else if !cached_video.iter().any(is_keyframe_frame) {
        let _ = control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
    }

    // Connecting a viewer never starts a recording. Only the wall's Record button captures video.
    let info = StreamInfo {
        device_id: device_id.clone(),
        session_id: session.id.clone(),
        screen_width: device.screen_width,
        screen_height: device.screen_height,
        codec,
    };

    let mut write_task = tokio::spawn(viewer_write_task(
        sender,
        video_rx,
        log_rx,
        info,
        close_rx,
        cached_logs,
        cached_video,
        true,
        Some(dev_rx),
        control_tx.clone(),
    ));
    let idle_timeout = hub.viewer_idle_timeout();
    let mut last_viewer_stats: Option<Instant> = None;
    // The select polls the JoinHandle: once it completes here it must not be
    // polled again (a second poll panics with "JoinHandle polled after
    // completion"), so the teardown timeout below only runs while pending.
    let mut write_done = false;

    // Relay viewer → device frames until the viewer goes away, the writer
    // dies, or the session is torn down externally.
    loop {
        tokio::select! {
            _ = read_close.changed() => break,
            _ = &mut write_task => {
                write_done = true;
                break;
            }
            message = tokio::time::timeout(idle_timeout, receiver.next()) => {
                let msg = match message {
                    Err(_) => {
                        tracing::info!(
                            device_id = %device_id,
                            conn_id = %conn_id,
                            "viewer idle timeout"
                        );
                        break;
                    }
                    Ok(None) => break,
                    Ok(Some(msg)) => msg,
                };
                match msg {
                    Ok(Message::Binary(bytes)) => {
                        hub.touch_session(&session.id);
                        let Some(frame) = Frame::decode(&bytes) else {
                            tracing::debug!(
                                device_id = %device_id,
                                len = bytes.len(),
                                "undecodable viewer frame"
                            );
                            continue;
                        };
                        // Only the dev-setting request and media stats may
                        // cross this boundary: a viewer must never spoof
                        // Acquire/Release/Ping or any other control message.
                        let control = frame.decode_control();
                        let is_dev_request =
                            matches!(control, Some(ControlMsg::DevSettingRequest { .. }));
                        let is_viewer_stats =
                            matches!(control, Some(ControlMsg::ViewerStats { .. }));
                        if is_viewer_stats {
                            let too_large = matches!(
                                &frame,
                                Frame::ControlFrame(c) if c.json.len() > MAX_VIEWER_STATS_BYTES
                            );
                            let now = Instant::now();
                            let too_soon = last_viewer_stats.is_some_and(|last| {
                                now.duration_since(last) < VIEWER_STATS_MIN_INTERVAL
                            });
                            if too_large || too_soon {
                                continue;
                            }
                            last_viewer_stats = Some(now);
                        }
                        if is_dev_request
                            || is_viewer_stats
                            || matches!(
                                &frame,
                                Frame::InputEvent(_)
                                    | Frame::KeyEvent(_)
                                    | Frame::TextInput(_)
                                    | Frame::AppCommand { .. }
                                    | Frame::KeyframeReq
                            )
                        {
                            let _ = control_tx.try_send(ServerCmd::Raw(frame));
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => hub.touch_session(&session.id),
                    Err(err) => {
                        tracing::debug!(device_id = %device_id, %err, "viewer socket read error");
                        break;
                    }
                }
            }
        }
    }

    // Releasing fires the writer's close signal so it can flush a 1013 close
    // frame. Only tell the agent to release when this handler dropped the last
    // active viewer on the device.
    if let Some(released) = hub.release_session_with_status(&session.id)
        && let Some(agent_session_id) = released.final_agent_session_id
    {
        let _ = control_tx.try_send(ServerCmd::Control(ControlMsg::Release {
            session_id: agent_session_id,
        }));
    }
    if !write_done
        && tokio::time::timeout(Duration::from_secs(1), &mut write_task)
            .await
            .is_err()
    {
        write_task.abort();
    }
    tracing::info!(device_id = %device_id, "viewer disconnected; session released");
}

/// Send a protocol close frame with `1013` (try again later).
async fn reject(sender: &mut WsSender, reason: &'static str) {
    let frame = CloseFrame {
        code: 1013,
        reason: reason.into(),
    };
    let _ = sender.send(Message::Close(Some(frame))).await;
}

/// Write `StreamInfo` then drain the device video/log fanout to the viewer.
#[allow(clippy::too_many_arguments)]
async fn viewer_write_task(
    mut sender: WsSender,
    mut video_rx: broadcast::Receiver<Frame>,
    mut log_rx: broadcast::Receiver<String>,
    info: StreamInfo,
    mut close_rx: watch::Receiver<()>,
    cached_logs: Vec<String>,
    cached_video: Vec<Frame>,
    logs: bool,
    mut dev_rx: Option<broadcast::Receiver<ControlMsg>>,
    control_tx: tokio::sync::mpsc::Sender<ServerCmd>,
) {
    write_stream(
        &mut sender,
        &mut video_rx,
        &mut log_rx,
        info,
        &mut close_rx,
        cached_logs,
        cached_video,
        logs,
        &mut dev_rx,
        &control_tx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn write_stream(
    sender: &mut WsSender,
    video_rx: &mut broadcast::Receiver<Frame>,
    log_rx: &mut broadcast::Receiver<String>,
    info: StreamInfo,
    close_rx: &mut watch::Receiver<()>,
    cached_logs: Vec<String>,
    cached_video: Vec<Frame>,
    logs: bool,
    dev_rx: &mut Option<broadcast::Receiver<ControlMsg>>,
    control_tx: &tokio::sync::mpsc::Sender<ServerCmd>,
) {
    if !send_frame(sender, Frame::StreamInfo(info)).await {
        return;
    }

    // Replay the latest GOP first so a mid-stream viewer decodes immediately;
    // cached log lines follow so startup ordering never delays video.
    let mut gate = KeyframeGate::default();
    for frame in cached_video {
        if !gate.allow(&frame) {
            continue;
        }
        if !send_frame(sender, frame).await {
            return;
        }
    }

    // Replay recent log lines so a new viewer sees context (unless the
    // preview asked for logs to be suppressed).
    if logs {
        for line in cached_logs {
            if !send_frame(sender, Frame::device_log(line)).await {
                return;
            }
        }
    }

    // Keep the viewer's read loop alive: browsers answer WS pings with pongs.
    let mut ping_tick = tokio::time::interval(Duration::from_secs(15));
    // Late subscribers receive parameter sets but no VCL delta until an IDR.
    let mut log_open = logs;

    loop {
        tokio::select! {
            _ = close_rx.changed() => {
                send_close_1013(sender, "session ended").await;
                return;
            }
            _ = ping_tick.tick() => {
                if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return;
                }
            }
            received = video_rx.recv() => {
                match received {
                    Ok(frame) => {
                        if !gate.allow(&frame) {
                            continue;
                        }
                        if !send_frame(sender, frame).await {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        // Re-sync through the normal gate: parameter sets pass,
                        // VCL deltas are dropped until a fresh IDR/IRAP, and
                        // ask the device for an immediate keyframe.
                        tracing::warn!(skipped, "viewer lagged; re-syncing on next keyframe");
                        gate.reset();
                        let _ = control_tx.try_send(ServerCmd::Raw(Frame::KeyframeReq));
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        send_close_1013(sender, "stream ended").await;
                        return;
                    }
                }
            }
            line = log_rx.recv(), if log_open => {
                match line {
                    Ok(line) => {
                        if !send_frame(sender, Frame::device_log(line)).await {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "viewer log lagged; dropping old lines");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        log_open = false;
                    }
                }
            }
            result = next_dev_result(dev_rx) => {
                if let Some(msg) = result
                    && !send_frame(sender, Frame::control(msg)).await
                {
                    return;
                }
            }
        }
    }
}

/// Wait for the next agent control result. A lag skips old messages; once the
/// channel closes the branch is disabled forever instead of spinning.
async fn next_dev_result(rx: &mut Option<broadcast::Receiver<ControlMsg>>) -> Option<ControlMsg> {
    let Some(receiver) = rx else {
        return std::future::pending().await;
    };
    loop {
        match receiver.recv().await {
            Ok(msg) => return Some(msg),
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                *rx = None;
                return std::future::pending().await;
            }
        }
    }
}

/// Send WS 1013 (try again later) before dropping the viewer socket.
async fn send_close_1013(sender: &mut WsSender, reason: &'static str) {
    let frame = CloseFrame {
        code: 1013,
        reason: reason.into(),
    };
    let _ = sender.send(Message::Close(Some(frame))).await;
}

/// Non-IDR VCL slices (H.264 types 1–4, or non-keyframe HEVC Annex-B access
/// units) cannot start a decodable stream.
fn is_vcl_delta(frame: &Frame) -> bool {
    match frame {
        Frame::VideoNal(nal) => {
            if is_annexb_au(&nal.data) {
                !nal.is_keyframe
            } else {
                matches!(nal.data.first().map(|byte| byte & 0x1F), Some(1..=4)) && !nal.is_keyframe
            }
        }
        _ => false,
    }
}

/// IDR by H.264 NAL type 5, a VCL frame flagged as a keyframe, or an HEVC
/// Annex-B IRAP access unit (`nal.is_keyframe`).
fn is_keyframe_frame(frame: &Frame) -> bool {
    match frame {
        Frame::VideoNal(nal) => {
            if is_annexb_au(&nal.data) {
                nal.is_keyframe
            } else {
                let nal_type = nal.data.first().map(|byte| byte & 0x1F);
                nal_type == Some(5) || (matches!(nal_type, Some(1..=4)) && nal.is_keyframe)
            }
        }
        _ => false,
    }
}

/// Decodability gate: parameter sets pass immediately; VCL deltas wait for an
/// IDR. `reset` forces a fresh IDR after a lag or a decoder reset.
#[derive(Default)]
struct KeyframeGate {
    seen: bool,
}

impl KeyframeGate {
    fn reset(&mut self) {
        self.seen = false;
    }

    fn allow(&mut self, frame: &Frame) -> bool {
        if self.seen {
            return true;
        }
        if is_vcl_delta(frame) {
            return false;
        }
        if is_keyframe_frame(frame) {
            self.seen = true;
        }
        true
    }
}

/// Send one protocol frame on the viewer socket.
async fn send_frame(sender: &mut WsSender, frame: Frame) -> bool {
    sender
        .send(Message::Binary(frame.encode().into()))
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(data: Vec<u8>, key: bool) -> Frame {
        Frame::video(data, 0, key)
    }

    #[test]
    fn gate_forwards_parameter_sets_before_idr() {
        let mut gate = KeyframeGate::default();
        assert!(gate.allow(&nal(vec![0x67, 0x42], false))); // SPS
        assert!(gate.allow(&nal(vec![0x68, 0xce], false))); // PPS
        assert!(gate.allow(&nal(vec![0x06, 0x01], false))); // SEI
        assert!(!gate.allow(&nal(vec![0x41, 0x01], false))); // delta
        assert!(gate.allow(&nal(vec![0x65, 0x88], false))); // type 5, flag false
        assert!(gate.allow(&nal(vec![0x41, 0x02], false))); // now decodable
    }

    #[test]
    fn gate_reset_requires_a_fresh_idr() {
        let mut gate = KeyframeGate::default();
        assert!(gate.allow(&nal(vec![0x65, 0x88], true)));
        assert!(gate.allow(&nal(vec![0x41, 0x01], false)));

        gate.reset();
        assert!(gate.allow(&nal(vec![0x67, 0x42], false)));
        assert!(!gate.allow(&nal(vec![0x41, 0x02], false)));
        assert!(gate.allow(&nal(vec![0x65, 0x88], true)));
    }

    #[test]
    fn non_vcl_flag_does_not_open_the_gate() {
        let mut gate = KeyframeGate::default();
        assert!(gate.allow(&nal(vec![0x67, 0x42], true))); // SPS with bogus flag
        assert!(!gate.allow(&nal(vec![0x41, 0x01], false)));
    }

    #[test]
    fn preview_logs_query_only_accepts_zero_and_one() {
        assert!(preview_logs_enabled(None));
        assert!(preview_logs_enabled(Some("1")));
        assert!(!preview_logs_enabled(Some("0")));
        // Anything else falls back to the default (logs on).
        assert!(preview_logs_enabled(Some("")));
        assert!(preview_logs_enabled(Some("true")));
        assert!(preview_logs_enabled(Some("2")));
    }
}
