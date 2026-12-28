//! Core protocol types: device metadata, session state, telemetry.

use serde::{Deserialize, Serialize};

/// A physical (or virtual) device registered in the farm.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,                 // UUID v4
    pub name: String,               // "Pixel 8 Pro", "iPhone 15"
    pub platform: Platform,         // Android | iOS | Emulator
    pub model: Option<String>,      // ro.product.model
    pub os_version: Option<String>, // ro.build.version.release / ProductVersion
    pub serial: String,             // adb serial or UDID
    pub status: DeviceStatus,       // Idle | Busy | Maintenance | Offline
    pub screen_width: u32,          // native pixels
    pub screen_height: u32,
    pub density_dpi: Option<u16>,   // for coordinate normalization
    pub battery_level: Option<f32>, // 0.0 - 1.0
    pub temperature_celsius: Option<f32>,
    pub connected_at: i64, // unix millis
    pub last_seen: i64,    // unix millis (heartbeat)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    Android,
    Ios,
    EmulatorAndroid,
    EmulatorIos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceStatus {
    Idle,        // available for acquisition
    Busy,        // acquired by a session
    Maintenance, // offline / servicing
    Offline,     // not reachable (discovery lost)
}

/// A remote-control session: one user ↔ one device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,            // UUID v4
    pub device_id: String,     // which device
    pub owner: Option<String>, // username / token identity
    pub started_at: i64,       // unix millis
    pub last_activity: i64,    // unix millis (input or stream activity)
}

/// Device telemetry pushed periodically by the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Telemetry {
    pub device_id: String,
    pub battery_level: Option<f32>, // 0.0 - 1.0
    pub temperature_celsius: Option<f32>,
    pub screen_width: u32,
    pub screen_height: u32,
    pub fps_streaming: Option<u32>, // measured encoder FPS (if streaming)
    pub timestamp: i64,             // unix millis
}

/// Input event sent from user → device. Coordinates are normalized 0..1 so the
/// same protocol works across different screen densities/resolutions.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct InputEvent {
    pub kind: InputKind,
    pub x: f32, // 0.0 - 1.0 (normalized)
    pub y: f32, // 0.0 - 1.0 (normalized)
    /// Pointer id for multi-touch; -1 when unused.
    pub pointer_id: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputKind {
    Down, // finger / mouse press
    Move, // drag move
    Up,   // release
    Tap,  // synthesized tap (down+up) — convenience for simple taps
    Key,  // hardware key event
}

/// Hardware keys that can be injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Key {
    Back,
    Home,
    Recents,
    VolumeUp,
    VolumeDown,
    Power,
    Menu,
    Search,
}

impl Key {
    /// Stable wire code (independent of Android keycodes).
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Back => 0,
            Self::Home => 1,
            Self::Recents => 2,
            Self::VolumeUp => 3,
            Self::VolumeDown => 4,
            Self::Power => 5,
            Self::Menu => 6,
            Self::Search => 7,
        }
    }

    pub fn from_u8(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Back,
            1 => Self::Home,
            2 => Self::Recents,
            3 => Self::VolumeUp,
            4 => Self::VolumeDown,
            5 => Self::Power,
            6 => Self::Menu,
            7 => Self::Search,
            _ => return None,
        })
    }
}

/// App lifecycle command sent from viewer to device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Launch,
    Terminate,
}

impl AppAction {
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Launch => 0,
            Self::Terminate => 1,
        }
    }

    pub fn from_u8(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Launch,
            1 => Self::Terminate,
            _ => return None,
        })
    }
}

/// One viewer-driven action on the whitelisted developer settings catalog
/// (`dev_settings::CATALOG`). The agent validates every key and value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DevSettingAction {
    /// Read every catalog entry's current value.
    Read,
    /// Write one catalog entry.
    Set { key: String, value: String },
    /// Apply the QA preset (animations off, taps visible, stay awake).
    QaPreset,
    /// Restore the catalog defaults (including `wm density reset`).
    Reset,
}

