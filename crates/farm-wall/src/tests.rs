//! Unit tests for the wall state, layout and view helpers.

use super::*;
use rune::SecretVisibility;

#[test]
fn button_kinds_map_onto_the_palette_hierarchy() {
    for p in [
        rune_theme_opencode::kit(true),
        rune_theme_opencode::kit(false),
    ] {
        let primary = button_look(ButtonKind::Primary, false, p);
        assert_eq!(primary.fill, p.c.bg_contrast);
        assert_eq!(primary.ink, p.c.text_contrast);
        assert_eq!(primary.shadows, p.elevation.button_contrast);
        let ghost = button_look(ButtonKind::Ghost, false, p);
        assert_eq!(ghost.fill.a, 0.0);
        assert!(ghost.ring.is_none());
        assert_eq!(ghost.icon, p.c.icon_muted);
        let danger = button_look(ButtonKind::Danger, false, p);
        assert_eq!(danger.ink, p.c.danger.fg);
        assert_eq!(danger.fill, p.c.bg_button_neutral);
        for kind in [ButtonKind::Secondary, ButtonKind::Keycap, ButtonKind::Ghost] {
            let selected = button_look(kind, true, p);
            assert_eq!(selected.ink, p.c.text_base);
            assert!(selected.ring.is_some());
            assert_ne!(selected.fill, button_look(kind, false, p).fill);
        }
        assert_eq!(button_look(ButtonKind::Primary, true, p).fill, primary.fill);
    }
}

#[test]
fn dev_rows_cycle_through_the_catalog() {
    let touches = dev_settings::entry("show_touches").unwrap();
    assert_eq!(next_choice(touches, None), "0");
    assert_eq!(next_choice(touches, Some("0")), "1");
    assert_eq!(next_choice(touches, Some("1")), "0");
    // An unknown/raw reading restarts at the first choice.
    assert_eq!(next_choice(touches, Some("null")), "0");

    let animations = dev_settings::entry("window_animation_scale").unwrap();
    assert_eq!(next_choice(animations, Some("1")), "2");
    assert_eq!(next_choice(animations, Some("2")), "0");
}

#[test]
fn a_control_relay_tile_enables_the_input_ui() {
    let mut s = wall_state();
    let device = relay_device("ws://127.0.0.1:8080", "relay-1");
    s.relays.insert(device.id.clone(), RelayTile { device });
    s.preview_states.insert(
        "relay-1".into(),
        TilePreview {
            session: TileSession::Relay {
                phase: RelayPhase::Active,
                control: ControlState::Active,
            },
            ..TilePreview::default()
        },
    );
    assert!(s.controlling("relay-1"), "control relay attaches input");
    *s.preview_states
        .get_mut("relay-1")
        .expect("tile")
        .control_mut() = ControlState::Off;
    assert!(!s.controlling("relay-1"), "view relay stays read-only");
}

#[test]
fn relay_scope_chip_follows_the_granted_scope() {
    assert_eq!(
        relay_scope_label(&RelayPhase::Connecting, None),
        ("pairing…", false)
    );
    assert_eq!(
        relay_scope_label(&RelayPhase::Claimed, Some(&ControlState::Connecting)),
        ("control", true)
    );
    assert_eq!(
        relay_scope_label(&RelayPhase::Claimed, Some(&ControlState::Off)),
        ("view", false)
    );
    assert_eq!(
        relay_scope_label(&RelayPhase::Active, Some(&ControlState::Active)),
        ("control", true)
    );
    assert_eq!(
        relay_scope_label(&RelayPhase::Active, Some(&ControlState::Off)),
        ("view", false)
    );
    assert_eq!(
        relay_scope_label(
            &RelayPhase::Ended("code used".into()),
            Some(&ControlState::Off)
        ),
        ("ended", false)
    );
}

#[test]
fn relay_tiles_take_priority_in_the_tile_budget() {
    assert_eq!(lan_slots(0), MAX_PREVIEWS);
    assert_eq!(lan_slots(1), MAX_PREVIEWS - 1);
    assert_eq!(lan_slots(MAX_PREVIEWS), 0);
    assert_eq!(
        lan_slots(MAX_PREVIEWS + 3),
        0,
        "saturates, never underflows"
    );
    assert!(can_add_relay(0));
    assert!(can_add_relay(MAX_PREVIEWS - 1));
    assert!(!can_add_relay(MAX_PREVIEWS));
}

