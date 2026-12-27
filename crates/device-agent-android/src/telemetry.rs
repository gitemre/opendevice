//! Periodic device telemetry. Host prototype uses synthetic values; the Android
//! JNI layer updates the latest snapshot from BatteryManager.

use std::sync::{Arc, Mutex};

use device_farm_protocol::Frame;

use crate::config::AgentConfig;

/// Latest measured device battery/temperature values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TelemetrySnapshot {
    pub battery_level: Option<f32>,
    pub temperature_celsius: Option<f32>,
}

/// Shared latest telemetry snapshot. Clones point at the same state.
#[derive(Debug, Clone, Default)]
pub struct TelemetryState {
    latest: Arc<Mutex<Option<TelemetrySnapshot>>>,
}

impl TelemetryState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store measured battery level (0.0–1.0) and temperature (°C).
    /// Rejects non-finite/out-of-range values without clobbering the last one.
    pub fn update(&self, battery_level: f32, temperature_celsius: f32) -> bool {
        self.update_parts(Some(battery_level), Some(temperature_celsius))
    }

    /// Store measured values when only some sensors are available (for example
    /// iOS battery level without a readable temperature). At least one value is
    /// required; any provided value must be valid or nothing is updated.
    pub fn update_parts(
        &self,
        battery_level: Option<f32>,
        temperature_celsius: Option<f32>,
    ) -> bool {
        if battery_level.is_none() && temperature_celsius.is_none() {
            return false;
        }
        if let Some(battery) = battery_level
            && (!battery.is_finite() || !(0.0..=1.0).contains(&battery))
        {
            return false;
        }
        if let Some(temperature) = temperature_celsius
            && (!temperature.is_finite() || !(-50.0..=150.0).contains(&temperature))
        {
            return false;
        }
        let mut guard = self
            .latest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(TelemetrySnapshot {
            battery_level,
            temperature_celsius,
        });
        true
    }

    pub fn snapshot(&self) -> Option<TelemetrySnapshot> {
        *self
            .latest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Build the telemetry frame: measured values when available, else synthetic.
    pub fn frame(&self, config: &AgentConfig) -> Frame {
        match self.snapshot() {
            Some(sample) => Frame::telemetry(
                config.device_id.clone(),
                sample.battery_level,
                sample.temperature_celsius,
                None,
            ),
            None => synthetic_frame(config),
        }
    }
}

/// Synthetic telemetry frame (battery 0.77, 31.0 °C).
pub fn synthetic_frame(config: &AgentConfig) -> Frame {
    Frame::telemetry(config.device_id.clone(), Some(0.77), Some(31.0), None)
}