/// One catalog entry's current value as reported by the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevSettingValue {
    pub key: String,
    /// Canonical device value; `None` when the entry could not be read.
    pub value: Option<String>,
}

/// Control messages between farm server and device agent (JSON/binary control plane).
///
/// `DevSettingRequest`/`DevSettingResult` are the viewer↔agent developer
/// settings pair; the server relays them only in those directions (a viewer can
/// never send an arbitrary control message to an agent).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMsg {
    /// Agent → Server: hello / registration.
    Register {
        device_id: String,
        name: String,
        platform: Platform,
        // Extended metadata (D5): optional so older agents still decode.
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        os_version: Option<String>,
        #[serde(default)]
        serial: Option<String>,
        #[serde(default)]
        screen_width: Option<u32>,
        #[serde(default)]
        screen_height: Option<u32>,
        #[serde(default)]
        density_dpi: Option<u16>,
    },
    /// Server → Agent: acquire the device for a session (lock it).
    Acquire {
        session_id: String,
    },
    /// Server → Agent: release lock.
    Release {
        session_id: String,
    },
    /// Agent → viewers: automatic iOS developer image setup is in progress.
    PreparingDisplay,
    /// Agent → viewers: capture could not start. Cleared by the first video frame.
    CaptureUnavailable {
        message: String,
    },
    /// Viewer → Agent: read or change whitelisted developer settings.
    DevSettingRequest {
        request_id: u64,
        action: DevSettingAction,
    },
    /// Agent → Viewer: outcome of a request plus the values read afterwards.
    DevSettingResult {
        request_id: u64,
        ok: bool,
        message: String,
        values: Vec<DevSettingValue>,
    },
    /// Viewer → Agent: media-pipeline feedback used by adaptive streaming.
    ///
    /// Sent a few times per second at most; the agent treats every field as
    /// advisory and clamps it. `queue_delay_ms` is the average time a decoded
    /// chunk spent between enqueue and render, i.e. the latency the viewer
    /// actually observed.
    ViewerStats(ViewerStats),
    /// Agent → Viewer: the encoder target the ABR controller settled on.
    /// `fps_applied`/`bitrate_applied` say which parts the backend could
    /// actually enforce, so the viewer never displays a target as if it were
    /// live when the backend only logged it.
    EncoderHint(EncoderHint),
    /// Direct P2P upgrade offer exchanged inside the already-established E2EE
    /// relay channel (so the relay never learns candidate IPs or cert hashes).
    P2pOffer {
        /// UDP `ip:port` candidate endpoints gathered by this peer (STUN
        /// reflexive public endpoint + local non-loopback interface addresses).
        candidates: Vec<String>,
        /// 64-hex-character SHA-256 fingerprint of the Host's ephemeral QUIC
        /// TLS certificate (empty when sent by the Guest).
        #[serde(default)]
        cert_sha256: String,
    },
    /// Host → Guest advisory inside the E2EE channel indicating that media and
    /// control have switched to Direct P2P (`active = true`) or fallen back to
    /// the relay WebSocket (`active = false`).
    P2pSwitch {
        active: bool,
    },
    /// Server → Agent: install an `.apk` (Android) or `.ipa` (iOS) package from
    /// a staged local path onto the connected USB device.
    InstallAppRequest {
        request_id: u64,
        path: String,
        filename: String,
    },
    /// Agent → Server: outcome of an [`ControlMsg::InstallAppRequest`].
    InstallAppResult {
        request_id: u64,
        ok: bool,
        message: String,
    },
    /// Ping/pong keepalive.
    Ping,
    Pong,
}

/// Media-pipeline feedback from the browser viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerStats {
    #[serde(default = "viewer_stats_version")]
    pub version: u8,
    /// Presentation timestamp of the newest rendered frame (µs since stream
    /// start).
    pub last_pts_us: u64,
    /// `VideoDecoder.decodeQueueSize` when the sample was taken.
    pub decode_queue: u16,
    /// Rendered frames per second, scaled by 100.
    pub rendered_fps_x100: u16,
    /// Cumulative number of chunks dropped because the decoder fell behind.
    pub dropped_frames: u32,
    /// Average enqueue→render delay over the sample window (ms).
    pub queue_delay_ms: u16,
}

