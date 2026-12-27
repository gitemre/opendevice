//! Wire format: 1-byte tag + payload.
//!
//! ```text
//! Device → User (video path):
//!   [0x01] VideoNal       — H.264 NAL unit fragment (Annex-B start code stripped)
//!   [0x02] KeyframeReq    — browser asks for an IDR frame after a gap/loss
//!   [0x03] TelemetryFrame — periodic device telemetry JSON-ish payload
//!   [0x04] StreamInfo     — sent once on stream open (resolution etc.)
//!   [0x05] ControlFrame   — control-plane JSON `ControlMsg` (register/acquire/
//!                           release/dev settings/ping)
//!   [0x06] DeviceLog      — UTF-8 device log line (bounded)
//!
//! User → Device (input path):
//!   [0x81] InputEvent  — touch/pointer event, normalized coordinates
//!   [0x82] KeyEvent    — hardware key press (Back/Home/...)
//!   [0x83] TextInput   — UTF-8 text to type into the focused field
//!   [0x84] AppCommand  — launch/terminate app by bundle ID
//! ```

use bytes::BufMut;

/// Maximum UTF-8 byte length accepted for a text input frame.
pub const MAX_TEXT_INPUT_BYTES: usize = 4096;
/// Maximum UTF-8 byte length accepted for one device log line.
pub const MAX_LOG_LINE_BYTES: usize = 4096;
/// Maximum byte length accepted for a bundle identifier.
pub const MAX_BUNDLE_ID_BYTES: usize = 255;

/// Bundle identifiers accepted by [`Frame::AppCommand`]: must start with an
/// ASCII letter/digit (no leading `-` option-like values) and contain only
/// ASCII alphanumerics plus `.`, `_`, `-`.
pub fn is_valid_bundle_id(bundle_id: &str) -> bool {
    let mut bytes = bundle_id.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    bundle_id.len() <= MAX_BUNDLE_ID_BYTES
        && first.is_ascii_alphanumeric()
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Tag byte for every frame. Kept in one place so server + agent agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameTag {
    /// H.264 NAL unit fragment (video path).
    VideoNal = 0x01,
    /// Request an IDR keyframe from the encoder.
    KeyframeReq = 0x02,
    /// Periodic telemetry payload.
    TelemetryFrame = 0x03,
    /// Stream metadata sent on open (resolution etc.).
    StreamInfo = 0x04,
    /// Control-plane message (register/acquire/release/ping/pong).
    ControlFrame = 0x05,
    /// Device log line (device → server → viewer).
    DeviceLog = 0x06,
    /// Touch/pointer input event.
    InputEvent = 0x81,
    /// Hardware key press (Back/Home/...).
    KeyEvent = 0x82,
    /// UTF-8 text input for the focused field.
    TextInput = 0x83,
    /// App launch/terminate command by bundle ID.
    AppCommand = 0x84,
}

impl FrameTag {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::VideoNal),
            0x02 => Some(Self::KeyframeReq),
            0x03 => Some(Self::TelemetryFrame),
            0x04 => Some(Self::StreamInfo),
            0x05 => Some(Self::ControlFrame),
            0x06 => Some(Self::DeviceLog),
            0x81 => Some(Self::InputEvent),
            0x82 => Some(Self::KeyEvent),
            0x83 => Some(Self::TextInput),
            0x84 => Some(Self::AppCommand),
            _ => None,
        }
    }

    /// Human-readable name for logs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::VideoNal => "video_nal",
            Self::KeyframeReq => "keyframe_req",
            Self::TelemetryFrame => "telemetry_frame",
            Self::StreamInfo => "stream_info",
            Self::ControlFrame => "control_frame",
            Self::DeviceLog => "device_log",
            Self::InputEvent => "input_event",
            Self::KeyEvent => "key_event",
            Self::TextInput => "text_input",
            Self::AppCommand => "app_command",
        }
    }
}