#[test]
fn the_pairing_form_clears_the_code_only_after_a_valid_connect() {
    let mut form = PairingForm {
        invite_link: TextEdit::default(),
        relay_url: TextEdit::new("ws://127.0.0.1:8080"),
        device_id: TextEdit::new("abcdefghijklmnop"),
        code: SecretInput::new("AAAA-BBBB-CCCC-DDDD"),
        show_advanced: false,
        error: None,
        pending: None,
        prefilled: false,
    };

    let target = form.parse_target().expect("valid fields");
    assert_eq!(target.device_id, "abcdefghijklmnop");
    assert_eq!(target.code, "AAAA-BBBB-CCCC-DDDD");

    // Default AnyDesk-style 9-digit code uses zero-server Direct P2P (`p2p://dht`).
    let mut short_form = PairingForm::default();
    short_form.invite_link = TextEdit::new("482 917 305");
    let p2p_target = short_form
        .parse_target()
        .expect("valid serverless 9-digit code");
    assert_eq!(p2p_target.relay_url, device_farm_p2p::SERVERLESS_P2P_URL);
    assert!(p2p_target.device_id.starts_with("remote-"));
    assert!(!p2p_target.device_id.contains("482"));

    // Expanding Custom Relay routes the 9-digit code through that relay URL.
    short_form.show_advanced = true;
    short_form.relay_url = TextEdit::new("wss://relay.example.com:8443");
    let short_target = short_form
        .parse_target()
        .expect("valid custom-relay 9-digit code");
    assert_eq!(short_target.relay_url, "wss://relay.example.com:8443");

    // A pasted od://p2p/ or ldf:// invite link still works transparently too.
    short_form.show_advanced = false;
    short_form.invite_link = TextEdit::new("od://p2p/482917305");
    let from_p2p_link = short_form.parse_target().expect("valid od://p2p link");
    assert_eq!(from_p2p_link.relay_url, device_farm_p2p::SERVERLESS_P2P_URL);

    // A pasted ldf:// invite link still works transparently too.
    let link = device_farm_protocol::wan::format_invite_link(
        "wss://relay.example.com:8443",
        "bcdefghijklmnopq",
        "CCCC-DDDD-EEEE-FFFF",
    );
    form.invite_link = TextEdit::new(link);
    let from_link = form.parse_target().expect("valid invite link");
    assert_eq!(from_link.relay_url, "wss://relay.example.com:8443");
    assert_eq!(from_link.device_id, "bcdefghijklmnopq");
    form.invite_link.clear();

    // An invalid field keeps the code: it is single use and must not be
    // thrown away because of a typo elsewhere.
    form.code = SecretInput::new("not-a-code");
    assert!(form.parse_target().is_err());
    assert!(!form.code.is_empty());

    // Once the session starts it is cleared and re-hidden.
    form.code = SecretInput::new("AAAA-BBBB-CCCC-DDDD");
    form.parse_target().expect("valid again");
    form.clear_code();
    assert!(form.code.is_empty());
    assert_eq!(form.code.visibility(), SecretVisibility::Hidden);
}

fn wall_state() -> State {
    State::new(
        DeviceFeed::default(),
        PreviewHub::default(),
        String::new(),
        BTreeMap::new(),
        PairingForm::default(),
    )
}

