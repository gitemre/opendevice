//! Device backend abstraction and the built-in fake device.

use std::{path::Path, sync::Arc, time::Duration};

use device_farm_protocol::Frame;
use device_farm_protocol::frame::MAX_LOG_LINE_BYTES;
use device_farm_protocol::types::Platform;
use device_log_util::NalSplitter;
use tokio::sync::{mpsc, oneshot};
use tokio::time::MissedTickBehavior;

use crate::AgentError;

/// One NAL sampled from an optional Annex-B replay file.
#[derive(Debug, Clone)]
struct ReplayNal {
    data: Vec<u8>,
    is_keyframe: bool,
}

/// Static description of a device exposed by a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceDescriptor {
    pub stable_key: String,
    pub name: String,
    pub platform: Platform,
    pub model: Option<String>,
    pub os_version: Option<String>,
    pub capabilities: Vec<String>,
}

/// Channels for one running device session.
pub struct DeviceSession {
    pub outbound: mpsc::Receiver<Frame>,
    pub inbound: mpsc::Sender<Frame>,
    pub cancel: oneshot::Sender<()>,
}

/// A source of devices that can start remote sessions.
pub trait DeviceBackend: Send + Sync {
    fn descriptor(&self) -> DeviceDescriptor;
    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession;

    /// Installs a host-local APK on the device. Backends that cannot install
    /// apps keep the default, which reports the feature as unsupported.
    fn install_apk(&self, _apk_path: &Path) -> Result<(), AgentError> {
        Err(AgentError::Unsupported("app install"))
    }
}

/// In-memory fake device used for tests and local demos.
#[derive(Debug, Default, Clone)]
pub struct FakeBackend {
    video: Option<Arc<Vec<ReplayNal>>>,
}

impl FakeBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a fake device that additionally replays an Annex-B H.264 file at
    /// roughly 30 fps. Used by browser smoke tests and demos; the default fake
    /// device emits no video.
    pub fn with_video_file(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let nals = parse_annex_b_nals(&bytes);
        if nals.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "video file contains no H.264 NAL units",
            ));
        }
        Ok(Self {
            video: Some(Arc::new(nals)),
        })
    }
}

fn parse_annex_b_nals(bytes: &[u8]) -> Vec<ReplayNal> {
    let mut splitter = NalSplitter::new();
    let mut units = splitter.feed(bytes);
    // A trailing start code flushes the final NAL that the streaming splitter
    // keeps buffered until the next boundary.
    units.extend(splitter.feed(&[0, 0, 1]));
    units
        .into_iter()
        .filter(|unit| !unit.data.is_empty())
        .map(|unit| ReplayNal {
            data: unit.data,
            is_keyframe: unit.is_keyframe,
        })
        .collect()
}