/// A decoded frame. Every variant maps 1:1 to a `FrameTag`.
#[derive(Debug, Clone)]
pub enum Frame {
    /// Coded video: an H.264 NAL unit (Annex-B start code already stripped)
    /// by default, or a complete Annex-B HEVC access unit when
    /// `StreamInfo::codec` is `"hevc"`.
    VideoNal(VideoNal),
    KeyframeReq,
    TelemetryFrame(TelemetryPayload),
    StreamInfo(crate::types::StreamInfo),
    ControlFrame(ControlPayload),
    /// One UTF-8 device log line (1..=MAX_LOG_LINE_BYTES).
    DeviceLog(String),
    InputEvent(crate::types::InputEvent),
    KeyEvent(crate::types::Key),
    /// UTF-8 text (1..=MAX_TEXT_INPUT_BYTES). Empty/oversize inputs encode as
    /// an invalid tag-only frame that `decode` rejects; callers should validate.
    TextInput(String),
    /// Launch or terminate an app by bundle ID.
    AppCommand {
        action: crate::types::AppAction,
        bundle_id: String,
    },
}

/// One coded video unit with presentation timestamp (µs).
///
/// An H.264 NAL unit by default; with HEVC passthrough (`StreamInfo::codec ==
/// "hevc"`) a complete Annex-B HEVC access unit, start codes and in-band
/// parameter sets included.
#[derive(Debug, Clone)]
pub struct VideoNal {
    /// Coded bytes: H.264 NAL payload without a start code, or an HEVC
    /// access unit with start codes.
    pub data: Vec<u8>,
    /// Presentation timestamp in microseconds since stream start.
    pub pts_us: u64,
    /// True for an H.264 IDR / HEVC IRAP unit, a decodable start point.
    pub is_keyframe: bool,
}

/// Telemetry payload (device → user). Kept separate from the shared `Telemetry`
/// type so the wire format can evolve without breaking agents.
#[derive(Debug, Clone)]
pub struct TelemetryPayload {
    pub device_id: String,
    pub battery_level: Option<f32>,
    pub temperature_celsius: Option<f32>,
    pub fps_streaming: Option<u32>,
}

/// Control-plane payload (JSON-encoded inside the frame).
#[derive(Debug, Clone)]
pub struct ControlPayload {
    /// JSON body — decoded lazily by the receiver.
    pub json: Vec<u8>,
}

impl VideoNal {
    /// Decode a video NAL frame from bytes. Layout: [pts_us u64][is_keyframe u8][data ...]
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < 9 {
            return None;
        }
        let pts_us = u64::from_le_bytes(buf[0..8].try_into().ok()?);
        let is_keyframe = buf[8] != 0;
        Some(Self {
            data: buf[9..].to_vec(),
            pts_us,
            is_keyframe,
        })
    }

    /// Encode into a byte buffer (caller owns the Vec).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + self.data.len());
        out.put_slice(&self.pts_us.to_le_bytes());
        out.push(self.is_keyframe as u8);
        out.extend_from_slice(&self.data);
        out
    }
}

impl TelemetryPayload {
    /// Decode from bytes: [device_id_len u16][device_id utf8][battery f32][temp f32][fps u32]
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < 2 {
            return None;
        }
        let id_len = u16::from_le_bytes(buf[0..2].try_into().ok()?) as usize;
        if buf.len() < 2 + id_len + 4 * 3 {
            return None;
        }
        let device_id = String::from_utf8(buf[2..2 + id_len].to_vec()).ok()?;
        let mut rest = &buf[2 + id_len..];
        let battery_level = f32::from_le_bytes(rest[0..4].try_into().ok()?);
        rest = &rest[4..];
        let temperature_celsius = f32::from_le_bytes(rest[0..4].try_into().ok()?);
        rest = &rest[4..];
        let fps_streaming = u32::from_le_bytes(rest[0..4].try_into().ok()?);
        Some(Self {
            device_id,
            battery_level: if battery_level < 0.0 {
                None
            } else {
                Some(battery_level)
            },
            temperature_celsius: if temperature_celsius < -50.0 {
                None
            } else {
                Some(temperature_celsius)
            },
            fps_streaming: if fps_streaming == u32::MAX {
                None
            } else {
                Some(fps_streaming)
            },
        })
    }

    /// Encode into bytes. Use sentinel values for `None` fields (see decode).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + self.device_id.len() + 12);
        out.put_u16_le(self.device_id.len() as u16);
        out.put_slice(self.device_id.as_bytes());
        // battery: None → -1.0 sentinel (f32)
        let b = self.battery_level.unwrap_or(-1.0);
        out.put_slice(&b.to_le_bytes());
        let t = self.temperature_celsius.unwrap_or(-100.0);
        out.put_slice(&t.to_le_bytes());
        let f = self.fps_streaming.unwrap_or(u32::MAX);
        out.put_u32_le(f);
        out
    }
}

