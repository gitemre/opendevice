//! The connection loop, decode feed, frame application and URL helpers.

use super::*;

pub(super) async fn run_connection(
    base_url: String,
    device_id: String,
    surface: Option<NativeSurface>,
    inner: Arc<HubInner>,
    mut input_rx: mpsc::Receiver<Frame>,
    mut mode_rx: watch::Receiver<bool>,
    mode_tx: watch::Sender<bool>,
) {
    let decode_metrics = MediaMetrics::default();
    let decode = spawn_decoder(
        surface,
        Arc::clone(&inner),
        device_id.clone(),
        decode_metrics.clone(),
    );
    let mut first = true;
    loop {
        if !first {
            // Drop input queued while disconnected; it targeted a dead socket.
            while input_rx.try_recv().is_ok() {}
        }
        first = false;
        let control = *mode_rx.borrow_and_update();
        let url = if control {
            stream_url(&base_url, &device_id)
        } else {
            preview_url(&base_url, &device_id)
        };
        // Skip the reconnect delay when the tile itself asked to switch modes.
        let mut backoff = true;
        let ws_request = build_ws_request(&url);
        let connect_result = match ws_request {
            Ok(req) => tokio_tungstenite::connect_async_with_config(req, None, true).await,
            Err(err) => Err(err),
        };
        match connect_result {
            Ok((mut ws, _response)) => {
                update(
                    &inner,
                    &device_id,
                    |tile| {
                        tile.state.status = PreviewStatus::Connecting(None);
                        if control {
                            *tile.control_mut() = ControlState::Active;
                        } else if *tile.control() == ControlState::Connecting {
                            *tile.control_mut() = ControlState::Off;
                        }
                    },
                    true,
                );
                let mut reason = None;
                let mut stats_tick = tokio::time::interval(Duration::from_millis(500));
                let mut stats_window = StatsWindow::new(Instant::now());
                let mut last_keyframe_req: Option<Instant> = None;
                loop {
                    tokio::select! {
                        message = ws.next() => {
                            match message {
                                Some(Ok(Message::Binary(buf))) => {
                                    let Some(frame) = Frame::decode(&buf) else { continue };
                                    let mut need_keyframe = false;
                                    match &frame {
                                        Frame::StreamInfo(info) => decode.announce(info),
                                        Frame::VideoNal(nal) if !decode.push(nal) => {
                                            need_keyframe = true;
                                        }
                                        _ => {}
                                    }
                                    if need_keyframe
                                        && control
                                        && last_keyframe_req.is_none_or(|prev| {
                                            prev.elapsed() >= KEYFRAME_REQ_COOLDOWN
                                        })
                                    {
                                        last_keyframe_req = Some(Instant::now());
                                        let _ = ws
                                            .send(Message::Binary(Frame::KeyframeReq.encode()))
                                            .await;
                                    }
                                    if matches!(frame, Frame::VideoNal(_)) {
                                        // Its only visible change is the throttled counter.
                                        update_if(&inner, &device_id, live_once);
                                    } else {
                                        let force_wake = matches!(
                                            frame,
                                            Frame::StreamInfo(_) | Frame::ControlFrame(_)
                                        );
                                        update(&inner, &device_id, |tile| apply(&mut tile.state, frame), force_wake);
                                    }
                                }
                                Some(Ok(Message::Close(frame))) => {
                                    let close_reason = frame
                                        .as_ref()
                                        .map(|f| f.reason.to_string())
                                        .filter(|r| !r.is_empty());
                                    let is_try_again = frame
                                        .as_ref()
                                        .is_some_and(|f| u16::from(f.code) == CLOSE_TRY_AGAIN);
                                    // Only downgrade to read-only preview when an older server
                                    // explicitly rejects control with a "busy" exclusive-lock
                                    // reason. Transient teardowns ("session ended", "stream ended",
                                    // "device offline") keep `control = true` so the loop
                                    // automatically re-attaches `/ws/stream` once the device
                                    // reconnects.
                                    let busy_rejection = control
                                        && is_try_again
                                        && close_reason
                                            .as_deref()
                                            .is_some_and(|r| r.to_ascii_lowercase().contains("busy"));
                                    if busy_rejection {
                                        backoff = false;
                                        let _ = mode_tx.send(false);
                                        let reason_text =
                                            close_reason.unwrap_or_else(|| "device busy".into());
                                        update(
                                            &inner,
                                            &device_id,
                                            move |tile| {
                                                *tile.control_mut() =
                                                    ControlState::Rejected(reason_text);
                                                tile.state.dev = DevState::default();
                                            },
                                            true,
                                        );
                                    } else {
                                        if control {
                                            update(
                                                &inner,
                                                &device_id,
                                                |tile| {
                                                    *tile.control_mut() = ControlState::Connecting;
                                                },
                                                true,
                                            );
                                        }
                                        reason = close_reason;
                                    }
                                    break;
                                }
                                Some(Err(err)) => {
                                    if control {
                                        update(
                                            &inner,
                                            &device_id,
                                            |tile| *tile.control_mut() = ControlState::Connecting,
                                            true,
                                        );
                                    }
                                    reason = Some(err.to_string());
                                    break;
                                }
                                None => {
                                    if control {
                                        update(
                                            &inner,
                                            &device_id,
                                            |tile| *tile.control_mut() = ControlState::Connecting,
                                            true,
                                        );
                                    }
                                    reason = Some("connection closed".into());
                                    break;
                                }
                                _ => {}
                            }
                        }
                        frame = input_rx.recv() => {
                            // A closed channel means the hub is gone: stop polling it.
                            let Some(frame) = frame else { break };
                            if ws.send(Message::Binary(frame.encode())).await.is_err() {
                                break;
                            }
                        }
                        _ = stats_tick.tick(), if control => {
                            // Only the exclusive control stream accepts viewer
                            // frames; /ws/preview ignores everything we send.
                            let stats = stats_window.sample(
                                &decode_metrics,
                                0,
                                0,
                                Instant::now(),
                            );
                            let frame = Frame::control(ControlMsg::ViewerStats(stats));
                            if ws.send(Message::Binary(frame.encode())).await.is_err() {
                                break;
                            }
                        }
                        changed = mode_rx.changed() => {
                            if changed.is_err() {
                                // No sender left: no more mode changes.
                                break;
                            }
                            backoff = false;
                            // The wall queued a release (Up) just before asking
                            // for the switch: deliver it on the socket the touch
                            // was made on, or the device keeps the contact down.
                            while let Ok(frame) = input_rx.try_recv() {
                                if ws.send(Message::Binary(frame.encode())).await.is_err() {
                                    break;
                                }
                            }
                            if !*mode_rx.borrow_and_update() {
                                update(&inner, &device_id, |tile| *tile.control_mut() = ControlState::Off, true);
                            }
                            break;
                        }
                    }
                }
                update(
                    &inner,
                    &device_id,
                    |tile| tile.state.status = PreviewStatus::Connecting(reason),
                    true,
                );
            }
            Err(err) => update(
                &inner,
                &device_id,
                |tile| tile.state.status = PreviewStatus::Connecting(Some(err.to_string())),
                true,
            ),
        }
        if backoff {
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }
}

/// Feeds one video NAL to the tile's decoder and mirrors its counters into
/// the tile state. Clears any prior transient decode error once a new frame
/// decodes cleanly so a single bad frame never hides live video permanently.
pub(super) fn decode_nal(
    decoder: &mut Option<VideoDecoder>,
    inner: &HubInner,
    device_id: &str,
    data: &[u8],
    pts_us: u64,
    had_error: &mut bool,
    last_coded: &mut Option<(u32, u32)>,
) {
    let Some(decoder) = decoder.as_mut() else {
        return;
    };
    let prev_decoded = decoder.decoded_frames();
    decoder.push_nal(data, pts_us);
    let decoded = decoder.decoded_frames();
    let coded = decoder.coded_size();
    if coded.is_some() && coded != *last_coded {
        *last_coded = coded;
        update(
            inner,
            device_id,
            move |tile| {
                tile.state.coded = coded;
                tile.state.decoded = decoded;
            },
            true,
        );
    }
    // A per-NAL update would flip `dirty` at video rate and rebuild the whole
    // view every frame; the counter is worth at most two refreshes a second.
    if counter_update_due(inner, device_id) {
        update(
            inner,
            device_id,
            move |tile| {
                tile.state.decoded = decoded;
                if coded.is_some() {
                    tile.state.coded = coded;
                }
            },
            false,
        );
    }
    if let Some(error) = decoder.take_error() {
        *had_error = true;
        update(
            inner,
            device_id,
            move |tile| tile.state.decode_error = Some(error),
            true,
        );
    } else if *had_error && decoded > prev_decoded {
        *had_error = false;
        update(
            inner,
            device_id,
            move |tile| {
                tile.state.decode_error = None;
                tile.state.decoded = decoded;
            },
            true,
        );
    }
}

/// NALs buffered for a tile's decode thread before new ones are dropped and
/// the stream resyncs cleanly on the next keyframe. Sized to absorb an
/// initial GOP burst without dropping, while steady-state depth stays 0–1.
const DECODE_QUEUE: usize = 128;
/// Minimum spacing between viewer-triggered keyframe recovery requests.
const KEYFRAME_REQ_COOLDOWN: Duration = Duration::from_millis(250);

/// A tile's decode input: the bounded NAL queue, the codec announced in
/// `StreamInfo`, and a keyframe-resync guard that prevents broken delta frames
/// from reaching the decoder after a queue drop.
#[derive(Clone)]
pub(super) struct DecodeFeed {
    nals: std::sync::mpsc::SyncSender<(VideoNal, Instant)>,
    codec: Arc<AtomicU8>,
    awaiting_keyframe: Arc<AtomicBool>,
    recording_active: Arc<AtomicBool>,
    recorder: Arc<Mutex<Option<ActiveRecorder>>>,
    h264_params: super::state::H264ParamsCache,
    metrics: MediaMetrics,
}

impl DecodeFeed {
    /// Applies the codec of a new stream and resets keyframe gating.
    pub(super) fn announce(&self, info: &StreamInfo) {
        let codec = VideoCodec::from_name(info.codec.as_deref());
        self.codec.store(codec.to_u8(), Ordering::Relaxed);
        self.awaiting_keyframe.store(false, Ordering::Relaxed);
        *self
            .h264_params
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (None, None);
    }

    /// Enqueues `nal` for decoding. Returns `false` if a frame was dropped due
    /// to backpressure and a fresh keyframe should be requested.
    pub(super) fn push(&self, nal: &VideoNal) -> bool {
        let codec = VideoCodec::from_u8(self.codec.load(Ordering::Relaxed));
        if codec == VideoCodec::H264
            && let Some(&first) = nal.data.first()
        {
            match first & 0x1F {
                7 => {
                    self.h264_params
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0 = Some(nal.data.clone());
                }
                8 => {
                    self.h264_params
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .1 = Some(nal.data.clone());
                }
                _ => {}
            }
        }
        if self.recording_active.load(Ordering::Relaxed)
            && let Some(rec) = self
                .recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
        {
            rec.write_nal(&nal.data, nal.is_keyframe);
        }
        if self.awaiting_keyframe.load(Ordering::Relaxed) {
            let is_h264_param = codec == VideoCodec::H264
                && nal.data.first().is_some_and(|b| matches!(b & 0x1F, 7 | 8));
            if nal.is_keyframe {
                self.awaiting_keyframe.store(false, Ordering::Relaxed);
            } else if !is_h264_param {
                // Skip orphaned delta frames so the decoder never glitches.
                self.metrics.record_drop();
                return false;
            }
        }
        match self.nals.try_send((nal.clone(), Instant::now())) {
            Ok(()) => {
                self.metrics.record_push();
                true
            }
            Err(_) => {
                self.awaiting_keyframe.store(true, Ordering::Relaxed);
                self.metrics.record_drop();
                false
            }
        }
    }
}

/// Spawns the decode thread for one tile. It owns the decoder and a bounded
/// queue, so a slow VideoToolbox call can never stall the WebSocket readers
/// that share the runtime thread (a stalled reader makes the relay's outbound
/// queue overflow and kills the session).
pub(super) fn spawn_decoder(
    surface: Option<NativeSurface>,
    inner: Arc<HubInner>,
    device_id: String,
    metrics: MediaMetrics,
) -> DecodeFeed {
    let (tx, rx) = std::sync::mpsc::sync_channel::<(VideoNal, Instant)>(DECODE_QUEUE);
    let codec = Arc::new(AtomicU8::new(VideoCodec::H264.to_u8()));
    let announced = Arc::clone(&codec);
    let snapshot = FrameSnapshotSlot::new();
    let decode_snapshot = snapshot.clone();
    let recording_active = Arc::new(AtomicBool::new(false));
    let recorder: Arc<Mutex<Option<ActiveRecorder>>> = Arc::new(Mutex::new(None));
    let h264_params: super::state::H264ParamsCache = Arc::new(Mutex::new((None, None)));
    inner.register_capture_hooks(
        &device_id,
        snapshot,
        Arc::clone(&codec),
        Arc::clone(&recording_active),
        Arc::clone(&recorder),
        Arc::clone(&h264_params),
    );
    let decode_metrics = metrics.clone();
    let metrics_log = std::env::var("FARM_WALL_METRICS").is_ok_and(|value| value == "1");
    std::thread::Builder::new()
        .name(format!("farm-wall-decode-{device_id}"))
        .spawn(move || {
            let mut current = VideoCodec::H264;
            let mut last_metrics = Instant::now();
            let mut window = RateWindow::default();
            let mut had_error = false;
            let mut last_coded = None;
            let mut decoder = surface.as_ref().and_then(|surface| {
                VideoDecoder::new(surface.clone(), current, decode_snapshot.clone())
            });
            while let Ok((nal, enqueued)) = rx.recv() {
                let wanted = VideoCodec::from_u8(announced.load(Ordering::Relaxed));
                if wanted != current {
                    current = wanted;
                    window = RateWindow::default();
                    had_error = false;
                    last_coded = None;
                    // The old stream's parameter sets and session are invalid.
                    decoder = surface.as_ref().and_then(|surface| {
                        VideoDecoder::new(surface.clone(), current, decode_snapshot.clone())
                    });
                    if decoder.is_none() && surface.is_some() {
                        had_error = true;
                        update(
                            &inner,
                            &device_id,
                            |tile| {
                                tile.state.decode_error = Some(format!(
                                    "{} decode is not supported on this device",
                                    current.name()
                                ));
                            },
                            true,
                        );
                    }
                }
                decode_nal(
                    &mut decoder,
                    &inner,
                    &device_id,
                    &nal.data,
                    nal.pts_us,
                    &mut had_error,
                    &mut last_coded,
                );
                let delay = enqueued.elapsed();
                decode_metrics.record_decoded(delay, nal.pts_us);
                if let Some(decoder) = &decoder
                    && let Some(sample) = window.push(
                        Instant::now(),
                        decoder.decoded_frames(),
                        nal.data.len(),
                        delay,
                    )
                {
                    update(
                        &inner,
                        &device_id,
                        move |tile| tile.state.sample = Some(sample),
                        false,
                    );
                }
                if metrics_log && last_metrics.elapsed() >= Duration::from_secs(5) {
                    let snapshot = decode_metrics.snapshot();
                    eprintln!(
                        "farm-wall media: queued={} dropped={} decoded={} avg_delay_ms={}",
                        snapshot.queued, snapshot.dropped, snapshot.decoded, snapshot.avg_delay_ms
                    );
                    last_metrics = Instant::now();
                }
            }
        })
        .expect("spawn the decode thread");
    DecodeFeed {
        nals: tx,
        codec,
        awaiting_keyframe: Arc::new(AtomicBool::new(false)),
        recording_active,
        recorder,
        h264_params,
        metrics,
    }
}

/// Sample at most once per second on the decoder thread. A video frame
/// may contain several NALs, so only count frames produced by the decoder.
#[derive(Default)]
struct RateWindow {
    start: Option<Instant>,
    baseline: u64,
    bytes: usize,
    delay: Duration,
    nals: u64,
}
impl RateWindow {
    fn push(
        &mut self,
        now: Instant,
        frames: u64,
        bytes: usize,
        delay: Duration,
    ) -> Option<super::state::StreamSample> {
        if self
            .start
            .is_none_or(|start| now.duration_since(start) > Duration::from_secs(4))
            || frames < self.baseline
        {
            *self = Self {
                start: Some(now),
                baseline: frames,
                ..Default::default()
            };
            return None;
        }
        self.bytes += bytes;
        self.nals += 1;
        self.delay += delay;
        let seconds = now.duration_since(self.start?).as_secs_f64();
        if seconds < 1. {
            return None;
        }
        let sample = super::state::StreamSample {
            at: now,
            fps: (frames - self.baseline) as f64 / seconds,
            mbps: self.bytes as f64 * 8. / seconds / 1e6,
            delay_ms: self.delay.as_secs_f64() * 1000. / self.nals as f64,
        };
        *self = Self {
            start: Some(now),
            baseline: frames,
            ..Default::default()
        };
        Some(sample)
    }
}

/// Folds one decoded frame into the tile state.
pub(super) fn apply(state: &mut PreviewState, frame: Frame) {
    match frame {
        Frame::StreamInfo(info) => {
            let next_screen = Some((info.screen_width, info.screen_height));
            if state.screen != next_screen {
                state.coded = None;
            }
            state.screen = next_screen;
            state.frames = 0;
            state.decoded = 0;
            state.sample = None;
            state.decode_error = None;
            state.status = PreviewStatus::Waiting;
        }
        Frame::VideoNal(_) => {
            state.frames += 1;
            state.status = PreviewStatus::Live;
        }
        Frame::DeviceLog(line) => {
            let line = if line.bytes().any(|b| b == b'\n' || b == b'\r' || b == b'\t') {
                line.chars()
                    .map(|ch| match ch {
                        '\n' | '\r' | '\t' => ' ',
                        other => other,
                    })
                    .collect()
            } else {
                line
            };
            if state.logs.len() >= MAX_TILE_LOGS {
                state.logs.pop_front();
            }
            state.logs.push_back(line.clone());
            state.last_log = Some(line);
        }
        Frame::ControlFrame(payload) => match serde_json::from_slice::<ControlMsg>(&payload.json) {
            Ok(ControlMsg::DevSettingResult {
                request_id,
                ok,
                message,
                values,
            }) => {
                // An answer for a request the state no longer holds changes
                // nothing (a stale read must not overwrite a newer write).
                if state.dev.requested != Some(request_id) {
                    return;
                }
                state.dev.ok = Some(ok);
                state.dev.message = Some(message);
                apply_dev_values(&mut state.dev, values);
            }
            Ok(ControlMsg::PreparingDisplay) => {
                state.decode_error = None;
                state.status = PreviewStatus::PreparingDisplay;
            }
            Ok(ControlMsg::CaptureUnavailable { message }) => {
                state.decode_error = None;
                state.status = PreviewStatus::CaptureUnavailable(message);
            }
            Ok(ControlMsg::EncoderHint(hint)) => state.hint = Some(hint),
            _ => {}
        },
        _ => {}
    }
}

/// Folds the agent's reported values into the tile state.
pub(super) fn apply_dev_values(state: &mut DevState, values: Vec<DevSettingValue>) {
    for value in values {
        state.values.insert(value.key, value.value);
    }
}

/// Maps a relay session status onto the tile's relay phase, preview status and
/// the control state its scope implies (`None` keeps the current one).
pub(super) fn relay_status(
    status: RelayStatus,
) -> (RelayPhase, PreviewStatus, Option<ControlState>) {
    match status {
        RelayStatus::Connecting => (
            RelayPhase::Connecting,
            PreviewStatus::Connecting(None),
            None,
        ),
        RelayStatus::Claimed(scope) => (
            RelayPhase::Claimed,
            PreviewStatus::Connecting(None),
            Some(claimed_control(scope)),
        ),
        RelayStatus::Handshaking => (
            RelayPhase::Handshaking,
            PreviewStatus::Connecting(None),
            None,
        ),
        RelayStatus::Active(scope) => (
            RelayPhase::Active,
            PreviewStatus::Waiting,
            Some(if scope.allows_input() {
                ControlState::Active
            } else {
                ControlState::Off
            }),
        ),
        RelayStatus::Ended(reason) => (
            RelayPhase::Ended(reason.clone()),
            PreviewStatus::Ended(reason),
            Some(ControlState::Off),
        ),
    }
}

/// A claimed control code opens the control session (input UI attaches once
/// the channel is active); a view code stays read-only.
pub(super) fn claimed_control(scope: RelayScope) -> ControlState {
    if scope.allows_input() {
        ControlState::Connecting
    } else {
        ControlState::Off
    }
}

/// `http(s)://host` -> `ws(s)://host`.
pub(super) fn ws_base(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https") {
        format!("wss{rest}")
    } else if let Some(rest) = base.strip_prefix("http") {
        format!("ws{rest}")
    } else {
        base.to_string()
    }
}

