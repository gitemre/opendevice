//! Keepalive + offline reaper (A5).
//!
//! Every `ping_interval` the server pings every known non-offline device and
//! then flags devices whose `last_seen` is older than `offline_after` as
//! `Offline`, releasing any session they held and telling the (possibly
//! half-open) socket to close.

use std::{sync::Arc, time::Duration};

use device_farm_protocol::types::{ControlMsg, DeviceStatus};
use tokio::task::JoinHandle;

use crate::state::{Hub, ServerCmd, now_millis};

/// Default server → device ping period.
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
/// Default silence after which a device is considered offline.
pub const DEFAULT_OFFLINE_AFTER: Duration = Duration::from_secs(45);

/// Reaper timing configuration (tests inject short durations).
#[derive(Debug, Clone, Copy)]
pub struct ReaperConfig {
    pub ping_interval: Duration,
    pub offline_after: Duration,
}

impl Default for ReaperConfig {
    fn default() -> Self {
        Self {
            ping_interval: DEFAULT_PING_INTERVAL,
            offline_after: DEFAULT_OFFLINE_AFTER,
        }
    }
}

/// Spawn the periodic keepalive/reap task.
pub fn spawn(hub: Arc<Hub>, config: ReaperConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(config.ping_interval);
        let offline_ms = config.offline_after.as_millis() as i64;
        loop {
            ticker.tick().await;
            ping_all(&hub);
            let reaped = reap_once(&hub, now_millis(), offline_ms);
            if !reaped.is_empty() {
                tracing::warn!(devices = ?reaped, "reaped silent devices");
            }
        }
    })
}

/// Send one keepalive ping to every device that is not already `Offline`.
pub fn ping_all(hub: &Hub) {
    for device in hub.list_devices() {
        if device.status == DeviceStatus::Offline {
            continue;
        }
        if let Some(tx) = hub.control_sender(&device.id) {
            let _ = tx.try_send(ServerCmd::Control(ControlMsg::Ping));
        }
    }
}

/// One reaper pass. Marks devices silent for longer than `offline_after_ms`
/// as `Offline`, releases their sessions, and asks their sockets to close.
/// Returns the ids that were marked offline.
pub fn reap_once(hub: &Hub, now_ms: i64, offline_after_ms: i64) -> Vec<String> {
    let mut reaped = Vec::new();

    for (id, conn_id) in hub.stale_devices(now_ms, offline_after_ms) {
        // A reconnect between snapshot and mark wins; do not touch the new
        // connection or its session.
        if !hub.mark_offline_if(&id, conn_id) {
            continue;
        }
        tracing::warn!(device_id = %id, "offline; session released");
        if let Some(tx) = hub.control_sender(&id) {
            let _ = tx.try_send(ServerCmd::Shutdown);
        }
        reaped.push(id);
    }
    reaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DEFAULT_SCREEN_HEIGHT, DEFAULT_SCREEN_WIDTH, DeviceEntry};
    use device_farm_protocol::types::{DeviceInfo, Platform};
    use uuid::Uuid;

    fn device_info(id: &str, last_seen: i64) -> DeviceInfo {
        DeviceInfo {
            id: id.to_string(),
            name: format!("device-{id}"),
            platform: Platform::Android,
            model: None,
            os_version: None,
            serial: "unknown".to_string(),
            status: DeviceStatus::Idle,
            screen_width: DEFAULT_SCREEN_WIDTH,
            screen_height: DEFAULT_SCREEN_HEIGHT,
            density_dpi: None,
            battery_level: None,
            temperature_celsius: None,
            connected_at: last_seen,
            last_seen,
        }
    }

    #[test]
    fn silent_device_marked_offline_and_session_released() {
        let hub = Hub::new();
        let now = now_millis();
        let mut entry = DeviceEntry::new(device_info("silent-1", now - 60_000));
        entry.conn_id = Uuid::new_v4();
        hub.register_device(entry);
        assert!(
            hub.acquire_session("silent-1", "sess-1".into(), None)
                .is_some()
        );

        let reaped = reap_once(&hub, now, 45_000);
        assert_eq!(reaped, vec!["silent-1".to_string()]);
        assert_eq!(
            hub.get_device("silent-1").unwrap().status,
            DeviceStatus::Offline
        );
        assert!(hub.list_sessions().is_empty());
    }

    #[test]
    fn fresh_device_is_not_reaped() {
        let hub = Hub::new();
        let now = now_millis();
        hub.register_device(DeviceEntry::new(device_info("fresh-1", now - 1_000)));

        assert!(reap_once(&hub, now, 45_000).is_empty());
        assert_eq!(
            hub.get_device("fresh-1").unwrap().status,
            DeviceStatus::Idle
        );
    }

    #[test]
    fn already_offline_device_is_not_reaped_twice() {
        let hub = Hub::new();
        let now = now_millis();
        hub.register_device(DeviceEntry::new(device_info("off-1", now - 60_000)));
        assert_eq!(reap_once(&hub, now, 45_000), vec!["off-1".to_string()]);
        assert!(reap_once(&hub, now, 45_000).is_empty());
    }
}