impl Frame {
    /// Tag byte for this frame variant.
    pub fn tag(&self) -> u8 {
        match self {
            Self::VideoNal(_) => FrameTag::VideoNal as u8,
            Self::KeyframeReq => FrameTag::KeyframeReq as u8,
            Self::TelemetryFrame(_) => FrameTag::TelemetryFrame as u8,
            Self::StreamInfo(_) => FrameTag::StreamInfo as u8,
            Self::ControlFrame(_) => FrameTag::ControlFrame as u8,
            Self::DeviceLog(_) => FrameTag::DeviceLog as u8,
            Self::InputEvent(_) => FrameTag::InputEvent as u8,
            Self::KeyEvent(_) => FrameTag::KeyEvent as u8,
            Self::TextInput(_) => FrameTag::TextInput as u8,
            Self::AppCommand { .. } => FrameTag::AppCommand as u8,
        }
    }

    /// Encode a frame into bytes: [tag][payload...]. The tag byte is always first.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::VideoNal(nal) => {
                let mut out = Vec::with_capacity(1 + 9 + nal.data.len());
                out.push(self.tag());
                out.extend_from_slice(&nal.encode());
                out
            }
            Self::KeyframeReq => vec![self.tag()],
            Self::TelemetryFrame(t) => {
                let mut out = Vec::with_capacity(1 + 2 + t.device_id.len() + 12);
                out.push(self.tag());
                out.extend_from_slice(&t.encode());
                out
            }
            Self::StreamInfo(info) => {
                // JSON-encoded for simplicity (stream info is control-plane-ish).
                let mut out = Vec::with_capacity(1 + 4);
                out.push(self.tag());
                match serde_json::to_vec(info) {
                    Ok(json) => out.extend_from_slice(&json),
                    Err(_) => return vec![self.tag()], // best-effort
                }
                out
            }
            Self::ControlFrame(c) => {
                let mut out = Vec::with_capacity(1 + c.json.len());
                out.push(self.tag());
                out.extend_from_slice(&c.json);
                out
            }
            Self::DeviceLog(line) => {
                let bytes = line.as_bytes();
                if bytes.is_empty() || bytes.len() > MAX_LOG_LINE_BYTES {
                    return vec![self.tag()];
                }
                let mut out = Vec::with_capacity(1 + bytes.len());
                out.push(self.tag());
                out.extend_from_slice(bytes);
                out
            }
            Self::InputEvent(e) => {
                // [tag][x f32][y f32][pointer_id i32][kind u8]
                let mut out = Vec::with_capacity(1 + 4 * 3 + 1);
                out.push(self.tag());
                out.put_slice(&e.x.to_le_bytes());
                out.put_slice(&e.y.to_le_bytes());
                out.put_i32_le(e.pointer_id);
                out.push(match e.kind {
                    crate::types::InputKind::Down => 0,
                    crate::types::InputKind::Move => 1,
                    crate::types::InputKind::Up => 2,
                    crate::types::InputKind::Tap => 3,
                    crate::types::InputKind::Key => 4,
                });
                out
            }
            Self::KeyEvent(key) => vec![self.tag(), key.as_u8()],
            Self::TextInput(text) => {
                let bytes = text.as_bytes();
                if bytes.is_empty() || bytes.len() > MAX_TEXT_INPUT_BYTES {
                    return vec![self.tag()];
                }
                let mut out = Vec::with_capacity(1 + bytes.len());
                out.push(self.tag());
                out.extend_from_slice(bytes);
                out
            }
            Self::AppCommand { action, bundle_id } => {
                if !is_valid_bundle_id(bundle_id) {
                    return vec![self.tag()];
                }
                let mut out = Vec::with_capacity(2 + bundle_id.len());
                out.push(self.tag());
                out.push(action.as_u8());
                out.extend_from_slice(bundle_id.as_bytes());
                out
            }
        }
    }

    /// Decode a frame from bytes (tag byte + payload). Returns `None` on malformed input.
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.is_empty() {
            return None;
        }
        let tag = FrameTag::from_u8(buf[0])?;
        let rest = &buf[1..];
        match tag {
            FrameTag::VideoNal => Some(Self::VideoNal(VideoNal::decode(rest)?)),
            FrameTag::KeyframeReq => Some(Self::KeyframeReq),
            FrameTag::TelemetryFrame => Some(Self::TelemetryFrame(TelemetryPayload::decode(rest)?)),
            FrameTag::StreamInfo => {
                let info: crate::types::StreamInfo = serde_json::from_slice(rest).ok()?;
                Some(Self::StreamInfo(info))
            }
            FrameTag::ControlFrame => Some(Self::ControlFrame(ControlPayload {
                json: rest.to_vec(),
            })),
            FrameTag::DeviceLog => {
                if rest.is_empty() || rest.len() > MAX_LOG_LINE_BYTES {
                    return None;
                }
                let line = String::from_utf8(rest.to_vec()).ok()?;
                Some(Self::DeviceLog(line))
            }
            FrameTag::InputEvent => {
                if rest.len() < 13 {
                    return None;
                }
                let x = f32::from_le_bytes(rest[0..4].try_into().ok()?);
                let y = f32::from_le_bytes(rest[4..8].try_into().ok()?);
                let pointer_id = i32::from_le_bytes(rest[8..12].try_into().ok()?);
                let kind = match rest[12] {
                    0 => crate::types::InputKind::Down,
                    1 => crate::types::InputKind::Move,
                    2 => crate::types::InputKind::Up,
                    3 => crate::types::InputKind::Tap,
                    4 => crate::types::InputKind::Key,
                    _ => return None,
                };
                Some(Self::InputEvent(crate::types::InputEvent {
                    x,
                    y,
                    pointer_id,
                    kind,
                }))
            }
            FrameTag::KeyEvent => {
                let key = crate::types::Key::from_u8(*rest.first()?)?;
                Some(Self::KeyEvent(key))
            }
            FrameTag::TextInput => {
                if rest.is_empty() || rest.len() > MAX_TEXT_INPUT_BYTES {
                    return None;
                }
                let text = String::from_utf8(rest.to_vec()).ok()?;
                Some(Self::TextInput(text))
            }
            FrameTag::AppCommand => {
                let action = crate::types::AppAction::from_u8(*rest.first()?)?;
                let bundle_id = std::str::from_utf8(&rest[1..]).ok()?.to_string();
                if !is_valid_bundle_id(&bundle_id) {
                    return None;
                }
                Some(Self::AppCommand { action, bundle_id })
            }
        }
    }

    /// Decode a control payload's JSON body into `ControlMsg`.
    pub fn decode_control(&self) -> Option<crate::types::ControlMsg> {
        match self {
            Self::ControlFrame(c) => {
                serde_json::from_slice::<crate::types::ControlMsg>(&c.json).ok()
            }
            _ => None,
        }
    }

    /// Encode a `ControlMsg` into this frame type.
    pub fn control(msg: crate::types::ControlMsg) -> Self {
        let json = serde_json::to_vec(&msg).unwrap_or_default();
        Self::ControlFrame(ControlPayload { json })
    }
}

