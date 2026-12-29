//! Dev fixtures: deterministic scenes rendered headlessly.

use super::*;

/// Deterministic fixture for headless snapshots: LAN devices (one in control
/// mode), one relay tile and a filled pairing form. Relay tiles take the tile
/// budget first, so the offline iPad is the LAN device that falls off.
pub(super) fn scene_demo(s: &mut State) {
    fn device(
        id: &str,
        name: &str,
        platform: Platform,
        status: DeviceStatus,
        (w, h): (u32, u32),
        battery: Option<f32>,
    ) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: name.into(),
            platform,
            model: None,
            os_version: None,
            serial: id.into(),
            status,
            screen_width: w,
            screen_height: h,
            density_dpi: None,
            battery_level: battery,
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        }
    }
    s.devices = vec![
        device(
            "pixel-8",
            "Pixel 8",
            Platform::Android,
            DeviceStatus::Idle,
            (1080, 2400),
            Some(0.82),
        ),
        device(
            "iphone-12",
            "iPhone 12",
            Platform::Ios,
            DeviceStatus::Busy,
            (390, 844),
            Some(0.31),
        ),
        device(
            "emulator-5554",
            "Android emulator",
            Platform::EmulatorAndroid,
            DeviceStatus::Idle,
            (720, 1280),
            None,
        ),
        device(
            "ipad-air",
            "iPad Air",
            Platform::Ios,
            DeviceStatus::Offline,
            (820, 1180),
            None,
        ),
    ];
    // One tile in control mode, so headless snapshots cover the key row and
    // the text field too.
    let mut dev = DevState::default();
    dev.values.insert("show_touches".into(), Some("1".into()));
    dev.values
        .insert("pointer_location".into(), Some("0".into()));
    dev.values
        .insert("window_animation_scale".into(), Some("0".into()));
    dev.values
        .insert("display_density".into(), Some("420".into()));
    dev.values.insert("adb_enabled".into(), Some("1".into()));
    dev.message = Some("read 11 settings".into());
    dev.ok = Some(true);
    s.preview_states.insert(
        "pixel-8".into(),
        TilePreview {
            state: PreviewState {
                status: PreviewStatus::Live,
                screen: Some((1080, 2400)),
                coded: None,
                frames: 3,
                decoded: 3,
                sample: None,
                decode_error: None,
                last_log: None,
                logs: std::collections::VecDeque::new(),
                dropped_input: 0,
                transport: relay::RelayTransport::Relay,
                remote_name: None,
                dev,
                hint: None,
                autotap_flash: false,
            },
            session: TileSession::Lan {
                control: ControlState::Active,
            },
            surface: None,
        },
    );
    // The controlled tile also has its Dev panel open, so the snapshot covers
    // the catalog rows and the preset/reset/apply actions. One row carries an
    // unapplied pick, showing the pending (accent) chip state.
    s.controls.insert("pixel-8".into(), {
        let mut control = TileControl::default();
        control.dev.open();
        control
            .dev
            .pending_mut()
            .insert("show_touches".to_string(), "0".to_string());
        control
    });
    // One relay-backed tile with a live session, plus a filled pairing form so
    // the snapshot covers it. The code is a `SecretInput`: the tree shows the
    // mask bullets, never these characters.
    let device = relay_device("ws://127.0.0.1:8080", "relaydemo234567a");
    s.preview_states.insert(
        device.id.clone(),
        TilePreview {
            state: PreviewState {
                status: PreviewStatus::Live,
                screen: Some((1170, 2532)),
                coded: None,
                frames: 2,
                decoded: 2,
                sample: None,
                decode_error: None,
                last_log: None,
                logs: std::collections::VecDeque::new(),
                dropped_input: 0,
                transport: relay::RelayTransport::Relay,
                remote_name: None,
                dev: DevState::default(),
                hint: None,
                autotap_flash: false,
            },
            session: TileSession::Relay {
                phase: RelayPhase::Active,
                control: ControlState::Off,
            },
            surface: None,
        },
    );
    s.relays.insert(device.id.clone(), RelayTile { device });
    s.pairing.relay_url = TextEdit::new("ws://127.0.0.1:8080");
    s.pairing.device_id = TextEdit::new("relaydemo234567a");
    s.pairing.code = SecretInput::new("AAAABBBBCCCCDDDD");
    s.server = ServerState::Live;
    s.live = false;
}

/// Focus view: the demo wall with the controlled tile filling the wall area.
pub(super) fn scene_focus(s: &mut State) {
    scene_demo(s);
    s.focused = Some("pixel-8".into());
}

/// A connected iPhone waiting for its developer image.
pub(super) fn scene_preparing_display(s: &mut State) {
    iphone_capture_status(s, PreviewStatus::PreparingDisplay);
}

