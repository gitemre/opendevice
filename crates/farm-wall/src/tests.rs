//! Unit tests for the wall state, layout and view helpers.

use super::*;
use rune::SecretVisibility;

#[test]
fn button_kinds_map_onto_the_palette_hierarchy() {
    let p = Palette::new(true);
    let primary = button_look(ButtonKind::Primary, false, p);
    assert_eq!(primary.fill, p.accent(0));
    assert_eq!(primary.ink, p.on_accent(p.accent(0)));

    let ghost = button_look(ButtonKind::Ghost, false, p);
    assert_eq!(ghost.fill.a, 0.0, "a ghost rests transparent");
    assert_eq!(ghost.border.a, 0.0, "and has no visible border");

    let danger = button_look(ButtonKind::Danger, false, p);
    assert_eq!(danger.ink, p.accent(2));
    assert_eq!(danger.fill, p.t.control_track, "danger rests quiet");

    let keycap = button_look(ButtonKind::Keycap, false, p);
    assert!(keycap.fill.a > 0.0);
    assert_eq!(keycap.ink, p.t.text_secondary);
    let keycap_on = button_look(ButtonKind::Keycap, true, p);
    assert_eq!(keycap_on.ink, p.t.text);
    assert!(
        keycap_on.fill.a > keycap.fill.a,
        "a selected cap is a stronger tone"
    );

    // A selected toggle takes the accent tint and border...
    let selected = button_look(ButtonKind::Secondary, true, p);
    assert_eq!(selected.ink, p.t.text, "selected keeps readable ink");
    assert!(selected.border.a > 0.0);
    assert_ne!(
        selected.fill,
        button_look(ButtonKind::Secondary, false, p).fill
    );
    // ...but never weakens the primary fill.
    assert_eq!(button_look(ButtonKind::Primary, true, p).fill, primary.fill);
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
    let p2p_target = short_form.parse_target().expect("valid serverless 9-digit code");
    assert_eq!(p2p_target.relay_url, device_farm_p2p::SERVERLESS_P2P_URL);
    assert!(p2p_target.device_id.starts_with("remote-"));
    assert!(!p2p_target.device_id.contains("482"));

    // Expanding Custom Relay routes the 9-digit code through that relay URL.
    short_form.show_advanced = true;
    short_form.relay_url = TextEdit::new("wss://relay.example.com:8443");
    let short_target = short_form.parse_target().expect("valid custom-relay 9-digit code");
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
        for tab in [UseTab::Input, UseTab::Logs, UseTab::Dev, UseTab::Input] {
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
    s.filter = DeviceFilter::Available;
    assert_eq!(
        s.devices.iter().filter(|d| s.matches_sidebar(d)).count(),
        48
    );
    s.filter = DeviceFilter::All;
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
fn studio_palettes_support_dark_and_light_modes() {
    let dark = Palette::new(true);
    let light = Palette::new(false);
    assert!(dark.t.bg.r < 0.08, "dark canvas is obsidian");
    assert!(light.t.bg.r > 0.80, "light canvas is porcelain");
    for role in [0, 2, 3, 4, 5] {
        assert!(dark.accent(role).a > 0.9);
        assert!(light.accent(role).a > 0.9);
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