/// Convenience helpers used by both server and agent.
impl Frame {
    /// Build a video NAL frame from raw bytes + pts.
    pub fn video(data: Vec<u8>, pts_us: u64, is_keyframe: bool) -> Self {
        Self::VideoNal(VideoNal {
            data,
            pts_us,
            is_keyframe,
        })
    }

    /// Build a telemetry frame.
    pub fn telemetry(
        device_id: String,
        battery: Option<f32>,
        temp: Option<f32>,
        fps: Option<u32>,
    ) -> Self {
        Self::TelemetryFrame(TelemetryPayload {
            device_id,
            battery_level: battery,
            temperature_celsius: temp,
            fps_streaming: fps,
        })
    }

    /// Build an input event frame.
    pub fn tap(x: f32, y: f32) -> Self {
        Self::InputEvent(crate::types::InputEvent {
            x,
            y,
            pointer_id: -1,
            kind: crate::types::InputKind::Tap,
        })
    }

    /// Build a down/move/up event frame.
    pub fn input(x: f32, y: f32, kind: crate::types::InputKind) -> Self {
        Self::InputEvent(crate::types::InputEvent {
            x,
            y,
            pointer_id: -1,
            kind,
        })
    }

    /// Build a keyframe request frame.
    pub fn keyframe_req() -> Self {
        Self::KeyframeReq
    }