/// Parse `go-ios batterycheck` JSON into a normalized 0.0–1.0 battery level.
pub fn parse_go_ios_battery_level(json: &str) -> Option<f32> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let percent = value.get("BatteryCurrentCapacity")?.as_f64()?;
    if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
        return None;
    }
    Some((percent / 100.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded_values(frame: Frame) -> (Option<f32>, Option<f32>, Option<u32>) {
        let bytes = frame.encode();
        match Frame::decode(&bytes).expect("encode/decode telemetry") {
            Frame::TelemetryFrame(t) => (t.battery_level, t.temperature_celsius, t.fps_streaming),
            other => panic!("expected telemetry frame, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_synthetic_until_updated() {
        let state = TelemetryState::new();
        let config = AgentConfig::new("ws://127.0.0.1:8080/ws/devices", "dev-1", "Device");
        let (battery, temp, fps) = decoded_values(state.frame(&config));
        assert_eq!(battery, Some(0.77));
        assert_eq!(temp, Some(31.0));
        assert_eq!(fps, None);
    }

    #[test]
    fn update_publishes_snapshot_to_all_clones() {
        let state = TelemetryState::new();
        let clone = state.clone();
        assert!(state.update(0.42, 35.5));
        let snapshot = clone.snapshot().expect("snapshot");
        assert_eq!(snapshot.battery_level, Some(0.42));
        assert_eq!(snapshot.temperature_celsius, Some(35.5));
        let config = AgentConfig::new("ws://127.0.0.1:8080/ws/devices", "dev-1", "Device");
        let (battery, temp, fps) = decoded_values(clone.frame(&config));
        assert_eq!(battery, Some(0.42));
        assert_eq!(temp, Some(35.5));
        assert_eq!(fps, None);
    }

    #[test]
    fn rejects_invalid_values_without_clobbering() {
        let state = TelemetryState::new();
        assert!(state.update(0.5, 30.0));
        assert!(!state.update(f32::NAN, 30.0));
        assert!(!state.update(0.5, f32::INFINITY));
        assert!(!state.update(-0.01, 30.0));
        assert!(!state.update(1.01, 30.0));
        assert!(!state.update(0.5, -51.0));
        assert!(!state.update(0.6, 151.0));
        let snapshot = state.snapshot().expect("previous valid snapshot kept");
        assert_eq!(snapshot.battery_level, Some(0.5));
        assert_eq!(snapshot.temperature_celsius, Some(30.0));
    }

    #[test]
    fn partial_update_publishes_battery_without_temperature() {
        let state = TelemetryState::new();
        assert!(state.update_parts(Some(0.96), None));
        let snapshot = state.snapshot().expect("snapshot");
        assert_eq!(snapshot.battery_level, Some(0.96));
        assert_eq!(snapshot.temperature_celsius, None);
        let config = AgentConfig::new("ws://127.0.0.1:8080/ws/devices", "dev-1", "Device");
        let (battery, temp, _) = decoded_values(state.frame(&config));
        assert_eq!(battery, Some(0.96));
        assert_eq!(temp, None);
    }

    #[test]
    fn partial_update_supports_temperature_only() {
        let state = TelemetryState::new();
        assert!(state.update_parts(None, Some(30.0)));
        let snapshot = state.snapshot().expect("snapshot");
        assert_eq!(snapshot.battery_level, None);
        assert_eq!(snapshot.temperature_celsius, Some(30.0));
        let config = AgentConfig::new("ws://127.0.0.1:8080/ws/devices", "dev-1", "Device");
        let (battery, temp, _) = decoded_values(state.frame(&config));
        assert_eq!(battery, None);
        assert_eq!(temp, Some(30.0));
    }

    #[test]
    fn partial_update_rejects_missing_or_invalid_values() {
        let state = TelemetryState::new();
        assert!(!state.update_parts(None, None));
        assert!(!state.update_parts(Some(f32::NAN), None));
        assert!(!state.update_parts(Some(1.5), None));
        assert!(!state.update_parts(None, Some(-60.0)));
        assert!(state.snapshot().is_none());

        assert!(state.update(0.5, 30.0));
        assert!(!state.update_parts(Some(0.6), Some(f32::INFINITY)));
        let snapshot = state.snapshot().expect("previous valid snapshot kept");
        assert_eq!(snapshot.battery_level, Some(0.5));
        assert_eq!(snapshot.temperature_celsius, Some(30.0));
    }

    #[test]
    fn parses_go_ios_batterycheck_json() {
        let json = r#"{"BatteryCurrentCapacity":96,"BatteryIsCharging":true,"HasBattery":true}"#;
        let level = parse_go_ios_battery_level(json).expect("battery level");
        assert!((level - 0.96).abs() < 1e-6);
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":0}"#),
            Some(0.0)
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":100}"#),
            Some(1.0)
        );
        let float_level = parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":97.5}"#)
            .expect("float battery level");
        assert!((float_level - 0.975).abs() < 1e-6);
        assert_eq!(
            parse_go_ios_battery_level("{\"BatteryCurrentCapacity\": 50}\n "),
            Some(0.5)
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":101}"#),
            None
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":-1}"#),
            None
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":"96"}"#),
            None
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":null}"#),
            None
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":true}"#),
            None
        );
        assert_eq!(
            parse_go_ios_battery_level(r#"{"BatteryCurrentCapacity":1e309}"#),
            None
        );
        assert_eq!(parse_go_ios_battery_level(r#"{"Other":96}"#), None);
        assert_eq!(parse_go_ios_battery_level("not json"), None);
    }

    #[test]
    fn recovers_from_poisoned_mutex() {
        let state = TelemetryState::new();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.latest.lock().expect("lock telemetry state");
            panic!("poison telemetry lock");
        }));
        assert!(poisoned.is_err());
        assert!(state.update(0.42, 36.5));
        let snapshot = state.snapshot().expect("snapshot after poison");
        assert_eq!(snapshot.battery_level, Some(0.42));
        assert_eq!(snapshot.temperature_celsius, Some(36.5));
        let config = AgentConfig::new("ws://127.0.0.1:8080/ws/devices", "dev-1", "Device");
        let (battery, temp, _) = decoded_values(state.frame(&config));
        assert_eq!(battery, Some(0.42));
        assert_eq!(temp, Some(36.5));
    }
}
