//! Status vocabularies: turns session state into clean, human-readable labels
//! and semantic accent roles.

use super::*;

pub(super) fn status_label(status: DeviceStatus) -> (&'static str, usize) {
    match status {
        DeviceStatus::Idle => ("Ready", 4),
        DeviceStatus::Busy => ("In Use", 3),
        DeviceStatus::Maintenance => ("Maintenance", 3),
        DeviceStatus::Offline => ("Offline", 5),
    }
}

pub(super) fn platform_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Android => "Android",
        Platform::Ios => "iOS",
        Platform::EmulatorAndroid => "Emulator",
        Platform::EmulatorIos => "iOS Sim",
    }
}

pub(super) fn display_model(model: Option<&str>) -> Option<&str> {
    model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(device_farm_protocol::display_model_name)
}

pub(super) fn signal_label(preview: Option<&TilePreview>) -> String {
    let Some(preview) = preview else {
        return "No signal".to_string();
    };
    if let Some(err) = &preview.state.decode_error {
        return format!("Decode error: {err}");
    }
    let status = match &preview.state.status {
        PreviewStatus::Connecting(None) => "Connecting…".to_string(),
        PreviewStatus::Connecting(Some(err)) => format!("Reconnecting · {err}"),
        PreviewStatus::PreparingDisplay => "Preparing iPhone…".to_string(),
        PreviewStatus::Waiting => "Waiting for video…".to_string(),
        PreviewStatus::CaptureUnavailable(_) => "Capture unavailable".to_string(),
        PreviewStatus::Live => format!("Live · {} frames", preview.state.decoded),
        PreviewStatus::Ended(reason) => format!("Ended · {reason}"),
    };
    match &preview.state.hint {
        Some(hint) => format!("{status} · {}", hint_summary(hint)),
        None => status,
    }
}

/// Compact ABR target summary.
pub(super) fn hint_summary(hint: &EncoderHint) -> String {
    let applied = match (hint.fps_applied, hint.bitrate_applied) {
        (true, true) => "",
        (false, false) => " (info)",
        _ => " (partial)",
    };
    format!(
        "{:.1} Mbps · {} fps{applied}",
        hint.target_bitrate_bps as f64 / 1_000_000.0,
        hint.max_fps
    )
}

/// Status line for a relay tile.
pub(super) fn relay_label(preview: Option<&TilePreview>) -> String {
    let Some(preview) = preview else {
        return "No session".to_string();
    };
    if let Some(err) = &preview.state.decode_error {
        return format!("Decode error: {err}");
    }
    let mut label = match &preview.state.status {
        PreviewStatus::Connecting(None) => "Connecting…".to_string(),
        PreviewStatus::Connecting(Some(err)) => format!("Reconnecting · {err}"),
        PreviewStatus::PreparingDisplay => "Preparing iPhone…".to_string(),
        PreviewStatus::Waiting => "Waiting for video…".to_string(),
        PreviewStatus::CaptureUnavailable(_) => "Capture unavailable".to_string(),
        PreviewStatus::Live => format!("Live · {} frames", preview.state.decoded),
        PreviewStatus::Ended(reason) => format!("Ended · {reason}"),
    };
    if preview.state.dropped_input > 0 {
        label.push_str(&format!(" · {} input dropped", preview.state.dropped_input));
    }
    if let Some(hint) = &preview.state.hint {
        label.push_str(&format!(" · {}", hint_summary(hint)));
    }
    label
}

pub(super) fn relay_tone(phase: Option<&RelayPhase>, p: Palette) -> Color {
    match phase.unwrap_or(&RelayPhase::None) {
        RelayPhase::None => p.t.text_secondary,
        RelayPhase::Connecting | RelayPhase::Claimed | RelayPhase::Handshaking => p.accent(3),
        RelayPhase::Active => p.accent(4),
        RelayPhase::Ended(_) => p.accent(2),
    }
}

/// Status badge on a relay tile: pairing amber, live emerald, ended red.
pub(super) fn relay_status(phase: Option<&RelayPhase>, p: Palette) -> (&'static str, Color) {
    let label = match phase.unwrap_or(&RelayPhase::None) {
        RelayPhase::None => "Ready",
        RelayPhase::Connecting | RelayPhase::Claimed | RelayPhase::Handshaking => "Pairing",
        RelayPhase::Active => "Live",
        RelayPhase::Ended(_) => "Ended",
    };
    (label, relay_tone(phase, p))
}

/// Scope badge label for a relay tile.
pub(super) fn relay_scope_label(
    phase: &RelayPhase,
    control: Option<&ControlState>,
) -> (&'static str, bool) {
    let controlling = control.is_some_and(ControlState::is_on);
    match phase {
        RelayPhase::None | RelayPhase::Connecting => ("pairing…", false),
        RelayPhase::Claimed | RelayPhase::Handshaking | RelayPhase::Active => {
            if controlling {
                ("control", true)
            } else {
                ("view", false)
            }
        }
        RelayPhase::Ended(_) => ("ended", false),
    }
}