/// A connected iPhone whose display setup failed.
pub(super) fn scene_capture_error(s: &mut State) {
    iphone_capture_status(s, PreviewStatus::CaptureUnavailable(
        "Could not download or verify the Developer Disk Image. Check internet access to GitHub and retry.".into(),
    ));
}

fn iphone_capture_status(s: &mut State, status: PreviewStatus) {
    scene_demo(s);
    s.focused = Some("iphone-12".into());
    s.preview_states.insert(
        "iphone-12".into(),
        TilePreview {
            surface: Some(rune::NativeSurface::new()),
            state: PreviewState {
                status,
                ..Default::default()
            },
            ..Default::default()
        },
    );
}

/// Worst case: long server names, many duplicates, a maintenance device.
pub(super) fn scene_worst_meta(s: &mut State) {
    scene_demo(s);
    s.servers = vec![
        ServerInfo {
            base_url: "http://127.0.0.1:8080".into(),
            name: Some("aleksandra-wisniewska-kowalczyk-macbook-pro".into()),
        },
        ServerInfo {
            base_url: "http://farm-server.landevicefarm.internal:8080".into(),
            name: Some("farm-server.landevicefarm.internal".into()),
        },
    ];
    for (id, server) in [
        ("pixel-8", "http://127.0.0.1:8080"),
        (
            "iphone-12",
            "http://farm-server.landevicefarm.internal:8080",
        ),
        ("emulator-5554", "http://127.0.0.1:8080"),
    ] {
        s.server_of.insert(id.to_string(), server.to_string());
    }
    s.duplicates = (0..37)
        .map(|i| format!("device-{i:04} on http://farm-server.landevicefarm.internal:8080 (kept on http://127.0.0.1:8080)"))
        .collect();
    if let Some(device) = s.devices.iter_mut().find(|d| d.id == "iphone-12") {
        device.status = DeviceStatus::Maintenance;
        device.name = "Aleksandra Wiśniewska-Kowalczyk's iPhone 12 Pro Max".into();
    }
}

/// Worst case: a long id/name, out-of-range telemetry, a noisy stream and a
/// relay that ended with a long reason.
pub(super) fn scene_worst_tile(s: &mut State) {
    scene_demo(s);
    s.focused = Some("pixel-8".into());
    if let Some(device) = s.devices.iter_mut().find(|d| d.id == "emulator-5554") {
        device.id = "9f8e7d6c-5b4a-4c3d-8e2f-1a0b9c8d7e6f".into();
        device.name = "Aleksandra Wiśniewska-Kowalczyk's Pixel 8 Pro (work)".into();
        device.battery_level = Some(1.5);
        device.status = DeviceStatus::Maintenance;
    }
    if let Some(preview) = s.preview_states.get_mut("pixel-8") {
        preview.state.hint = Some(EncoderHint {
            target_bitrate_bps: 30_000,
            max_fps: 65_535,
            force_idr: false,
            fps_applied: true,
            bitrate_applied: false,
            reason: HintReason::Startup,
        });
        preview.state.decode_error = Some(
            "VTDecompressionSessionDecodeFrame failed: -12909 (kVTVideoDecoderBadDataErr)".into(),
        );
        preview.state.dropped_input = 12_345;
        preview.state.last_log = Some(
            "capture: dropped 42 frames while the encoder was busy; falling back to 30 fps".into(),
        );
    }
    if let Some(preview) = s.preview_states.get_mut("relaydemo234567a")
        && let Some(phase) = preview.relay_mut()
    {
        *phase = RelayPhase::Ended(
            "relay unreachable: failed to lookup address information: nodename nor servname provided, or not known"
                .into(),
        );
    }
}

/// Worst case: long adb values, an unreadable value, a long error message and
/// pending picks in an open Dev panel.
pub(super) fn scene_worst_dev(s: &mut State) {
    scene_demo(s);
    s.focused = Some("pixel-8".into());
    s.reveal_inspector(true);
    s.use_tab = UseTab::Dev;
    if let Some(preview) = s.preview_states.get_mut("pixel-8") {
        preview.state.dev.values.insert(
            "display_density".into(),
            Some("Physical density: 420\nOverride density: 420".into()),
        );
        preview
            .state
            .dev
            .values
            .insert("font_scale".into(), Some("1.3000001".into()));
        preview
            .state
            .dev
            .values
            .insert("window_animation_scale".into(), Some("10.0".into()));
        preview.state.dev.values.insert("stay_awake".into(), None);
        preview.state.dev.message = Some(
            "display_density: adb exited with 1: error: device offline; showing the last known values"
                .into(),
        );
        preview.state.dev.ok = Some(false);
    }
    if let Some(control) = s.controls.get_mut("pixel-8") {
        control.dev.open();
        control
            .dev
            .pending_mut()
            .insert("show_touches".into(), "1".into());
        control
            .dev
            .pending_mut()
            .insert("pointer_location".into(), "1".into());
    }
}