/// ABR target reported back to the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderHint {
    pub target_bitrate_bps: u32,
    pub max_fps: u16,
    pub force_idr: bool,
    pub fps_applied: bool,
    pub bitrate_applied: bool,
    pub reason: HintReason,
}

/// Why the ABR controller emitted an [`EncoderHint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HintReason {
    /// First hint of a session, before any congestion evidence.
    Startup,
    /// Latency/queue evidence crossed a threshold.
    Congested,
    /// Conditions were good long enough to raise the target again.
    Recovered,
    /// The target is at its configured floor and cannot go lower.
    Floor,
    /// The backend cannot apply the requested change (for example a fixed
    /// scrcpy encoder); the hint is informational only.
    Unsupported,
}

fn viewer_stats_version() -> u8 {
    1
}

/// Connection handshake info sent by the browser client when opening a stream WS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRequest {
    pub device_id: String,
    /// Requested maximum bitrate in bps (0 = server default).
    pub max_bitrate_bps: Option<u64>,
}

/// Server → Browser capability info sent on stream open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamInfo {
    pub device_id: String,
    pub session_id: String,
    pub screen_width: u32,
    pub screen_height: u32,
    /// Video codec of the stream: absent or `"h264"` is the H.264 browser
    /// contract, `"hevc"` marks HEVC passthrough (original access units).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
}

impl DeviceStatus {
    /// Statuses that allow acquisition.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Idle | Self::Offline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_info_without_codec_parses_and_reserializes_unchanged() {
        // Old viewers/agents know nothing about the codec field.
        let legacy =
            r#"{"device_id":"dev-1","session_id":"sess-1","screen_width":390,"screen_height":844}"#;
        let info: StreamInfo = serde_json::from_str(legacy).expect("legacy StreamInfo parses");
        assert_eq!(info.codec, None, "absent codec means the H.264 default");
        // The default stays off the wire so old peers see the old shape.
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(json.get("codec"), None);

        // An explicit "h264" is also accepted and means the same thing.
        let h264: StreamInfo = serde_json::from_str(
            r#"{"device_id":"dev-1","session_id":"sess-1","screen_width":390,"screen_height":844,"codec":"h264"}"#,
        )
        .expect("h264 StreamInfo parses");
        assert_eq!(h264.codec.as_deref(), Some("h264"));
    }

    #[test]
    fn stream_info_carries_the_hevc_codec() {
        let info = StreamInfo {
            device_id: "dev-1".to_string(),
            session_id: "sess-1".to_string(),
            screen_width: 1170,
            screen_height: 2532,
            codec: Some("hevc".to_string()),
        };
        let json = serde_json::to_string(&info).expect("serialize");
        assert!(json.contains(r#""codec":"hevc""#), "{json}");
        let back: StreamInfo = serde_json::from_str(&json).expect("roundtrip");
        assert_eq!(back.codec.as_deref(), Some("hevc"));
    }

    #[test]
    fn p2p_signaling_control_messages_roundtrip() {
        let offer = ControlMsg::P2pOffer {
            candidates: vec!["203.0.113.10:54321".into(), "192.168.1.42:54321".into()],
            cert_sha256: "a".repeat(64),
        };
        let json = serde_json::to_string(&offer).expect("serialize offer");
        let parsed: ControlMsg = serde_json::from_str(&json).expect("parse offer");
        match parsed {
            ControlMsg::P2pOffer {
                candidates,
                cert_sha256,
            } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(cert_sha256.len(), 64);
            }
            other => panic!("expected P2pOffer, got {other:?}"),
        }

        let switch = ControlMsg::P2pSwitch { active: true };
        let json = serde_json::to_string(&switch).expect("serialize switch");
        let parsed: ControlMsg = serde_json::from_str(&json).expect("parse switch");
        assert!(matches!(parsed, ControlMsg::P2pSwitch { active: true }));
    }
}