/// `http(s)://host` -> `ws(s)://host/ws/preview?device_id=..&logs=0`.
pub(super) fn preview_url(base_url: &str, device_id: &str) -> String {
    format!(
        "{}/ws/preview?device_id={}&logs=0",
        ws_base(base_url),
        encode_component(device_id)
    )
}

/// `http(s)://host` -> `ws(s)://host/ws/stream?device_id=..` (exclusive control).
pub(super) fn stream_url(base_url: &str, device_id: &str) -> String {
    format!(
        "{}/ws/stream?device_id={}",
        ws_base(base_url),
        encode_component(device_id)
    )
}

/// Percent-encodes like `encodeURIComponent` does for the characters device
/// ids can contain.
pub(super) fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Builds a WebSocket upgrade request, attaching the authorized bearer token
/// for `url` (either the per-launch loopback token or a verified shared token).
fn build_ws_request(
    url: &str,
) -> Result<
    tokio_tungstenite::tungstenite::handshake::client::Request,
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::{HeaderValue, header::AUTHORIZATION};

    let mut request = url.into_client_request()?;
    if let Some(token) = crate::auth::bearer_token_for_url(url)
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    Ok(request)
}

#[test]
fn stream_samples_use_output_frames_and_reset_after_a_pause() {
    let start = Instant::now();
    let mut window = RateWindow::default();
    assert!(window.push(start, 90, 0, Duration::ZERO).is_none());
    assert!(
        window
            .push(
                start + Duration::from_millis(500),
                105,
                62500,
                Duration::from_millis(3)
            )
            .is_none()
    );
    let sample = window
        .push(
            start + Duration::from_secs(1),
            120,
            62500,
            Duration::from_millis(5),
        )
        .unwrap();
    assert_eq!(sample.fps, 30.);
    assert_eq!(sample.mbps, 1.);
    assert_eq!(sample.delay_ms, 4.);
    assert!(
        window
            .push(start + Duration::from_secs(10), 125, 100, Duration::ZERO)
            .is_none()
    );
    assert!(
        window
            .push(start + Duration::from_secs(11), 3, 100, Duration::ZERO)
            .is_none()
    );
}