/// Worst case: a long relay URL, an invalid device id and a long error.
pub(super) fn scene_worst_pair(s: &mut State) {
    scene_demo(s);
    s.pairing_open = true;
    s.pairing.show_advanced = true;
    s.pairing.code = SecretInput::new("AAAABBBBCCCCDDDD");
    s.pairing.relay_url = TextEdit::new(
        "wss://relay.landevicefarm.internal.example.com:8443/very/long/path/for/pairing",
    );
    s.pairing.device_id = TextEdit::new("invalid-device-id");
    s.pairing.error = Some(
        "wall full (4 tiles) - disconnect a relay first, or pair the device on another server"
            .into(),
    );
}

/// First-time user onboarding scene: live local server, zero devices attached,
/// and one missing prerequisite (`adb`) to showcase copyable setup guidance.
pub(super) fn scene_first_run(s: &mut State) {
    s.devices.clear();
    s.servers.clear();
    s.server_of.clear();
    s.duplicates.clear();
    s.relays.clear();
    s.preview_states.clear();
    s.controls.clear();
    s.pairing = PairingForm::default();
    s.focused = None;
    s.server = ServerState::Live;
    s.sharing = Some(devices::SharingState {
        shared: false,
        server_id: "first-run".into(),
        server_name: "My Mac".into(),
        lan_address: Some("192.168.1.101".into()),
    });
    s.readiness = readiness::HostReadiness {
        checked: true,
        items: vec![
            readiness::ReadinessItem {
                label: "iOS USB",
                ok: true,
                detail: "Tap Trust & enable Developer Mode on iPhone".into(),
                hint: None,
                hint_is_command: false,
            },
            readiness::ReadinessItem {
                label: "Android USB",
                ok: false,
                detail: "adb (Android Platform Tools) not installed".into(),
                hint: Some("brew install --cask android-platform-tools".into()),
                hint_is_command: true,
            },
            readiness::ReadinessItem {
                label: "Direct P2P",
                ok: true,
                detail: "Zero-server 9-digit sharing ready".into(),
                hint: None,
                hint_is_command: false,
            },
        ],
    };
    s.live = false;
}

/// Report a Problem modal preview scene.
pub(super) fn scene_report(s: &mut State) {
    scene_first_run(s);
    s.report_open = true;
}

/// Worst case: nothing reachable, a long base URL and several server errors.
pub(super) fn scene_worst_empty(s: &mut State) {
    s.devices.clear();
    s.servers.clear();
    s.server_of.clear();
    s.duplicates.clear();
    s.relays.clear();
    s.preview_states.clear();
    s.controls.clear();
    s.pairing = PairingForm::default();
    s.focused = None;
    s.base_url = "http://farm-server.landevicefarm.internal.example.com:8080".into();
    s.server = ServerState::Unreachable(
        "connection refused (os error 61); timed out after 5000 ms; tls: certificate verify failed"
            .into(),
    );
    s.live = false;
}

/// Worst case: 1.284 devices, the first four offline, and a relay tile.
pub(super) fn scene_worst_many(s: &mut State) {
    scene_demo(s);
    s.devices = (0..1284)
        .map(|i| DeviceInfo {
            id: format!("device-{i:04}"),
            name: format!("Farm device {}", i + 1),
            platform: if i % 2 == 0 {
                Platform::Android
            } else {
                Platform::Ios
            },
            model: None,
            os_version: None,
            serial: format!("serial-{i:04}"),
            status: if i < 4 {
                DeviceStatus::Offline
            } else {
                DeviceStatus::Idle
            },
            screen_width: 1080,
            screen_height: 2400,
            density_dpi: None,
            battery_level: Some(0.5),
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        })
        .collect();
    s.controls.clear();
    s.preview_states.retain(|id, _| s.relays.contains_key(id));
}

/// Synthetic device entry for a relay tile: the relay has no discovery, so
/// metadata comes from the operator config and `StreamInfo`/telemetry.
pub(super) fn relay_device(relay_url: &str, device_id: &str) -> DeviceInfo {
    DeviceInfo {
        id: device_id.to_string(),
        name: format!("Relay · {device_id}"),
        platform: Platform::Ios,
        model: None,
        os_version: None,
        serial: relay_url.to_string(),
        status: DeviceStatus::Idle,
        screen_width: 0,
        screen_height: 0,
        density_dpi: None,
        battery_level: None,
        temperature_celsius: None,
        connected_at: 0,
        last_seen: 0,
    }
}