impl DeviceBackend for FakeBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            stable_key: "fake-0".to_string(),
            name: "Fake Phone".to_string(),
            platform: Platform::Android,
            model: Some("Fake Model".to_string()),
            os_version: Some("1.0".to_string()),
            capabilities: vec!["fake".to_string()],
        }
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(64);
        let (inbound_tx, mut inbound_rx) = mpsc::channel(64);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();

        let device_id = device_id.to_string();
        let session_id = session_id.to_string();
        let video = self.video.clone();
        tokio::spawn(async move {
            let info = device_farm_protocol::StreamInfo {
                device_id: device_id.clone(),
                session_id,
                screen_width: 390,
                screen_height: 844,
                codec: None,
            };
            if outbound_tx.send(Frame::StreamInfo(info)).await.is_err() {
                return;
            }
            if outbound_tx
                .send(Frame::device_log("fake session started"))
                .await
                .is_err()
            {
                return;
            }
            if outbound_tx
                .send(Frame::telemetry(device_id, Some(0.5), Some(25.0), Some(0)))
                .await
                .is_err()
            {
                return;
            }

            let mut video_tick = tokio::time::interval(Duration::from_millis(33));
            video_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut video_index = 0usize;
            let mut video_remaining = video.as_ref().is_some_and(|nals| !nals.is_empty());

            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    incoming = inbound_rx.recv() => {
                        let Some(frame) = incoming else { break };
                        if let Some(line) = echo_frame(&frame)
                            && outbound_tx.send(Frame::DeviceLog(line)).await.is_err()
                        {
                            break;
                        }
                    }
                    _ = video_tick.tick(), if video_remaining => {
                        let Some(nal) = video.as_ref().and_then(|nals| nals.get(video_index)) else {
                            video_remaining = false;
                            continue;
                        };
                        let pts_us = (video_index as u64).saturating_mul(33_333);
                        let frame = Frame::video(nal.data.clone(), pts_us, nal.is_keyframe);
                        if outbound_tx.send(frame).await.is_err() {
                            break;
                        }
                        video_index += 1;
                        if video.as_ref().is_some_and(|nals| video_index >= nals.len()) {
                            video_remaining = false;
                        }
                    }
                }
            }
        });

        DeviceSession {
            outbound: outbound_rx,
            inbound: inbound_tx,
            cancel: cancel_tx,
        }
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn echo_frame(frame: &Frame) -> Option<String> {
    const FAKE_TEXT_PREFIX: &str = "fake text ";
    match frame {
        Frame::InputEvent(event) => Some(format!(
            "fake input {:?} x={:.3} y={:.3}",
            event.kind, event.x, event.y
        )),
        Frame::KeyEvent(key) => Some(format!("fake key {key:?}")),
        Frame::TextInput(text) => {
            let cap = MAX_LOG_LINE_BYTES - FAKE_TEXT_PREFIX.len();
            Some(format!("{FAKE_TEXT_PREFIX}{}", truncate_utf8(text, cap)))
        }
        Frame::AppCommand { action, bundle_id } => Some(format!("fake app {action:?} {bundle_id}")),
        Frame::KeyframeReq
        | Frame::VideoNal(_)
        | Frame::TelemetryFrame(_)
        | Frame::StreamInfo(_)
        | Frame::ControlFrame(_)
        | Frame::DeviceLog(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::frame::TelemetryPayload;
    use device_farm_protocol::types::{AppAction, InputKind, Key};
    use std::time::Duration;

    async fn next_frame(rx: &mut mpsc::Receiver<Frame>) -> Frame {
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for frame")
            .expect("outbound channel closed")
    }

    #[test]
    fn descriptor_matches_fake_device() {
        let backend = FakeBackend::new();
        let d = backend.descriptor();
        assert_eq!(d.stable_key, "fake-0");
        assert_eq!(d.name, "Fake Phone");
        assert_eq!(d.platform, Platform::Android);
        assert_eq!(d.model.as_deref(), Some("Fake Model"));
        assert_eq!(d.os_version.as_deref(), Some("1.0"));
        assert_eq!(d.capabilities, vec!["fake".to_string()]);
    }

    #[tokio::test]
    async fn session_emits_stream_info_log_and_telemetry() {
        let backend = FakeBackend::new();
        let mut session = backend.start_session("dev-123", "sess-456");

        match next_frame(&mut session.outbound).await {
            Frame::StreamInfo(info) => {
                assert_eq!(info.device_id, "dev-123");
                assert_eq!(info.session_id, "sess-456");
                assert_eq!(info.screen_width, 390);
                assert_eq!(info.screen_height, 844);
            }
            other => panic!("expected StreamInfo, got {other:?}"),
        }

        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => assert_eq!(line, "fake session started"),
            other => panic!("expected DeviceLog, got {other:?}"),
        }

        match next_frame(&mut session.outbound).await {
            Frame::TelemetryFrame(TelemetryPayload {
                device_id,
                battery_level,
                temperature_celsius,
                fps_streaming,
            }) => {
                assert_eq!(device_id, "dev-123");
                assert_eq!(battery_level, Some(0.5));
                assert_eq!(temperature_celsius, Some(25.0));
                assert_eq!(fps_streaming, Some(0));
            }
            other => panic!("expected TelemetryFrame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tap_is_echoed_as_device_log() {
        let backend = FakeBackend::new();
        let mut session = backend.start_session("dev", "sess");
        for _ in 0..3 {
            next_frame(&mut session.outbound).await;
        }

        session.inbound.send(Frame::tap(0.25, 0.75)).await.unwrap();
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => {
                assert_eq!(line, "fake input Tap x=0.250 y=0.750");
            }
            other => panic!("expected DeviceLog, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn input_key_text_app_echoes_and_keyframe_is_ignored() {
        let backend = FakeBackend::new();
        let mut session = backend.start_session("dev", "sess");
        for _ in 0..3 {
            next_frame(&mut session.outbound).await;
        }

        session
            .inbound
            .send(Frame::input(0.1, 0.2, InputKind::Down))
            .await
            .unwrap();
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => assert_eq!(line, "fake input Down x=0.100 y=0.200"),
            other => panic!("expected DeviceLog, got {other:?}"),
        }

        session.inbound.send(Frame::key(Key::Back)).await.unwrap();
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => assert_eq!(line, "fake key Back"),
            other => panic!("expected DeviceLog, got {other:?}"),
        }

        session
            .inbound
            .send(Frame::text_input("hello"))
            .await
            .unwrap();
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => assert_eq!(line, "fake text hello"),
            other => panic!("expected DeviceLog, got {other:?}"),
        }

        session
            .inbound
            .send(Frame::AppCommand {
                action: AppAction::Launch,
                bundle_id: "com.example.app".to_string(),
            })
            .await
            .unwrap();
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => assert_eq!(line, "fake app Launch com.example.app"),
            other => panic!("expected DeviceLog, got {other:?}"),
        }

        session.inbound.send(Frame::keyframe_req()).await.unwrap();
        session
            .inbound
            .send(Frame::device_log("after"))
            .await
            .unwrap();
        // KeyframeReq must not produce output; the next frame is our own log's echo? No,
        // DeviceLog inbound is not echoed, so send a tap to flush ordering.
        session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) => assert_eq!(line, "fake input Tap x=0.500 y=0.500"),
            other => panic!("expected DeviceLog, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn max_length_text_echo_roundtrips_as_valid_device_log() {
        use device_farm_protocol::frame::MAX_LOG_LINE_BYTES;

        let cases = [
            "a".repeat(4096),
            format!("{}é", "a".repeat(4085)),
            "é".repeat(2048),
        ];
        for text in cases {
            assert!(text.len() <= 4096);
            let backend = FakeBackend::new();
            let mut session = backend.start_session("dev", "sess");
            for _ in 0..3 {
                next_frame(&mut session.outbound).await;
            }

            session.inbound.send(Frame::text_input(text)).await.unwrap();
            let frame = next_frame(&mut session.outbound).await;
            let Frame::DeviceLog(line) = &frame else {
                panic!("expected DeviceLog, got {frame:?}");
            };
            assert!(line.len() <= MAX_LOG_LINE_BYTES);
            assert!(line.starts_with("fake text "));
            let encoded = frame.encode();
            assert_eq!(encoded.len(), 1 + line.len());
            let decoded = Frame::decode(&encoded).expect("emitted DeviceLog must decode");
            match decoded {
                Frame::DeviceLog(decoded_line) => assert_eq!(decoded_line, *line),
                other => panic!("expected DeviceLog, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn with_video_file_replays_annex_b_nals() {
        let path = std::env::temp_dir().join(format!(
            "device-farm-fake-video-{}.h264",
            uuid::Uuid::new_v4()
        ));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f]); // SPS
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce]); // PPS
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]); // IDR
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]); // delta
        std::fs::write(&path, bytes).unwrap();

        let backend = FakeBackend::with_video_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let mut session = backend.start_session("dev", "sess");
        for _ in 0..3 {
            next_frame(&mut session.outbound).await;
        }

        let mut emitted = Vec::new();
        for _ in 0..4 {
            match next_frame(&mut session.outbound).await {
                Frame::VideoNal(nal) => {
                    emitted.push((nal.data, nal.is_keyframe, nal.pts_us));
                }
                other => panic!("expected VideoNal, got {other:?}"),
            }
        }
        assert_eq!(emitted[0], (vec![0x67, 0x42, 0xc0, 0x1f], false, 0));
        assert_eq!(emitted[1], (vec![0x68, 0xce], false, 33_333));
        assert_eq!(emitted[2], (vec![0x65, 0x88], true, 66_666));
        assert_eq!(emitted[3], (vec![0x41, 0x9a], false, 99_999));

        session.cancel.send(()).unwrap();
    }

    #[tokio::test]
    async fn with_video_file_rejects_missing_or_empty_inputs() {
        let missing =
            std::env::temp_dir().join(format!("device-farm-missing-{}.h264", uuid::Uuid::new_v4()));
        assert!(FakeBackend::with_video_file(&missing).is_err());

        let empty =
            std::env::temp_dir().join(format!("device-farm-empty-{}.h264", uuid::Uuid::new_v4()));
        std::fs::write(&empty, []).unwrap();
        assert!(FakeBackend::with_video_file(&empty).is_err());
        let _ = std::fs::remove_file(&empty);
    }

    #[tokio::test]
    async fn cancel_stops_session() {
        let backend = FakeBackend::new();
        let mut session = backend.start_session("dev", "sess");
        for _ in 0..3 {
            next_frame(&mut session.outbound).await;
        }

        session.cancel.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), session.outbound.recv())
            .await
            .expect("timed out waiting for session stop");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn inbound_close_stops_session() {
        let backend = FakeBackend::new();
        let mut session = backend.start_session("dev", "sess");
        for _ in 0..3 {
            next_frame(&mut session.outbound).await;
        }

        drop(session.inbound);
        let result = tokio::time::timeout(Duration::from_secs(1), session.outbound.recv())
            .await
            .expect("timed out waiting for session stop");
        assert!(result.is_none());
    }
}
