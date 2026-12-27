//! Agent configuration (server URL, identity, screen, reconnect timing).

use std::time::Duration;

use device_farm_protocol::types::{ControlMsg, Platform};

/// Everything the agent needs to register and stream.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub server_url: String,
    pub device_id: String,
    pub name: String,
    pub platform: Platform,
    pub model: Option<String>,
    pub os_version: Option<String>,
    pub serial: Option<String>,
    pub screen_width: u32,
    pub screen_height: u32,
    pub density_dpi: Option<u16>,
    pub reconnect_initial: Duration,
    pub reconnect_max: Duration,
    pub telemetry_interval: Duration,
}

impl AgentConfig {
    /// Sensible defaults; override fields as needed.
    pub fn new(
        server_url: impl Into<String>,
        device_id: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            server_url: server_url.into(),
            device_id: device_id.into(),
            name: name.into(),
            platform: Platform::Android,
            model: None,
            os_version: None,
            serial: None,
            screen_width: 1080,
            screen_height: 2400,
            density_dpi: None,
            reconnect_initial: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(4),
            telemetry_interval: Duration::from_secs(5),
        }
    }

    /// `Register` control message carrying all known metadata (B1/D5).
    pub fn register_msg(&self) -> ControlMsg {
        ControlMsg::Register {
            device_id: self.device_id.clone(),
            name: self.name.clone(),
            platform: self.platform,
            model: self.model.clone(),
            os_version: self.os_version.clone(),
            serial: self.serial.clone(),
            screen_width: Some(self.screen_width),
            screen_height: Some(self.screen_height),
            density_dpi: self.density_dpi,
        }
    }
}