    /// Build a hardware key event.
    pub fn key(key: crate::types::Key) -> Self {
        Self::KeyEvent(key)
    }

    /// Build a text input frame.
    pub fn text_input(text: impl Into<String>) -> Self {
        Self::TextInput(text.into())
    }

    /// Build a device log line frame.
    pub fn device_log(line: impl Into<String>) -> Self {
        Self::DeviceLog(line.into())
    }

    /// Build an app launch command.
    pub fn app_launch(bundle_id: impl Into<String>) -> Self {
        Self::AppCommand {
            action: crate::types::AppAction::Launch,
            bundle_id: bundle_id.into(),
        }
    }

    /// Build an app terminate command.
    pub fn app_terminate(bundle_id: impl Into<String>) -> Self {
        Self::AppCommand {
            action: crate::types::AppAction::Terminate,
            bundle_id: bundle_id.into(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ControlMsg, InputKind, Platform};

    #[test]
    fn video_nal_roundtrip() {
        let frame = Frame::video(vec![0x65u8; 12], 1_234_567, true);
        let encoded = frame.encode();
        assert_eq!(encoded[0], FrameTag::VideoNal as u8);
        let decoded = Frame::decode(&encoded).unwrap();
        match decoded {
            Frame::VideoNal(nal) => {
                assert_eq!(nal.data.len(), 12);
                assert_eq!(nal.pts_us, 1_234_567);
                assert!(nal.is_keyframe);
            }
            _ => panic!("expected video nal"),
        }
    }

    #[test]
    fn input_event_roundtrip() {
        let frame = Frame::input(0.25, 0.75, InputKind::Down);
        let encoded = frame.encode();
        assert_eq!(encoded[0], FrameTag::InputEvent as u8);
        let decoded = Frame::decode(&encoded).unwrap();
        match decoded {
            Frame::InputEvent(e) => {
                assert!((e.x - 0.25).abs() < 1e-6);
                assert!((e.y - 0.75).abs() < 1e-6);
                assert_eq!(e.kind, InputKind::Down);
            }
            _ => panic!("expected input event"),
        }
    }

    #[test]
    fn telemetry_roundtrip() {
        let frame = Frame::telemetry("dev-42".to_string(), Some(0.83), Some(31.5), Some(60));
        let encoded = frame.encode();
        assert_eq!(encoded[0], FrameTag::TelemetryFrame as u8);
        let decoded = Frame::decode(&encoded).unwrap();
        match decoded {
            Frame::TelemetryFrame(t) => {
                assert_eq!(t.device_id, "dev-42");
                assert!((t.battery_level.unwrap() - 0.83).abs() < 1e-6);
                assert!((t.temperature_celsius.unwrap() - 31.5).abs() < 1e-6);
            }
            _ => panic!("expected telemetry frame"),
        }
    }

    #[test]
    fn control_frame_roundtrip() {
        let msg = ControlMsg::Register {
            device_id: "dev-1".to_string(),
            name: "Pixel 8 Pro".to_string(),
            platform: Platform::Android,
            model: Some("Pixel 8 Pro".to_string()),
            os_version: Some("15".to_string()),
            serial: Some("ABC123".to_string()),
            screen_width: Some(1440),
            screen_height: Some(3120),
            density_dpi: Some(560),
        };
        let frame = Frame::control(msg);
        let encoded = frame.encode();
        assert_eq!(encoded[0], FrameTag::ControlFrame as u8);
        let decoded = Frame::decode(&encoded).unwrap();
        match decoded.decode_control() {
            Some(ControlMsg::Register {
                device_id,
                name,
                platform,
                ..
            }) => {
                assert_eq!(device_id, "dev-1");
                assert_eq!(name, "Pixel 8 Pro");
                assert_eq!(platform, Platform::Android);
            }
            _ => panic!("expected register control msg"),
        }
    }

    #[test]
    fn register_accepts_legacy_json_and_extended_fields() {
        // B1/D5: old agents omit the new fields and must still decode.
        let legacy = r#"{"Register":{"device_id":"dev-1","name":"Pixel","platform":"Android"}}"#;
        match serde_json::from_str::<ControlMsg>(legacy).unwrap() {
            ControlMsg::Register {
                device_id,
                name,
                model,
                os_version,
                serial,
                screen_width,
                screen_height,
                density_dpi,
                ..
            } => {
                assert_eq!(device_id, "dev-1");
                assert_eq!(name, "Pixel");
                assert!(model.is_none());
                assert!(os_version.is_none());
                assert!(serial.is_none());
                assert!(screen_width.is_none());
                assert!(screen_height.is_none());
                assert!(density_dpi.is_none());
            }
            other => panic!("expected Register, got {other:?}"),
        }

        let full = ControlMsg::Register {
            device_id: "dev-1".to_string(),
            name: "Pixel".to_string(),
            platform: Platform::Android,
            model: Some("Pixel 8 Pro".to_string()),
            os_version: Some("15".to_string()),
            serial: Some("ABC123".to_string()),
            screen_width: Some(1440),
            screen_height: Some(3120),
            density_dpi: Some(560),
        };
        let json = serde_json::to_string(&full).unwrap();
        match serde_json::from_str::<ControlMsg>(&json).unwrap() {
            ControlMsg::Register {
                model,
                screen_width,
                screen_height,
                density_dpi,
                ..
            } => {
                assert_eq!(model.as_deref(), Some("Pixel 8 Pro"));
                assert_eq!(screen_width, Some(1440));
                assert_eq!(screen_height, Some(3120));
                assert_eq!(density_dpi, Some(560));
            }
            other => panic!("expected Register, got {other:?}"),
        }
    }

    #[test]
    fn dev_setting_request_and_result_roundtrip() {
        use crate::types::{DevSettingAction, DevSettingValue};

        for action in [
            DevSettingAction::Read,
            DevSettingAction::Set {
                key: "show_touches".to_string(),
                value: "1".to_string(),
            },
            DevSettingAction::QaPreset,
            DevSettingAction::Reset,
        ] {
            let frame = Frame::control(ControlMsg::DevSettingRequest {
                request_id: 7,
                action: action.clone(),
            });
            let encoded = frame.encode();
            assert_eq!(encoded[0], FrameTag::ControlFrame as u8);
            match Frame::decode(&encoded).and_then(|f| f.decode_control()) {
                Some(ControlMsg::DevSettingRequest {
                    request_id,
                    action: got,
                }) => {
                    assert_eq!(request_id, 7);
                    assert_eq!(got, action);
                }
                other => panic!("expected DevSettingRequest, got {other:?}"),
            }
        }

        let result = ControlMsg::DevSettingResult {
            request_id: 9,
            ok: true,
            message: "show_touches = 1".to_string(),
            values: vec![
                DevSettingValue {
                    key: "show_touches".to_string(),
                    value: Some("1".to_string()),
                },
                DevSettingValue {
                    key: "adb_enabled".to_string(),
                    value: None,
                },
            ],
        };
        let encoded = Frame::control(result).encode();
        match Frame::decode(&encoded).and_then(|f| f.decode_control()) {
            Some(ControlMsg::DevSettingResult {
                request_id,
                ok,
                message,
                values,
            }) => {
                assert_eq!(request_id, 9);
                assert!(ok);
                assert_eq!(message, "show_touches = 1");
                assert_eq!(values.len(), 2);
                assert_eq!(values[0].value.as_deref(), Some("1"));
                assert!(values[1].value.is_none());
            }
            other => panic!("expected DevSettingResult, got {other:?}"),
        }
    }

    #[test]
    fn viewer_stats_and_encoder_hint_roundtrip() {
        use crate::types::{EncoderHint, HintReason, ViewerStats};

        let stats = ViewerStats {
            version: 1,
            last_pts_us: 9_876_543,
            decode_queue: 7,
            rendered_fps_x100: 2_950,
            dropped_frames: 12,
            queue_delay_ms: 84,
        };
        let encoded = Frame::control(ControlMsg::ViewerStats(stats.clone())).encode();
        match Frame::decode(&encoded).and_then(|f| f.decode_control()) {
            Some(ControlMsg::ViewerStats(decoded)) => assert_eq!(decoded, stats),
            other => panic!("expected ViewerStats, got {other:?}"),
        }

        let hint = EncoderHint {
            target_bitrate_bps: 3_200_000,
            max_fps: 24,
            force_idr: true,
            fps_applied: true,
            bitrate_applied: false,
            reason: HintReason::Congested,
        };
        let encoded = Frame::control(ControlMsg::EncoderHint(hint)).encode();
        match Frame::decode(&encoded).and_then(|f| f.decode_control()) {
            Some(ControlMsg::EncoderHint(decoded)) => assert_eq!(decoded, hint),
            other => panic!("expected EncoderHint, got {other:?}"),
        }
    }

    #[test]
    fn key_event_roundtrip() {
        for key in [
            crate::types::Key::Back,
            crate::types::Key::Home,
            crate::types::Key::Recents,
            crate::types::Key::VolumeUp,
            crate::types::Key::VolumeDown,
            crate::types::Key::Power,
            crate::types::Key::Menu,
            crate::types::Key::Search,
        ] {
            let encoded = Frame::key(key).encode();
            assert_eq!(encoded[0], FrameTag::KeyEvent as u8);
            match Frame::decode(&encoded) {
                Some(Frame::KeyEvent(decoded)) => assert_eq!(decoded, key),
                other => panic!("expected KeyEvent, got {other:?}"),
            }
        }
        assert!(Frame::decode(&[FrameTag::KeyEvent as u8, 99]).is_none());
    }

    #[test]
    fn key_wire_codes_are_stable() {
        use crate::types::Key;
        let cases = [
            (Key::Back, 0u8),
            (Key::Home, 1),
            (Key::Recents, 2),
            (Key::VolumeUp, 3),
            (Key::VolumeDown, 4),
            (Key::Power, 5),
            (Key::Menu, 6),
            (Key::Search, 7),
        ];
        for (key, code) in cases {
            assert_eq!(
                Frame::key(key).encode(),
                vec![FrameTag::KeyEvent as u8, code]
            );
            assert!(matches!(
                Frame::decode(&[FrameTag::KeyEvent as u8, code]),
                Some(Frame::KeyEvent(decoded)) if decoded == key
            ));
        }
        assert!(Frame::decode(&[FrameTag::KeyEvent as u8]).is_none());
    }

    #[test]
    fn keyframe_req_frame() {
        let frame = Frame::keyframe_req();
        let encoded = frame.encode();
        assert_eq!(encoded.len(), 1);
        let decoded = Frame::decode(&encoded).unwrap();
        assert!(matches!(decoded, Frame::KeyframeReq));
    }

    #[test]
    fn text_input_roundtrip_preserves_utf8() {
        let text = "Merhaba 👋 | a&b 'quoted'";
        let encoded = Frame::text_input(text).encode();
        assert_eq!(encoded[0], FrameTag::TextInput as u8);
        assert_eq!(&encoded[1..], text.as_bytes());
        match Frame::decode(&encoded) {
            Some(Frame::TextInput(decoded)) => assert_eq!(decoded, text),
            other => panic!("expected TextInput, got {other:?}"),
        }
    }

    #[test]
    fn text_input_rejects_empty_invalid_and_oversized() {
        assert!(Frame::decode(&[FrameTag::TextInput as u8]).is_none());
        assert!(Frame::decode(&[FrameTag::TextInput as u8, 0xff, 0xfe]).is_none());
        let oversized = "a".repeat(MAX_TEXT_INPUT_BYTES + 1);
        let encoded = Frame::text_input(oversized).encode();
        assert_eq!(encoded, vec![FrameTag::TextInput as u8]);
        assert!(Frame::decode(&encoded).is_none());
        let max = "b".repeat(MAX_TEXT_INPUT_BYTES);
        let encoded = Frame::text_input(max.clone()).encode();
        assert!(matches!(
            Frame::decode(&encoded),
            Some(Frame::TextInput(decoded)) if decoded == max
        ));
    }

    #[test]
    fn app_command_roundtrip_launch_and_terminate() {
        use crate::types::AppAction;
        let launch = Frame::app_launch("com.apple.mobilesafari");
        let encoded = launch.encode();
        assert_eq!(encoded[0], FrameTag::AppCommand as u8);
        assert_eq!(encoded[1], 0);
        match Frame::decode(&encoded) {
            Some(Frame::AppCommand { action, bundle_id }) => {
                assert_eq!(action, AppAction::Launch);
                assert_eq!(bundle_id, "com.apple.mobilesafari");
            }
            other => panic!("expected AppCommand, got {other:?}"),
        }

        let terminate = Frame::app_terminate("com.apple.Preferences");
        match Frame::decode(&terminate.encode()) {
            Some(Frame::AppCommand { action, bundle_id }) => {
                assert_eq!(action, AppAction::Terminate);
                assert_eq!(bundle_id, "com.apple.Preferences");
            }
            other => panic!("expected AppCommand, got {other:?}"),
        }
    }

    #[test]
    fn app_command_rejects_invalid_actions_and_bundle_ids() {
        for bad in [
            "",
            "-n",
            "..",
            "has space",
            "bad/slash",
            "caf\u{e9}",
            &"a".repeat(MAX_BUNDLE_ID_BYTES + 1),
        ] {
            let encoded = Frame::app_launch(bad).encode();
            assert_eq!(encoded, vec![FrameTag::AppCommand as u8], "{bad:?}");
            assert!(Frame::decode(&encoded).is_none(), "{bad:?}");
        }
        let max = "a".repeat(MAX_BUNDLE_ID_BYTES);
        let encoded = Frame::app_launch(max.clone()).encode();
        assert!(matches!(
            Frame::decode(&encoded),
            Some(Frame::AppCommand { bundle_id, .. }) if bundle_id == max
        ));
        assert!(Frame::decode(&[FrameTag::AppCommand as u8]).is_none());
        assert!(Frame::decode(&[FrameTag::AppCommand as u8, 0]).is_none());
        assert!(Frame::decode(&[FrameTag::AppCommand as u8, 9, b'c']).is_none());
        assert!(Frame::decode(&[FrameTag::AppCommand as u8, 0, b'a', b' ', b'b']).is_none());
    }

    #[test]
    fn device_log_roundtrip_and_limits() {
        let line = "Dec 15 15:23:16 iPhone app[42] <Error>: merhaba 👋";
        let encoded = Frame::device_log(line).encode();
        assert_eq!(encoded[0], FrameTag::DeviceLog as u8);
        match Frame::decode(&encoded) {
            Some(Frame::DeviceLog(decoded)) => assert_eq!(decoded, line),
            other => panic!("expected DeviceLog, got {other:?}"),
        }
        let max = "x".repeat(MAX_LOG_LINE_BYTES);
        assert!(matches!(
            Frame::decode(&Frame::device_log(max.clone()).encode()),
            Some(Frame::DeviceLog(decoded)) if decoded == max
        ));
        let oversized = Frame::device_log("y".repeat(MAX_LOG_LINE_BYTES + 1)).encode();
        assert_eq!(oversized, vec![FrameTag::DeviceLog as u8]);
        assert!(Frame::decode(&oversized).is_none());
        assert!(Frame::decode(&[FrameTag::DeviceLog as u8]).is_none());
        assert!(Frame::decode(&[FrameTag::DeviceLog as u8, 0xff]).is_none());
    }

    #[test]
    fn unknown_tag_rejected() {
        assert!(Frame::decode(&[0xFF]).is_none());
    }
}