#[test]
fn focusing_a_tile_flies_it_from_its_grid_cell() {
    let mut s = wall_state();
    scene_demo(&mut s);
    s.focused = None;
    let mut rt = rune::Runtime::new(s, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(
        rt.presented("nav-pixel-8").is_some(),
        "sidebar lists pixel-8"
    );
    rt.update(|s, _| s.focused = Some("pixel-8".into()));
    rt.frame(0.0);
    for _ in 0..15 {
        rt.frame(1.0 / 60.0);
    }
    let landed = rt.presented("screen-pixel-8").expect("screen on stage").0;
    assert!(
        landed[2] > 500.0,
        "the screen fills the center stage: {landed:?}"
    );
}

#[test]
fn escape_leaves_focus_only_when_a_tile_is_focused() {
    let mut s = wall_state();
    s.live = false;
    assert!(!s.escape_focus(), "Escape in the grid is not consumed");
    s.set_focused(Some("pixel-8"));
    assert!(s.escape_focus());
    assert_eq!(s.focused, None);
}

#[test]
fn focus_is_dropped_when_its_tile_leaves_the_wall() {
    let mut s = wall_state();
    s.set_focused(Some("pixel-8"));
    s.prune_focus(&[]);
    assert_eq!(s.focused, None, "a hidden LAN tile loses the focus");

    s.set_focused(Some("pixel-8"));
    s.prune_focus(&["pixel-8".to_string()]);
    assert_eq!(
        s.focused.as_deref(),
        Some("pixel-8"),
        "a shown tile keeps it"
    );

    let device = relay_device("ws://127.0.0.1:8080", "relay-1");
    s.relays.insert(device.id.clone(), RelayTile { device });
    s.set_focused(Some("relay-1"));
    s.prune_focus(&[]);
    assert_eq!(
        s.focused.as_deref(),
        Some("relay-1"),
        "relay tiles are not part of the LAN id list"
    );

    s.set_focused(Some("relay-1"));
    s.disconnect_relay("relay-1");
    assert_eq!(s.focused, None, "disconnecting the relay tile clears it");
}

/// A wall wired to two servers: `local-dev` on the configured one,
/// `remote-dev` only reachable through discovery.
fn two_server_state() -> State {
    let mut s = wall_state();
    s.base_url = "http://127.0.0.1:8080".into();
    s.servers = vec![
        ServerInfo {
            base_url: "http://127.0.0.1:8080".into(),
            name: Some("alpha".into()),
        },
        ServerInfo {
            base_url: "http://127.0.0.1:8102".into(),
            name: Some("beta".into()),
        },
    ];
    s.server_of
        .insert("local-dev".into(), "http://127.0.0.1:8080".into());
    s.server_of
        .insert("remote-dev".into(), "http://127.0.0.1:8102".into());
    s
}

#[test]
fn controlling_another_server_asks_before_connecting() {
    let mut s = two_server_state();
    // The configured server keeps the one-press behavior.
    assert_eq!(s.press_control("local-dev"), Some(true));
    // Another server only arms the prompt: nothing connects yet.
    assert_eq!(s.press_control("remote-dev"), None);
    assert_eq!(
        match &s.controls["remote-dev"].prompt {
            ControlPrompt::Control(server) => Some(server.as_str()),
            _ => None,
        },
        Some("http://127.0.0.1:8102")
    );
    // Cancel drops the prompt and still connects nothing.
    assert_eq!(s.confirm_control("remote-dev", false), None);
    assert!(matches!(
        s.controls["remote-dev"].prompt,
        ControlPrompt::None
    ));
    // Yes is the only path that returns an enabling decision.
    assert_eq!(s.press_control("remote-dev"), None);
    assert_eq!(s.confirm_control("remote-dev", true), Some(true));
    assert!(matches!(
        s.controls["remote-dev"].prompt,
        ControlPrompt::None
    ));
}

#[test]
fn a_pending_prompt_is_cancelled_by_the_toggle() {
    let mut s = two_server_state();
    assert_eq!(s.press_control("remote-dev"), None);
    assert!(matches!(
        s.controls["remote-dev"].prompt,
        ControlPrompt::Control(_)
    ));
    assert_eq!(
        s.press_control("remote-dev"),
        None,
        "the second press cancels"
    );
    assert!(matches!(
        s.controls["remote-dev"].prompt,
        ControlPrompt::None
    ));
}

#[test]
fn the_server_chip_appears_only_with_more_than_one_server() {
    let mut s = two_server_state();
    assert_eq!(s.server_label("remote-dev").as_deref(), Some("beta"));
    assert_eq!(s.server_label("local-dev").as_deref(), Some("alpha"));
    s.servers.truncate(1);
    assert_eq!(s.server_label("remote-dev"), None);
}

#[test]
fn pagination_slices_lan_devices_beyond_four_tiles() {
    let mut s = wall_state();
    s.live = false;
    for i in 1..=7 {
        s.devices.push(DeviceInfo {
            id: format!("dev-{i}"),
            name: format!("Phone {i}"),
            platform: if i % 2 == 0 {
                Platform::Ios
            } else {
                Platform::Android
            },
            model: None,
            os_version: None,
            serial: format!("ser-{i}"),
            status: DeviceStatus::Idle,
            screen_width: 1080,
            screen_height: 2400,
            density_dpi: None,
            battery_level: None,
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        });
    }
    assert_eq!(s.lan_page_count(), 2);
    let p0: Vec<&str> = s
        .visible_lan_devices()
        .into_iter()
        .map(|d| d.id.as_str())
        .collect();
    assert_eq!(p0, vec!["dev-1", "dev-2", "dev-3", "dev-4"]);

    s.set_page(1);
    let p1: Vec<&str> = s
        .visible_lan_devices()
        .into_iter()
        .map(|d| d.id.as_str())
        .collect();
    assert_eq!(p1, vec!["dev-5", "dev-6", "dev-7"]);

    // Out-of-bounds page clamps cleanly to the last page.
    s.set_page(99);
    assert_eq!(s.clamped_page(), 1);
}

#[test]
fn focused_screen_rect_never_moves_when_logs_or_tabs_change() {
    let mut s = wall_state();
    scene_focus(&mut s);
    let surface = rune::NativeSurface::new();
    let y_plane = vec![128u8; 1184 * 2576];
    let uv_plane = vec![128u8; 1184 * 1288];
    let frame = rune::native_surface::ByteFrame::new(
        1184,
        2576,
        rune::native_surface::Format::Nv12Full,
        rune::native_surface::ColorInfo::default(),
        [y_plane, uv_plane],
    );
    surface.push_bytes(frame, 1).unwrap();
    if let Some(tile) = s.preview_states.get_mut("pixel-8") {
        tile.surface = Some(surface);
        tile.state.screen = Some((1170, 2532));
    }

    let mut rt = rune::Runtime::new(s, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let baseline = rt.presented("screen-pixel-8").expect("screen rect").0;

    let real_logs = [
        "Dec 20 20:32:41 Test-iPhone locationd(TrackingAvoidance)[81] <Notice>: <private>",
        "Dec 20 20:32:41 Test-iPhone kernel()[0] <Notice>: wlan0:com.apple.p2p.nan0: getInfraChannelForAvailability: DP 0, DFS 0, infraTier 2, DPQos very long payload repeating 12345678901234567890123456789012345678901234567890",
        "Dec 20 20:34:19 Test-iPhone bluetoothd(WPDaemon)[103] <Notice>: clear dup filter cache peers: (\n    item1,\n    item2\n) nearby scan mode: 10",
        "short",
        "Dec 20 20:32:41 Test-iPhone locationd[81] <Notice>: {\"msg\":\"onAvengerAdvertisementDetected convertToSPAdvertisement\", \"address\":<private>, \"rssi\":-58}",
    ];

    for (i, log) in real_logs.iter().enumerate() {
        rt.update(|s, _| {
            if let Some(tile) = s.preview_states.get_mut("pixel-8") {
                tile.state.decoded += 15;
                tile.state.last_log = Some((*log).to_string());
                tile.state.logs.push_back((*log).to_string());
            }
        });
        rt.frame(0.5);
        let cur = rt.presented("screen-pixel-8").expect("screen rect").0;
        assert_eq!(
            baseline, cur,
            "Input tab log #{i} moved screen: baseline={baseline:?} cur={cur:?}"
        );
    }

    // Switching to Logs tab and filling 200 wrapped log lines must not move the screen.
    rt.update(|s, _| {
        s.use_tab = UseTab::Logs;
    });
    rt.frame(0.016);
    let logs_tab_empty = rt.presented("screen-pixel-8").expect("screen rect").0;
    assert_eq!(
        baseline, logs_tab_empty,
        "Logs tab switch moved screen: baseline={baseline:?} cur={logs_tab_empty:?}"
    );

    for batch in 0..5 {
        rt.update(|s, _| {
            if let Some(tile) = s.preview_states.get_mut("pixel-8") {
                for j in 0..40 {
                    let line = format!(
                        "Dec 20 20:32:{:02} Test-iPhone kernel()[0] <Notice>: batch={batch} line={j} {}",
                        j % 60,
                        "wlan0_payload_without_spaces_".repeat(4)
                    );
                    tile.state.last_log = Some(line.clone());
                    if tile.state.logs.len() >= preview::MAX_TILE_LOGS {
                        tile.state.logs.pop_front();
                    }
                    tile.state.logs.push_back(line);
                }
            }
        });
        rt.frame(0.5);
        let cur = rt.presented("screen-pixel-8").expect("screen rect").0;
        assert_eq!(
            baseline, cur,
            "Logs tab batch #{batch} moved screen: baseline={baseline:?} cur={cur:?}"
        );
    }

    // Switching to Dev tab must not move the screen.
    rt.update(|s, _| {
        s.use_tab = UseTab::Dev;
        if let Some(c) = s.controls.get_mut("pixel-8") {
            c.dev.open();
        }
    });
    rt.frame(0.016);
    let after_dev = rt.presented("screen-pixel-8").expect("screen rect").0;
    assert_eq!(
        baseline, after_dev,
        "Dev tab moved screen: baseline={baseline:?} cur={after_dev:?}"
    );

    // Focused tile in preview-only mode (control Off) must also stay fixed across log changes.
    rt.update(|s, _| {
        if let Some(tile) = s.preview_states.get_mut("pixel-8") {
            *tile.control_mut() = ControlState::Off;
            tile.state.last_log = None;
        }
    });
    rt.frame(0.016);
    let preview_base = rt.presented("screen-pixel-8").expect("screen rect").0;
    rt.update(|s, _| {
        if let Some(tile) = s.preview_states.get_mut("pixel-8") {
            tile.state.last_log = Some("A".repeat(400));
            tile.state.decoded = 9_999_999;
            tile.state.hint = Some(EncoderHint {
                max_fps: 60,
                target_bitrate_bps: 8_000_000,
                force_idr: false,
                reason: HintReason::Startup,
                fps_applied: false,
                bitrate_applied: false,
            });
        }
        if let Some(dev) = s.devices.iter_mut().find(|d| d.id == "pixel-8") {
            dev.battery_level = Some(0.99);
            dev.status = DeviceStatus::Busy;
        }
    });
    rt.frame(0.5);
    let preview_after = rt.presented("screen-pixel-8").expect("screen rect").0;
    assert_eq!(
        preview_base, preview_after,
        "Preview-focus telemetry/log update moved screen: base={preview_base:?} after={preview_after:?}"
    );

    // Verify focused stability across compact (900x600) and wide (1440x900) windows too,
    // including sidebar search updates.
    for size in [(900.0, 600.0), (1440.0, 900.0)] {
        let mut s2 = wall_state();
        scene_focus(&mut s2);
        let mut rt2 = rune::Runtime::new(s2, view, size, rune::Env::new(true, 1.0));
        rt2.frame(0.0);
        let base = rt2.presented("screen-pixel-8").expect("screen rect").0;
        for tab in [UseTab::Info, UseTab::Logs, UseTab::Dev, UseTab::Info] {
            rt2.update(|s, _| {
                s.use_tab = tab;
                s.search = TextEdit::new("pix");
                if let Some(tile) = s.preview_states.get_mut("pixel-8") {
                    tile.state.decoded += 12_345;
                    tile.state.logs.push_back("X".repeat(300));
                    tile.state.dev.message = Some("Applied developer settings successfully".into());
                    tile.state.dev.ok = Some(true);
                }
            });
            rt2.frame(0.5);
            let cur = rt2.presented("screen-pixel-8").expect("screen rect").0;
            assert_eq!(
                base, cur,
                "size={size:?} tab={tab:?} moved screen: base={base:?} cur={cur:?}"
            );
        }
    }
}

#[test]
fn ios_hides_android_developer_settings() {
    let mut s = wall_state();
    scene_demo(&mut s);
    s.use_tab = UseTab::Dev;
    s.focused = Some("iphone-12".into());
    s.preview_states.insert(
        "iphone-12".into(),
        TilePreview {
            session: TileSession::Lan {
                control: ControlState::Active,
            },
            ..TilePreview::default()
        },
    );
    let mut rt_ios = rune::Runtime::new(s, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt_ios.frame(0.0);
    assert!(
        rt_ios.presented("ios-keyframe-iphone-12").is_some(),
        "iOS shows native stream sync action"
    );
    assert!(
        rt_ios.presented("dev-reset-iphone-12").is_none(),
        "iOS must not show Android Reset to Defaults"
    );

    let mut s_android = wall_state();
    scene_focus(&mut s_android);
    s_android.use_tab = UseTab::Dev;
    let mut rt_android =
        rune::Runtime::new(s_android, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt_android.frame(0.0);
    assert!(
        rt_android.presented("dev-reset-pixel-8").is_some(),
        "Android shows Android developer settings"
    );
}

#[test]
fn sidebar_search_and_filter_scale_to_many_devices() {
    let mut s = wall_state();
    s.live = false;
    for i in 0..60 {
        s.devices.push(DeviceInfo {
            id: format!("dev-{i:02}"),
            name: if i % 2 == 0 {
                format!("iPhone QA {i}")
            } else {
                format!("Pixel Lab {i}")
            },
            platform: if i % 2 == 0 {
                Platform::Ios
            } else {
                Platform::Android
            },
            model: Some(if i % 2 == 0 { "iPhone15,2" } else { "Pixel 8" }.into()),
            os_version: Some(if i % 2 == 0 { "18.2" } else { "15" }.into()),
            serial: format!("ser-{i:02}"),
            status: if i % 5 == 0 {
                DeviceStatus::Busy
            } else {
                DeviceStatus::Idle
            },
            screen_width: 1170,
            screen_height: 2532,
            density_dpi: None,
            battery_level: Some(0.9),
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        });
    }

    assert_eq!(
        s.devices.iter().filter(|d| s.matches_sidebar(d)).count(),
        60
    );
    s.filter = DeviceFilter::Ios;
    assert_eq!(
        s.devices.iter().filter(|d| s.matches_sidebar(d)).count(),
        30
    );
    s.filter = DeviceFilter::All;
    s.available_only = true;
    assert_eq!(
        s.devices.iter().filter(|d| s.matches_sidebar(d)).count(),
        48
    );
    s.available_only = false;
    s.search = TextEdit::new("Pixel Lab 1");
    let matches: Vec<&str> = s
        .devices
        .iter()
        .filter(|d| s.matches_sidebar(d))
        .map(|d| d.id.as_str())
        .collect();
    assert_eq!(
        matches,
        vec!["dev-01", "dev-11", "dev-13", "dev-15", "dev-17", "dev-19"]
    );
}

#[test]
fn opencode_typography_and_status_colors_follow_the_system_appearance() {
    let dark = wall_kit(true);
    let light = wall_kit(false);
    assert!(dark.c.bg_base.r < light.c.bg_base.r);
    for p in [light, dark] {
        assert_eq!(p.ty.text_xsmall, rune::TextStyle::new(12., 440.).lh(16.));
        assert_eq!(p.ty.mono, rune::TextStyle::new(13., 400.).mono().lh(18.));
        assert_eq!(status_label(DeviceStatus::Idle, p).1.fg, p.c.success.fg);
        assert_eq!(status_label(DeviceStatus::Busy, p).1.fg, p.c.warning.fg);
        assert_eq!(status_label(DeviceStatus::Offline, p).1.fg, p.c.text_muted);
        assert_eq!(relay_tone(Some(&RelayPhase::Active), p).fg, p.c.success.fg);
    }
}

#[test]
fn sidebar_filter_stays_beside_search_and_respects_saved_width() {
    for (saved, expected) in [(None, 240.), (Some(232.), 232.), (Some(357.), 357.)] {
        let mut s = wall_state();
        scene_focus(&mut s);
        s.devices.truncate(1);
        s.relays.clear();
        s.sidebar_width = saved;
        s.search = TextEdit::new("Pixel");
        let mut rt = rune::Runtime::new(s, view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert_eq!(rt.presented("left-sidebar").unwrap().0[2], expected);
        let [x, y, w, h] = rt.presented("device-search-box").unwrap().0;
        let [fx, fy, fw, fh] = rt.presented("sidebar-filter").unwrap().0;
        assert_eq!((y, h), (fy, fh));
        assert!(x + w <= fx && fx + fw <= expected);
        assert!(rt.presented("sidebar-search").unwrap().0[2] >= 80.);
    }
}

#[test]
fn dock_groups_leave_space_before_volume_and_power() {
    for (id, power) in [("pixel-8", "Power"), ("iphone-12", "Lock")] {
        for width in [1200., 1440.] {
            let mut s = wall_state();
            scene_demo(&mut s);
            s.focused = Some(id.into());
            s.sidebar_width = Some(380.);
            s.inspector_width = Some(420.);
            let mut rt = rune::Runtime::new(s, view, (width, 800.), rune::Env::new(true, 1.));
            rt.frame(0.);
            let key = |name: &str| rt.presented(&format!("key-{id}-{name}")).unwrap().0;
            let gap = |a: &str, b: &str| key(b)[0] - key(a)[0] - key(a)[2];
            assert!(gap("Apps", "Vol −") > gap("Home", "Apps"));
            assert!(gap("Vol +", power) > gap("Vol −", "Vol +"));
            let dock = rt.presented("stage-dock").unwrap().0;
            let last = key(power);
            assert!(last[2] >= 36. && last[0] + last[2] <= dock[0] + dock[2]);
        }
    }
}

#[test]
fn compact_mode_drawers_reveal_mutually_exclusively() {
    let mut s = wall_state();
    scene_focus(&mut s);
    let mut rt = rune::Runtime::new(s, view, (720.0, 540.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);

    // Initially both drawers collapse below 780 px so the center stage has room.
    assert!(rt.presented("reveal-sidebar").is_some());
    assert!(rt.presented("reveal-inspector").is_some());
    assert!(rt.presented("sidebar-search").is_none());
    assert!(rt.presented("toggle-inspector").is_none());

    // Revealing the sidebar in compact mode closes the inspector so the sidebar renders.
    rt.update(|s, _| s.reveal_sidebar(true));
    rt.frame(0.5);
    assert!(rt.presented("sidebar-search").is_some());
    assert!(rt.presented("toggle-inspector").is_none());

    // Revealing the inspector in compact mode closes the sidebar so the inspector renders.
    rt.update(|s, _| s.reveal_inspector(true));
    rt.frame(0.5);
    assert!(rt.presented("toggle-inspector").is_some());
    assert!(rt.presented("sidebar-search").is_none());

    // Outside compact mode, revealing a drawer keeps the opposite drawer open.
    let mut s_wide = wall_state();
    scene_focus(&mut s_wide);
    s_wide.sidebar_open = false;
    s_wide.inspector_open = true;
    s_wide.reveal_sidebar(false);
    assert!(s_wide.sidebar_open && s_wide.inspector_open);
    let mut rt_wide = rune::Runtime::new(s_wide, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt_wide.frame(0.0);
    assert!(rt_wide.presented("sidebar-search").is_some());
    assert!(rt_wide.presented("toggle-inspector").is_some());
}

#[test]
fn interactive_hit_targets_meet_desktop_usability_standards() {
    let mut s = wall_state();
    scene_focus(&mut s);
    let mut rt = rune::Runtime::new(s, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);

    for key in [
        "pair-open",
        "sidebar-filter",
        "toggle-sidebar",
        "toggle-keyboard-bar",
        "toggle-inspector",
    ] {
        let rect = rt
            .presented(key)
            .unwrap_or_else(|| panic!("{key} missing"))
            .0;
        assert!(
            rect[2] >= 34.0 && rect[3] >= 34.0,
            "{key} icon target too small: {rect:?}"
        );
    }

    assert!(rt.find("send-pixel-8").is_none());
    rt.click("toggle-keyboard-bar");
    rt.frame(0.1);
    for key in [
        "key-pixel-8-Back",
        "key-pixel-8-Home",
        "key-pixel-8-Apps",
        "key-pixel-8-Power",
        "send-pixel-8",
    ] {
        let rect = rt
            .presented(key)
            .unwrap_or_else(|| panic!("{key} missing"))
            .0;
        assert!(rect[3] >= 36.0, "{key} button target too short: {rect:?}");
    }

    let nav = rt.presented("nav-pixel-8").expect("sidebar row").0;
    assert!(nav[3] >= 50.0, "sidebar device row too short: {nav:?}");

    // iOS dock also exposes Apps (App Switcher) with >= 36 px target height.
    let mut s_ios = wall_state();
    scene_demo(&mut s_ios);
    s_ios.focused = Some("iphone-12".into());
    s_ios.preview_states.insert(
        "iphone-12".into(),
        TilePreview {
            session: TileSession::Lan {
                control: ControlState::Active,
            },
            ..TilePreview::default()
        },
    );
    let mut rt_ios = rune::Runtime::new(s_ios, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt_ios.frame(0.0);
    let ios_apps = rt_ios
        .presented("key-iphone-12-Apps")
        .expect("iOS Apps dock key")
        .0;
    assert!(ios_apps[3] >= 36.0, "iOS Apps key too short: {ios_apps:?}");
}

#[test]
fn global_share_modal_renders_setup_and_invite_link_states() {
    let mut s = wall_state();
    scene_focus(&mut s);
    s.share_open = true;
    s.share_form.relay_url = TextEdit::new("wss://relay.example.com");
    let mut rt = rune::Runtime::new(s, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    // Clean default view hides technical relay fields until expanded.
    assert!(rt.presented("share-create").is_some());
    assert!(rt.presented("share-advanced-toggle").is_some());
    assert!(rt.presented("share-relay-url").is_none());

    // Expanding Advanced reveals Relay Server URL & Enrollment Token.
    rt.update(|s, _| s.share_form.show_advanced = true);
    rt.frame(0.05);
    assert!(rt.presented("share-relay-url").is_some());
    assert!(rt.presented("share-token").is_some());

    rt.update(|s, _| {
        s.remote_share_states.insert(
            "pixel-8".into(),
            RemoteShareStatus::Waiting {
                relay_url: "wss://relay.example.com".into(),
                relay_device_id: "abcdefghijklmnop".into(),
                code: "482 917 305".into(),
                invite_link: String::new(),
                scope: "control".into(),
                expires_at_ms: u64::MAX,
            },
        );
    });
    rt.frame(0.1);
    assert!(rt.presented("share-copy-code").is_some());
    assert!(rt.presented("share-stop").is_some());

    // Incoming connection must present Accept and Reject buttons before streaming.
    rt.update(|s, _| {
        s.remote_share_states.insert(
            "pixel-8".into(),
            RemoteShareStatus::PendingApproval {
                relay_url: "p2p://dht".into(),
                relay_device_id: "p2p-12345678".into(),
                scope: "control".into(),
                guest_hint: "203.0.113.42".into(),
                verify_code: "482-915".into(),
                expires_at_ms: u64::MAX,
            },
        );
    });
    rt.frame(0.15);
    assert!(rt.presented("share-accept").is_some());
    assert!(rt.presented("share-reject").is_some());
    rt.update(|s, _| {
        s.remote_share_states
            .insert("pixel-8".into(), RemoteShareStatus::ConnectingPeer);
    });
    rt.frame(0.2);
    assert!(rt.presented("share-connecting-peer").is_some());
    assert!(rt.presented("share-stop").is_some());
    // presented() also includes exiting nodes during the transition.
    assert!(rt.find("share-accept").is_none());
    assert!(rt.find("share-reject").is_none());
}

#[test]
fn overview_navigation_favorites_and_combined_filters() {
    let mut s = wall_state();
    scene_demo(&mut s);
    let mut rt = rune::Runtime::new(s, view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.click("favorite-iphone-12");
    assert_eq!(rt.state.favorites, ["iphone-12"]);
    assert!(rt.state.focused.is_none());
    rt.click("overview-list");
    assert!(rt.state.list_view);
    rt.click("sidebar-filter");
    rt.click("filter-Android");
    rt.click("available-only");
    assert!(rt.find("overview-pixel-8").is_some());
    assert!(rt.find("overview-iphone-12").is_none());
    rt.click("filter-iOS");
    assert!(rt.find("overview-pixel-8").is_none());
    assert!(rt.find("overview-iphone-12").is_none());
    rt.click("available-only");
    rt.click("overview-iphone-12");
    assert_eq!(rt.state.focused.as_deref(), Some("iphone-12"));
    rt.click("nav-overview");
    assert!(rt.state.overview_open && rt.state.focused.is_none());
    rt.click("overview-grid");
    rt.click("favorite-iphone-12");
    assert!(rt.state.favorites.is_empty());
    rt.click("overview-iphone-12");
    assert_eq!(rt.state.focused.as_deref(), Some("iphone-12"));
}

#[test]
fn opencode_switch_clicks_toggle_the_whole_row_once() {
    for dark in [true, false] {
        let mut s = wall_state();
        scene_demo(&mut s);
        s.filter_open = true;
        let mut rt = rune::Runtime::new(s, view, (960., 600.), rune::Env::new(dark, 1.0));
        rt.frame(0.);
        let [x, y, w, h] = rt.presented("available-only").unwrap().0;
        for (at, expected) in [(x + w - 24., true), (x + 12., false)] {
            rt.pointer_down(at, y + h / 2.);
            rt.pointer_up(at, y + h / 2.);
            rt.frame(0.1);
            assert_eq!(rt.state.available_only, expected);
        }
    }
}

#[test]
fn responsive_controls_fit_both_sides_of_each_breakpoint() {
    for width in [
        680., 779., 780., 800., 900., 1039., 1040., 1199., 1200., 1280., 1440.,
    ] {
        for scene in [scene_focus as fn(&mut State), |s| {
            scene_focus(s);
            s.reveal_inspector(true);
        }] {
            let mut s = wall_state();
            scene(&mut s);
            let mut rt = rune::Runtime::new(s, view, (width, 520.), rune::Env::new(false, 1.0));
            rt.frame(0.0);
            let stage = rt.presented("center-stage").unwrap().0;
            for key in [
                "stage-device-title",
                "control-pixel-8",
                "device-screenshot",
                "device-record",
                "device-more",
                "toggle-keyboard-bar",
                "share-remote",
                "key-pixel-8-Power",
            ] {
                let r = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("missing {key} at {width}"))
                    .0;
                assert!(
                    r[2] >= 30.
                        && r[0] >= stage[0] - 1.0
                        && r[0] + r[2] <= stage[0] + stage[2] + 1.
                        && r[1] >= 0.
                        && r[1] + r[3] <= 521.,
                    "{width} {key}: {r:?} outside {stage:?}"
                );
            }
            rt.click("device-more");
            rt.frame(0.1);
            for key in [
                "device-install-app",
                "device-paste-clipboard",
                "copy-device-id",
            ] {
                let [x, y, w, h] = rt.presented(key).expect("overflow action").0;
                assert!(
                    x >= 0. && y >= 0. && x + w <= width && y + h <= 520. && h >= 30.,
                    "{key} at {width}"
                );
            }
        }
    }
}

#[test]
fn panels_resize_without_covering_the_stage() {
    let mut s = wall_state();
    scene_focus(&mut s);
    let mut rt = rune::Runtime::new(s, view, (1280., 800.), rune::Env::new(true, 1.0));
    rt.frame(0.);
    for (key, delta) in [("sidebar_width", 50.), ("inspector_width", -30.)] {
        let (x, y) = rt.find(key).expect("divider handle");
        rt.pointer_down(x, y);
        rt.pointer_move(x + delta, y);
        rt.pointer_up(x + delta, y);
        rt.frame(0.1);
    }
    assert_eq!(rt.state.sidebar_width, Some(310.));
    assert_eq!(rt.state.inspector_width, Some(346.));
    assert_eq!(rt.presented("center-stage").unwrap().0[2], 624.);
}

fn shortcut_key(ch: char, shift: bool) -> KeyEvent {
    KeyEvent {
        key: rune::Key::Command(ch),
        mods: rune::Mods {
            cmd: true,
            shift,
            ..Default::default()
        },
    }
}
fn plain_key(key: rune::Key) -> KeyEvent {
    KeyEvent {
        key,
        mods: Default::default(),
    }
}

#[test]
fn ux_palette_search_and_navigation() {
    let mut state = wall_state();
    scene_focus(&mut state);
    let mut rt = rune::Runtime::new(state, view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.key(shortcut_key('k', false));
    rt.frame(0.1);
    assert!(rt.find("command-search").is_some());
    rt.key(plain_key(rune::Key::Text("quick".into())));
    rt.frame(0.2);
    assert_eq!(rt.state.commands.query.text, "quick");
    assert!(rt.find("capture").is_none());
    rt.key(plain_key(rune::Key::Enter));
    rt.frame(0.3);
    assert!(rt.find("command-search").is_none());
    assert!(rt.find("text-pixel-8").is_some());
    rt.key(plain_key(rune::Key::Text("sample".into())));
    rt.frame(0.4);
    assert_eq!(rt.state.controls["pixel-8"].text.text, "sample");
    rt.key(shortcut_key('k', false));
    rt.frame(0.5);
    assert!(rt.find("command-search").is_some());
    rt.key(plain_key(rune::Key::Down));
    rt.frame(0.6);
    assert_eq!(rt.state.commands.index, 1);
    rt.key(plain_key(rune::Key::Enter));
    rt.frame(0.7);
    assert!(rt.state.commands.mode.is_none());
    assert!(rt.state.focused.is_some());
    assert!(!rt.state.keyboard_bar_open);
    rt.click("device-more");
    rt.frame(0.8);
    assert!(rt.find("device-menu").is_some());
    rt.click("open-palette");
    rt.frame(0.9);
    assert!(rt.find("command-palette").is_some());
    rt.key(plain_key(rune::Key::Escape));
    rt.frame(1.);
    assert!(rt.find("command-palette").is_none());
    assert!(rt.state.focused.is_some());
    rt.click("device-more");
    rt.frame(1.1);
    rt.key(shortcut_key('k', false));
    rt.frame(1.2);
    assert!(rt.find("command-search").is_some());
    assert!(rt.find("device-menu").is_none());
}

#[test]
fn ux_single_preview_and_zoom() {
    let mut state = wall_state();
    scene_demo(&mut state);
    state.relays.clear();
    state.devices.truncate(1);
    let mut rt = rune::Runtime::new(state, view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    let [x, y, w, h] = rt.presented("overview-pixel-8").unwrap().0;
    let [gx, gy, gw, gh] = rt.presented("device-grid").unwrap().0;
    assert!((x + w / 2. - (gx + gw / 2.)).abs() < 2.);
    assert!((y + h / 2. - (gy + gh / 2.)).abs() < 10. && h > 400.);
    rt.click("zoom-out");
    rt.frame(0.2);
    assert!(rt.presented("overview-pixel-8").unwrap().0[3] < h);
    rt.click("zoom-in");
    rt.frame(0.4);
    assert_eq!(rt.state.preview_zoom, 0);
    rt.click("overview-list");
    rt.frame(0.5);
    assert!(rt.find("zoom-in").is_none());
    assert!(rt.state.focused.is_none());
}

#[test]
fn ux_device_actions_and_permissions() {
    let mut state = wall_state();
    scene_focus(&mut state);
    let mut rt = rune::Runtime::new(state, view, (680., 520.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.click("device-more");
    rt.frame(0.1);
    rt.click("copy-device-id");
    rt.frame(0.2);
    assert!(rt.state.toast.is_some() && rt.state.commands.mode.is_none());
    rt.key(shortcut_key('f', false));
    rt.frame(0.3);
    assert!(rt.find("sidebar-search").is_some());
    rt.key(shortcut_key('b', true));
    rt.frame(0.4);
    assert!(rt.find("right-inspector").is_some());
    rt.key(shortcut_key('t', true));
    rt.frame(0.5);
    assert!(rt.find("text-pixel-8").is_some());
    rt.update(|s, _| s.select_device("relaydemo234567a"));
    rt.frame(0.6);
    rt.click("device-more");
    rt.frame(0.7);
    assert!(rt.find("device-install-app").is_none());
    assert!(rt.find("copy-device-id").is_some());
}

#[test]
fn ux_small_grids_are_centered_inside_the_stage() {
    for (count, width, height) in [
        (2, 1040., 650.),
        (2, 1200., 768.),
        (2, 1280., 800.),
        (3, 1280., 800.),
        (4, 1920., 987.),
    ] {
        let mut state = wall_state();
        scene_demo(&mut state);
        state.devices.truncate(count);
        state.relays.clear();
        let keys: Vec<_> = state
            .devices
            .iter()
            .map(|d| format!("overview-{}", d.id))
            .collect();
        let mut rt = rune::Runtime::new(state, view, (width, height), rune::Env::new(true, 1.));
        rt.frame(0.);
        let [x, _, w, _] = rt.presented("device-grid").unwrap().0;
        let mut cells: Vec<_> = keys
            .iter()
            .map(|key| rt.presented(key).unwrap().0)
            .collect();
        cells.sort_by(|a, b| a[0].total_cmp(&b[0]));
        let left = cells[0][0] - x;
        let right = x + w - cells[count - 1][0] - cells[count - 1][2];
        assert!(
            left >= 19. && (left - right).abs() < 2.,
            "{count} devices at {width}: {left} / {right}"
        );
        for pair in cells.windows(2) {
            assert!(pair[1][0] - pair[0][0] - pair[0][2] >= 11.);
        }
    }
}

#[test]
fn ux_busy_device_identifies_our_own_active_session() {
    let mut state = wall_state();
    scene_demo(&mut state);
    state.devices[0].status = DeviceStatus::Busy;
    let p = rune_theme_opencode::kit(true);
    let d = &state.devices[0];
    assert_eq!(tile_status(&state, d, p).0, "Live");
    state.preview_states.get_mut(&d.id).unwrap().session = TileSession::Lan {
        control: ControlState::Off,
    };
    assert_eq!(tile_status(&state, d, p).0, "In Use");
    state.focused = Some(d.id.clone());
    assert_eq!(tile_status(&state, d, p).0, "In Use");
}

#[test]
fn advanced_details_reveal_full_id_and_keep_copy_action() {
    let mut state = wall_state();
    scene_focus(&mut state);
    let id = "ios-00000000000000000000000000000000000000000000000000000";
    state.devices[0].id = id.into();
    state.focused = Some(id.into());
    state.reveal_inspector(true);
    let mut rt = rune::Runtime::new(state, view, (680., 520.), rune::Env::new(false, 1.));
    rt.frame(0.);
    assert!(rt.find("info-device-id").is_none());
    rt.click("advanced-details");
    rt.frame(0.2);
    let [x, _, w, h] = rt
        .presented("info-device-id")
        .expect("expanded device id")
        .0;
    let [left, _, width, _] = rt.presented("right-inspector").unwrap().0;
    assert!(
        x >= left && x + w <= left + width && h > 18.,
        "ID should wrap within the inspector: {x} {w} {h}"
    );
    rt.click(&format!("copy-id-{id}"));
    rt.frame(0.4);
    assert!(rt.state.toast.is_some());
    rt.click("advanced-details");
    rt.frame(0.6);
    assert!(rt.find("info-device-id").is_none());
}

#[test]
fn device_controls_share_bounds_and_corners_are_opt_in() {
    for size in [(680., 520.), (780., 560.), (1280., 800.)] {
        let mut state = wall_state();
        scene_focus(&mut state);
        assert!(!state.rounded_screen);
        let mut rt = rune::Runtime::new(state, view, size, rune::Env::new(true, 1.));
        rt.frame(0.);
        rt.click("device-more");
        rt.frame(0.1);
        rt.click("screen-corners");
        rt.frame(0.2);
        assert!(rt.state.rounded_screen);
        assert!(rt.state.commands.mode.is_none());
        let before = rt.presented("stage-dock").unwrap().0;
        rt.key(shortcut_key('t', true));
        rt.frame(0.3);
        rt.frame(0.9);
        let dock = rt.presented("stage-dock").unwrap().0;
        let input = rt.presented("stage-keyboard-bar").unwrap().0;
        assert_eq!(before, dock);
        assert_eq!(dock[0], input[0]);
        assert_eq!(dock[2], input[2]);
        assert!((input[1] + input[3] - dock[1]).abs() < 1.);
        rt.key(plain_key(rune::Key::Escape));
        rt.frame(1.);
        rt.frame(1.5);
        assert!(rt.find("stage-keyboard-bar").is_none());
        assert_eq!(rt.state.focused.as_deref(), Some("pixel-8"));
    }
}
