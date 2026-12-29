//! Center frameless device viewport, floating hardware dock, and the
//! OpenCode right inspector ([Settings | Logs | Info]).

use super::*;

const DOCK_HEIGHT: f32 = 46.;
const INPUT_HEIGHT: f32 = 44.;

/// Frameless live screen + floating hardware dock in the center stage.
pub(super) fn stage_canvas(
    s: &State,
    d: &DeviceInfo,
    stage_w: f32,
    stage_h: f32,
    p: Palette,
) -> El {
    let preview = s.preview_states.get(&d.id);
    let control = preview.map(|pr| pr.control());
    let input_active = s.input_active(&d.id);
    let is_relay = s.relays.contains_key(&d.id);
    let pending_confirm = s.controls.get(&d.id).and_then(|c| match &c.prompt {
        ControlPrompt::Control(server) => Some(server.clone()),
        _ => None,
    });
    let disconnect_confirm = s
        .controls
        .get(&d.id)
        .is_some_and(|c| matches!(c.prompt, ControlPrompt::Disconnect));
    let has_error = preview.is_some_and(|pr| {
        pr.state.decode_error.is_some()
            || matches!(
                pr.state.status,
                PreviewStatus::CaptureUnavailable(_) | PreviewStatus::Ended(_)
            )
    });
    let flash = preview.is_some_and(|pr| pr.state.autotap_flash);

    // Reserve exact vertical space for padding, dock, and optional bars so the
    // clipped frameless screen fills the stage cleanly with zero overflow.
    let typing = s.controls.get(&d.id).filter(|_| s.keyboard_bar_open);
    let mut used_h = 32. + DOCK_HEIGHT + 12.;
    if typing.is_some() {
        used_h += INPUT_HEIGHT;
    }
    if pending_confirm.is_some() {
        used_h += 48.0 + 12.0;
    }
    if disconnect_confirm {
        used_h += 48.0 + 12.0;
    }
    if matches!(control, Some(ControlState::Rejected(_))) {
        used_h += 48.0 + 12.0;
    }
    let avail_w = (stage_w - 40.0).max(120.0);
    let avail_h = (stage_h - used_h).max(120.0);

    let touch_dot = s
        .show_taps_enabled(&d.id)
        .then(|| s.controls.get(&d.id).and_then(|c| c.gesture.active_norm()))
        .flatten();

    let screen = build_frameless_screen(
        d,
        preview,
        is_relay,
        has_error,
        flash,
        input_active,
        touch_dot,
        if s.rounded_screen { p.radius.lg } else { 0. },
        avail_w,
        avail_h,
        p,
    );

    let mut stage = col()
        .key(d.id.clone())
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .items_center()
        .px(20.0)
        .py(16.0)
        .gap(12.0);

    // Drag-and-drop `.ipa` (iOS) / `.apk` (Android) directly onto the stage to
    // install onto local or company-LAN devices.
    if !is_relay {
        let is_ios = matches!(d.platform, Platform::Ios | Platform::EmulatorIos);
        let drop_id = d.id.clone();
        let drop_name = d.name.clone();
        let drop_platform = d.platform;
        stage = stage
            .accepts_extensions(if is_ios { &["ipa"] } else { &["apk"] })
            .on_drop_hover(|s: &mut State, over, tx: &mut Tx| {
                if s.drop_hover != over {
                    s.drop_hover = over;
                    tx.instant();
                }
            })
            .on_drop_files(move |s: &mut State, paths, tx: &mut Tx| {
                s.drop_hover = false;
                if let Some(first) = paths.first() {
                    s.install_package_file(&drop_id, &drop_name, drop_platform, first.clone());
                }
                tx.instant();
            });
    }

    if let Some(server) = &pending_confirm {
        stage = stage.child(control_confirm_banner(s, d, server, p).key("stage-confirm"));
    }
    if disconnect_confirm {
        stage = stage.child(disconnect_confirm_banner(d, p).key("stage-disconnect"));
    }
    if let Some(ControlState::Rejected(reason)) = control {
        stage = stage.child(busy_banner(d, reason, p).key("stage-busy"));
    }

    stage = stage.child(screen);

    // One width for typing and hardware keys, independent of the video's changing aspect.
    let ios = matches!(d.platform, Platform::Ios | Platform::EmulatorIos);
    let labeled_width = if ios { 420. } else { 504. };
    let labels = avail_w >= labeled_width;
    let width = if labels {
        labeled_width
    } else {
        avail_w.min(344.)
    };
    let mut controls = col()
        .key("stage-controls")
        .w(width)
        .max_w_full()
        .min_w(0.)
        .radius(p.radius.xl)
        .fill(p.c.layer_01);
    if let Some(ctrl) = typing {
        controls = controls.child(
            text_row(d, ctrl, input_active, p)
                .key("stage-keyboard-bar")
                .on_escape(|s: &mut State, tx: &mut Tx| run_command(s, Command::Type, tx))
                .h(INPUT_HEIGHT)
                .px(8.)
                .pt(6.),
        );
    }
    controls = controls.child(hardware_dock(d, input_active, labels, p).key("stage-dock"));
    stage = stage.child(p.elevate(controls, &p.elevation.raised));

    // Floating zero-layout-shift overlays: drag-drop target banner & status toast.
    if s.drop_hover && !is_relay {
        let ext = if matches!(d.platform, Platform::Ios | Platform::EmulatorIos) {
            ".ipa"
        } else {
            ".apk"
        };
        stage = stage.child(
            p.elevate(
                row()
                    .key("stage-drop-overlay")
                    .absolute(20.0, 16.0)
                    .px(14.0)
                    .py(9.0)
                    .items_center()
                    .gap(8.0)
                    .radius(p.radius.lg)
                    .fill(p.c.bg_accent),
                &p.elevation.floating,
            )
            .child(icon(&icons::PACKAGE, 15.0).color(p.c.white))
            .child(
                text(format!("Drop {ext} to install on {}", d.name))
                    .font(p.ty.ui_medium)
                    .color(p.c.white),
            ),
        );
    } else if let Some(toast) = &s.toast {
        stage = stage.child(notice_view(toast, stage_w, p));
    }
    stage
}

pub(super) fn notice_view(toast: &ActionNotice, stage_w: f32, p: Palette) -> El {
    let tone = if toast.ok { p.c.success } else { p.c.danger };
    p.elevate(
        row()
            .key("stage-toast")
            .absolute(20.0, 16.0)
            .max_w((stage_w - 40.0).max(200.0))
            .px(13.0)
            .py(8.0)
            .items_center()
            .gap(8.0)
            .radius(p.radius.lg)
            .fill(p.c.layer_01)
            .border(1.0, tone.border),
        &p.elevation.floating,
    )
    .child(dot(tone.icon, 7.0))
    .child(
        text(toast.message.clone())
            .font(p.ty.text_xsmall)
            .color(p.c.text_base)
            .truncate(),
    )
}

/// Pure frameless screen output directly on the stage canvas — zero outer
/// device bezel, card border, or decorative shadow box. Right/bottom encoder
/// alignment padding (such as iOS HEVC 1184×2576 vs 1170×2532 display) is
/// clipped on the GPU with zero copy so no black strips appear.
#[allow(clippy::too_many_arguments)]
fn build_frameless_screen(
    d: &DeviceInfo,
    preview: Option<&TilePreview>,
    is_relay: bool,
    has_error: bool,
    flash: bool,
    input_active: bool,
    touch_dot: Option<(f32, f32)>,
    screen_radius: f32,
    avail_w: f32,
    avail_h: f32,
    p: Palette,
) -> El {
    let screen = match preview.and_then(|pr| pr.surface.as_ref()) {
        Some(surface)
            if !has_error && preview.is_some_and(|pr| pr.state.status == PreviewStatus::Live) =>
        {
            let content = preview
                .and_then(|pr| pr.state.screen)
                .filter(|&(w, h)| w > 0 && h > 0)
                .or_else(|| {
                    (d.screen_width > 0 && d.screen_height > 0)
                        .then_some((d.screen_width, d.screen_height))
                });
            let coded = preview.and_then(|pr| pr.state.coded);
            let (sx, sy) = input::screen_crop_scale(content, coded);
            let fitted = input::fit_rect(avail_w, avail_h, content);
            let vis_w = fitted.w.max(1.0);
            let vis_h = fitted.h.max(1.0);
            let surface_node = el()
                .absolute(0.0, 0.0)
                .w(vis_w * sx)
                .h(vis_h * sy)
                .native_surface(surface, SurfaceFit::Stretch);
            let mut viewport = el()
                .w(vis_w)
                .h(vis_h)
                .clip_rounded(screen_radius)
                .child(surface_node);
            if let Some((nx, ny)) = touch_dot {
                const DOT_SIZE: f32 = 24.0;
                viewport = viewport.child(
                    el().key(format!("touch-dot-{}", d.id))
                        .absolute(nx * vis_w - DOT_SIZE * 0.5, ny * vis_h - DOT_SIZE * 0.5)
                        .size(DOT_SIZE, DOT_SIZE)
                        .radius(DOT_SIZE * 0.5)
                        .fill(Color::WHITE.alpha(0.75))
                        .border(1.5, Color::BLACK.alpha(0.32))
                        .shadow(1.0, 6.0, Color::BLACK.alpha(0.28)),
                );
            }
            if flash {
                viewport = viewport.border(4.0, Color::srgba_u8(255, 0, 255, 255));
            }
            if input_active {
                viewport = attach_input(viewport, &d.id);
            }
            return el()
                .key(format!("stage-screen-wrap-{}", d.id))
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(120.0)
                .center()
                .child(
                    viewport
                        .key(format!("screen-{}", d.id))
                        .role("img")
                        .label(format!("{} screen", d.name)),
                );
        }
        _ => {
            let (hint, detail) = screen_hint(preview, is_relay, d.status);
            let mut body = col()
                .items_center()
                .gap(8.0)
                .padding(24.0)
                .max_w(320.0)
                .child(
                    icon(
                        if has_error {
                            &icons::ALERT
                        } else {
                            &icons::SMARTPHONE
                        },
                        24.0,
                    )
                    .color(if has_error {
                        p.c.danger.fg
                    } else {
                        p.c.text_muted
                    }),
                )
                .child(text(hint).font(p.ty.ui_medium).color(p.c.text_base));
            if !detail.is_empty() {
                body = body.child(
                    text(detail)
                        .font(p.ty.text_xsmall)
                        .color(p.c.text_muted)
                        .align(rune::Align::Center)
                        .wrap(),
                );
            }
            if preview.is_some_and(|pr| matches!(pr.state.status, PreviewStatus::PreparingDisplay))
            {
                return el()
                    .w_full()
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(120.0)
                    .center()
                    .role("status")
                    .child(body);
            }
            if preview
                .is_some_and(|pr| matches!(pr.state.status, PreviewStatus::CaptureUnavailable(_)))
            {
                body = body.child(
                    text("Retrying automatically…")
                        .font(p.ty.text_xsmall)
                        .color(p.c.text_muted),
                );
                if !is_relay || input_active {
                    let id = d.id.clone();
                    body = body.child(
                        Button::new(ButtonKind::Primary, "Retry", ButtonStyle::REGULAR)
                            .build(p)
                            .key(format!("retry-capture-{id}"))
                            .on_press(move |s: &mut State, tx: &mut Tx| {
                                s.previews.retry_capture(&id);
                                tx.instant();
                            }),
                    );
                }
                return el()
                    .w_full()
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(120.0)
                    .center()
                    .role("alert")
                    .child(body);
            }
            if let Some(err) = preview.and_then(|pr| pr.state.decode_error.clone()) {
                body = body.child(
                    text(err)
                        .font(p.ty.mono)
                        .color(p.c.danger.fg)
                        .align(rune::Align::Center)
                        .wrap()
                        .max_lines(3),
                );
            }
            el().w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(120.0)
                .center()
                .child(body)
        }
    };
    let screen = if flash {
        screen.border(4.0, Color::srgba_u8(255, 0, 255, 255))
    } else {
        screen
    };
    let screen = if input_active {
        attach_input(screen, &d.id)
    } else {
        screen
    };
    screen
        .key(format!("screen-{}", d.id))
        .role("img")
        .label(format!("{} screen", d.name))
}

/// Centered floating hardware dock directly below the frameless screen.
fn hardware_dock(d: &DeviceInfo, input_active: bool, show_labels: bool, p: Palette) -> El {
    let is_ios = matches!(d.platform, Platform::Ios | Platform::EmulatorIos);
    let keys: &[(&str, &'static Icon, Key)] = if is_ios {
        &[
            ("Home", &icons::KEY_HOME, Key::Home),
            ("Apps", &icons::KEY_RECENTS, Key::Recents),
            ("Vol −", &icons::VOL_DOWN, Key::VolumeDown),
            ("Vol +", &icons::VOL_UP, Key::VolumeUp),
            ("Lock", &icons::POWER, Key::Power),
        ]
    } else {
        &[
            ("Back", &icons::KEY_BACK, Key::Back),
            ("Home", &icons::KEY_HOME, Key::Home),
            ("Apps", &icons::KEY_RECENTS, Key::Recents),
            ("Vol −", &icons::VOL_DOWN, Key::VolumeDown),
            ("Vol +", &icons::VOL_UP, Key::VolumeUp),
            ("Power", &icons::POWER, Key::Power),
        ]
    };
    let mut dock = row()
        .h(DOCK_HEIGHT)
        .w_full()
        .min_w(0.0)
        .px(6.0)
        .items_center()
        .gap(2.0)
        .focus_group();

    for &(label, glyph, key) in keys {
        // Keep the same focus group and hit targets in both dock widths.
        if matches!(key, Key::VolumeDown | Key::Power) {
            dock = dock.child(el().w(6.));
        }
        let kind = match key {
            Key::VolumeDown | Key::VolumeUp | Key::Power => ButtonKind::Ghost,
            _ => ButtonKind::Keycap,
        };
        let id = d.id.clone();
        let text_label = if show_labels { label } else { "" };
        let btn = Button::new(kind, text_label, ButtonStyle::KEYCAP)
            .icon(glyph, 16.0)
            .disabled(!input_active)
            .build(p)
            .h(36.0)
            .min_w(36.0)
            .grow(1.)
            .px(6.)
            .radius(p.radius.md)
            .key(format!("key-{}-{label}", d.id))
            .label(format!("{label} key for {}", d.name))
            .help(if input_active {
                if key == Key::Recents && is_ios {
                    "App Switcher (background apps)".to_string()
                } else {
                    label.to_string()
                }
            } else {
                "Waiting for control session".to_string()
            })
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.send_key(&id, key);
                tx.instant();
            });
        dock = dock.child(btn);
    }
    dock
}

/// Scope and control state stay beside the device name, even when actions wrap.
pub(super) fn stage_status(s: &State, d: &DeviceInfo, p: Palette) -> El {
    let preview = s.preview_states.get(&d.id);
    let control = preview.map(|pr| pr.control());
    let relay = preview.and_then(|pr| pr.relay());
    if d.status == DeviceStatus::Offline && !s.relays.contains_key(&d.id) {
        return tone_chip(ChipKind::Neutral, "Offline", p);
    }
    if s.relays.contains_key(&d.id) {
        let (scope, active) = relay_scope_label(relay.unwrap_or(&RelayPhase::None), control);
        let is_p2p = s
            .preview_states
            .get(&d.id)
            .is_some_and(|t| t.state.transport == relay::RelayTransport::DirectP2p);
        let pill_label = if matches!(relay, Some(RelayPhase::Active)) {
            if is_p2p {
                format!("Direct P2P · {scope}")
            } else {
                format!("Relay · {scope}")
            }
        } else {
            scope.to_string()
        };
        let tone = if is_p2p || active {
            p.c.success
        } else {
            relay_tone(relay, p)
        };
        status_pill(p, &pill_label, tone).key(format!("relay-scope-{}", d.id))
    } else if matches!(control, Some(ControlState::Rejected(_))) {
        retry_control_button(d, p)
    } else {
        let (label, tone) = tile_status(s, d, p);
        let (label, tone) = if preview.is_none() {
            ("Connecting", p.c.warning)
        } else {
            (label, tone)
        };
        if label == "Live" {
            row()
                .key(format!("control-{}", d.id))
                .items_center()
                .gap(5.)
                .child(dot(tone.icon, 6.))
                .child(text(label).font(p.ty.text_xsmall).color(tone.fg))
        } else {
            status_pill(p, label, tone).key(format!("control-{}", d.id))
        }
    }
}

pub(super) fn stage_toolbar_actions(s: &State, d: &DeviceInfo, p: Palette) -> El {
    let is_relay = s.relays.contains_key(&d.id);
    let recording_started = s.previews.recording_started_at(&d.id);
    let divider = || el().size(1.0, 18.0).fill(p.c.border_muted);
    let action = |cmd: Command,
                  glyph: &'static Icon,
                  key: &str,
                  label: &str,
                  help: String,
                  selected: bool| {
        Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
            .icon(glyph, 16.)
            .selected(selected)
            .build(p)
            .key(key)
            .label(label)
            .help(help)
            .on_press(move |s: &mut State, tx: &mut Tx| run_command(s, cmd, tx))
    };
    let mut actions = row().items_center().gap(3.).child(action(
        Command::Screenshot,
        &icons::CAMERA,
        "device-screenshot",
        "Take screenshot",
        shortcut("Copy screenshot and save to Desktop", "⇧S"),
        false,
    ));
    if let Some(started) = recording_started {
        let secs = started.elapsed().as_secs();
        let rec_label = format!("{:02}:{:02}", secs / 60, secs % 60);
        actions = actions.child(
            Button::new(ButtonKind::Danger, rec_label, ButtonStyle::COMPACT)
                .icon(&icons::STOP, 12.0)
                .leading_dot(p.c.danger.fg)
                .build(p)
                .px(6.0)
                .key("device-record")
                .label("Stop recording")
                .help(shortcut("Stop recording and save video", "⇧R"))
                .on_press(|s: &mut State, tx: &mut Tx| run_command(s, Command::Record, tx)),
        );
    } else {
        actions = actions.child(action(
            Command::Record,
            &icons::RECORD,
            "device-record",
            "Record screen",
            shortcut("Record screen (1 GB total across devices)", "⇧R"),
            false,
        ));
    }
    actions = actions
        .child(action(
            Command::Type,
            &icons::KEYBOARD,
            "toggle-keyboard-bar",
            "Toggle quick text bar",
            shortcut("Type on device", "⇧T"),
            s.keyboard_bar_open,
        ))
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::MORE, 16.)
                .selected(
                    s.commands.mode == Some(CommandMode::More) || s.actions.is_installing(&d.id),
                )
                .build(p)
                .key("device-more")
                .label("More device actions")
                .help("Install, paste, copy ID and more")
                .on_press(|s: &mut State, tx: &mut Tx| open_commands(s, CommandMode::More, tx)),
        );

    if !is_relay && s.is_default_server(&s.device_server(&d.id)) {
        let share_state = s
            .remote_share_states
            .get(&d.id)
            .cloned()
            .unwrap_or_default();
        let (label, dot_color, selected) = match &share_state {
            RemoteShareStatus::Waiting { .. } => ("Shared", Some(p.c.text_accent), true),
            RemoteShareStatus::PendingApproval { .. } => ("Approve?", Some(p.c.warning.fg), true),
            RemoteShareStatus::Active { transport, .. } if transport == "p2p" => {
                ("Direct P2P", Some(p.c.success.fg), true)
            }
            RemoteShareStatus::Active { .. } => ("Guest Live", Some(p.c.success.fg), true),
            RemoteShareStatus::ConnectingPeer => ("Connecting…", Some(p.c.warning.fg), true),
            RemoteShareStatus::Connecting { .. } => ("Sharing…", Some(p.c.warning.fg), true),
            RemoteShareStatus::Idle | RemoteShareStatus::Error { .. } => {
                ("Share", None, s.share_open)
            }
        };
        let mut btn = Button::new(ButtonKind::Ghost, label, ButtonStyle::COMPACT)
            .icon(&icons::GLOBE, 16.0)
            .selected(selected);
        if let Some(color) = dot_color {
            btn = btn.leading_dot(color);
        }
        actions = actions.child(divider()).child(
            btn.build(p)
                .px(8.)
                .key("share-remote")
                .label(format!("Share {} globally", d.name))
                .help("Create a one-time E2EE invite link to share this device globally")
                .on_press(|s: &mut State, tx: &mut Tx| run_command(s, Command::Share, tx)),
        );
    }

    if is_relay {
        let id = d.id.clone();
        actions = actions.child(divider()).child(
            Button::new(ButtonKind::Danger, "Disconnect", ButtonStyle::COMPACT)
                .icon(&icons::DISCONNECT, 14.0)
                .build(p)
                .label("Disconnect relay")
                .help("Disconnect relay session")
                .key(format!("disconnect-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    let mut confirm = false;
                    if let Some(ctrl) = s.controls.get_mut(&id) {
                        ctrl.prompt = if matches!(ctrl.prompt, ControlPrompt::Disconnect) {
                            ControlPrompt::None
                        } else {
                            ControlPrompt::Disconnect
                        };
                        confirm = matches!(ctrl.prompt, ControlPrompt::Disconnect);
                    }
                    if confirm {
                        tx.focus(format!("disconnect-cancel-{id}"), true);
                    }
                    tx.instant();
                }),
        );
    }
    actions
}

fn retry_control_button(d: &DeviceInfo, p: Palette) -> El {
    let id = d.id.clone();
    Button::new(ButtonKind::Danger, "Busy · Retry", ButtonStyle::COMPACT)
        .leading_dot(p.c.danger.fg)
        .build(p)
        .label(format!("Retry control for {}", d.name))
        .key(format!("control-{}", d.id))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.apply_control(&id, true);
            tx.instant();
        })
}

/// Right inspector drawer (`Settings` / `Logs` / `Info`).
pub(super) fn right_inspector(
    s: &State,
    selected: Option<&DeviceInfo>,
    width: f32,
    p: Palette,
) -> El {
    let top = row()
        .w_full()
        .h(52.0)
        .px(8.0)
        .items_center()
        .gap(8.0)
        .child(inspector_segmented_tabs(s, selected, p))
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::INSPECTOR, 16.0)
                .build(p)
                .key("toggle-inspector")
                .label("Hide inspector")
                .help(shortcut("Hide inspector", "⇧B"))
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.inspector_open = false;
                    tx.instant();
                }),
        );

    let body = if let Some(d) = selected {
        let preview = s.preview_states.get(&d.id);
        let is_relay = s.relays.contains_key(&d.id);
        let input_active = s.input_active(&d.id);
        let pane = match s.use_tab {
            UseTab::Dev => dev_section(s, d, input_active, p).key(format!("pane-dev-{}", d.id)),
            UseTab::Logs => logs_pane(s, d, p).key(format!("pane-logs-{}", d.id)),
            UseTab::Info => {
                info_pane(s, d, preview, is_relay, p).key(format!("pane-info-{}", d.id))
            }
        };
        col()
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .padding(12.0)
            .child(pane)
    } else {
        col()
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .center()
            .padding(20.0)
            .child(
                text("No device selected")
                    .font(p.ty.text_xsmall)
                    .color(p.c.text_muted),
            )
    };

    col()
        .w(width)
        .min_w(width)
        .max_w(width)
        .h_full()
        .min_h(0.0)
        .fill(p.c.bg_base)
        .radius(p.radius.xl)
        .clip_rounded(p.radius.xl)
        .border(1., p.c.border_muted)
        .child(top)
        .child(body)
}

/// Segmented switcher: `[Sliders (Dev) | Terminal (Logs) | Info]`.
fn inspector_segmented_tabs(s: &State, selected: Option<&DeviceInfo>, p: Palette) -> El {
    let t = &p.c;
    let mut track = row().grow(1.0).h(32.).gap(2.);
    let tabs: &[(UseTab, &str, &'static Icon)] = &[
        (UseTab::Info, "Info", &icons::INFO),
        (UseTab::Dev, "Dev", &icons::SLIDERS),
        (UseTab::Logs, "Logs", &icons::TERMINAL),
    ];

    for &(tab, label, glyph) in tabs {
        let active = s.use_tab == tab;
        let selected_id = selected.map(|d| d.id.clone());
        let selected_platform = selected.map(|d| d.platform);
        let mut item = el()
            .key(format!("tab-{label}"))
            .role("tab")
            .label(label)
            .help(label)
            .checked(active)
            .focusable(true)
            .press_on_return()
            .focus_ring(1.5, 1.0, p.c.border_focus)
            .grow(1.0)
            .h_full()
            .min_w(0.0)
            .radius(p.radius.md)
            .center()
            .child(
                row()
                    .items_center()
                    .gap(4.0)
                    .child(icon(glyph, 14.0).color(if active { t.text_base } else { t.text_muted }))
                    .child(text(label).font(p.ty.text_xsmall).color(if active {
                        t.text_base
                    } else {
                        t.text_muted
                    })),
            )
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.use_tab = tab;
                if tab == UseTab::Dev
                    && let Some(id) = &selected_id
                    && selected_platform.is_some_and(|plat| {
                        matches!(plat, Platform::Android | Platform::EmulatorAndroid)
                    })
                    && !s.controls.get(id).is_some_and(|c| c.dev.is_open())
                {
                    if let Some(ctrl) = s.controls.get_mut(id) {
                        ctrl.dev.open();
                    }
                    if s.input_active(id) {
                        s.request_dev(id, DevSettingAction::Read);
                    }
                }
                tx.instant();
            });
        if active {
            item = item.fill(t.layer_02);
        } else {
            item = item.hover(t.hover).press(t.pressed);
        }
        track = track.child(item);
    }
    track
}

/// Device details and measured stream statistics. Keep input in the stage.
fn info_pane(
    s: &State,
    d: &DeviceInfo,
    preview: Option<&TilePreview>,
    is_relay: bool,
    p: Palette,
) -> El {
    let pane = col()
        .w_full()
        .grow(1.)
        .min_w(0.)
        .min_h(0.)
        .scroll(ScrollSpec::default());
    let (screen_w, screen_h) = preview
        .and_then(|pr| pr.state.screen)
        .unwrap_or((d.screen_width, d.screen_height));
    let stream_text = if is_relay {
        relay_label(preview)
    } else {
        compact_stream_label(preview)
    };

    let heading = |label: &str| text(label).font(p.ty.ui_compact).color(p.c.text_base);
    let mut specs = col()
        .key(format!("info-specs-{}", d.id))
        .w_full()
        .min_w(0.)
        .px(4.)
        .gap(4.)
        .child(heading("Device"));
    if let Some(model) = display_model(d.model.as_deref()) {
        specs = specs.child(spec_row("Model", model.to_string(), p));
    }
    let platform = platform_label(d.platform);
    let system = match d.os_version.as_deref().filter(|v| !v.is_empty()) {
        Some(v) => format!("{platform} {v}"),
        None => platform.to_string(),
    };
    specs = specs.child(spec_row("System", system, p));
    if screen_w > 0 && screen_h > 0 {
        specs = specs.child(metric_row(
            "Display",
            format!("{screen_w} × {screen_h}"),
            "",
            p,
        ));
    }
    if let Some(battery) = d.battery_level {
        let pct = (battery.clamp(0.0, 1.0) * 100.0).round() as u32;
        specs = specs.child(spec_row("Battery", format!("{pct}%"), p));
    }
    specs = specs
        .child(el().h(8.))
        .child(heading("Connection"))
        .child(spec_row("Status", stream_text, p));
    if !is_relay && let Some(server) = s.server_label(&d.id) {
        specs = specs.child(spec_row("Host", server, p));
    }
    if is_relay {
        let transport_label =
            if preview.is_some_and(|t| t.state.transport == relay::RelayTransport::DirectP2p) {
                "Direct P2P (QUIC)"
            } else {
                "Relay (E2EE)"
            };
        specs = specs.child(spec_row("Transport", transport_label.to_string(), p));
    }
    let live = preview
        .filter(|pr| pr.state.status == PreviewStatus::Live && pr.state.decode_error.is_none());
    if let Some(pr) = live
        && let Some(sample) = pr.state.sample.filter(|v| v.at.elapsed().as_secs() < 4)
    {
        specs = specs
            .child(metric_row(
                "Frame rate",
                format!("{:.1}", sample.fps),
                "fps",
                p,
            ))
            .child(metric_row(
                "Video bitrate",
                format!("{:.2}", sample.mbps),
                "Mbps",
                p,
            ))
            .child(
                metric_row("Decode delay", format!("{:.1}", sample.delay_ms), "ms", p)
                    .help("Local decode queue and processing time, averaged over the last sample"),
            );
    }
    if let Some(dropped) = s.controls.get(&d.id).map(|c| c.dropped).filter(|&n| n > 0) {
        specs = specs.child(
            text(format!("{dropped} input events dropped"))
                .key("info-input-dropped")
                .w_full()
                .min_w(0.0)
                .h(18.0)
                .font(p.ty.text_xsmall)
                .color(p.c.warning.fg)
                .truncate(),
        );
    }

    let expanded = s.advanced_details;
    specs = specs.child(el().h(8.)).child(
        row()
            .w_full()
            .h(32.)
            .gap(6.)
            .items_center()
            .radius(p.radius.md)
            .key("advanced-details")
            .role("button")
            .focusable(true)
            .press_on_return()
            .focus_ring(1.5, 0., p.c.border_focus)
            .hover(p.c.hover)
            .label(if expanded {
                "Hide advanced details"
            } else {
                "Show advanced details"
            })
            .on_press(|s: &mut State, tx: &mut Tx| {
                s.advanced_details = !s.advanced_details;
                if s.advanced_details {
                    tx.scroll_into_view("advanced-content");
                }
                tx.instant();
            })
            .child(
                icon(
                    if expanded {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::NEXT
                    },
                    14.,
                )
                .color(p.c.icon_muted),
            )
            .child(
                text("Advanced details")
                    .font(p.ty.text_xsmall)
                    .color(p.c.text_muted),
            ),
    );
    if expanded {
        let mut details = col()
            .key("advanced-content")
            .w_full()
            .min_w(0.)
            .gap(4.)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .child(
                        text("Device ID")
                            .font(p.ty.text_xsmall)
                            .color(p.c.text_muted),
                    )
                    .child(spacer())
                    .child(overview::copy_id_button(d, p)),
            )
            .child(
                text(d.id.clone())
                    .key("info-device-id")
                    .w_full()
                    .min_w(0.)
                    .font(p.ty.mono)
                    .color(p.c.text_base)
                    .wrap_anywhere(),
            );
        if let Some(hint) = live.and_then(|pr| pr.state.hint.as_ref()) {
            details = details
                .child(el().h(4.))
                .child(
                    text("Encoder target")
                        .font(p.ty.text_xsmall)
                        .color(p.c.text_muted),
                )
                .child(
                    text(hint_summary(hint))
                        .w_full()
                        .min_w(0.)
                        .wrap()
                        .font(p.ty.mono)
                        .color(p.c.text_base),
                );
        }
        specs = specs.child(details);
    }
    pane.child(specs)
}

fn compact_stream_label(preview: Option<&TilePreview>) -> String {
    let Some(preview) = preview else {
        return "Connecting…".to_string();
    };
    if let Some(err) = &preview.state.decode_error {
        return format!("Decode error: {err}");
    }
    match &preview.state.status {
        PreviewStatus::Connecting(None) => "Connecting…".to_string(),
        PreviewStatus::Connecting(Some(err)) => format!("Reconnecting · {err}"),
        PreviewStatus::PreparingDisplay => "Preparing iPhone…".to_string(),
        PreviewStatus::Waiting => "Waiting for video…".to_string(),
        PreviewStatus::CaptureUnavailable(_) => "Capture unavailable".to_string(),
        PreviewStatus::Ended(reason) => format!("Ended · {reason}"),
        PreviewStatus::Live => "Live".into(),
    }
}

fn spec_row(label: &str, value: String, p: Palette) -> El {
    let content = text(value.clone()).font(p.ty.ui_compact.features("'tnum' 1"));
    info_field(label, content.help_when_truncated(value), p)
}

fn metric_row(label: &str, mut value: String, unit: &str, p: Palette) -> El {
    // Preserve the complete reading as one accessible, right-aligned string.
    let start = value.len() + 1;
    if !unit.is_empty() {
        value.push(' ');
        value.push_str(unit);
    }
    let mut content = text(value.clone()).font(p.ty.mono);
    if !unit.is_empty() {
        content = content.spans([rune::Span::new(start, value.len()).color(p.c.text_muted)]);
    }
    info_field(label, content.help_when_truncated(value), p)
}

fn info_field(label: &str, content: El, p: Palette) -> El {
    row()
        .key(format!("info-field-{label}"))
        .w_full()
        .min_w(0.0)
        .h(24.0)
        .items_center()
        .gap(10.0)
        .child(text(label).font(p.ty.text_xsmall).color(p.c.text_muted))
        .child(
            content
                .color(p.c.text_base.mix(p.c.text_muted, 0.25))
                .align(rune::Align::End)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
}

/// Live device logcat / iOS syslog viewer inside the right inspector.
fn logs_pane(s: &State, d: &DeviceInfo, p: Palette) -> El {
    let t = &p.c;
    let query = s.logs_search.text.trim().to_ascii_lowercase();
    let lines: Vec<String> = s
        .preview_states
        .get(&d.id)
        .map(|pr| {
            pr.state
                .logs
                .iter()
                .filter(|line| query.is_empty() || line.to_ascii_lowercase().contains(&query))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let count = lines.len();
    let clear_id = d.id.clone();

    let header = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(8.0)
        .child(
            text(format!("{count} line{}", plural(count)))
                .font(p.ty.text_xsmall)
                .color(t.text_muted),
        )
        .child(spacer())
        .child(
            Button::new(ButtonKind::Ghost, "Clear", ButtonStyle::COMPACT)
                .icon(&icons::TRASH, 15.0)
                .disabled(count == 0)
                .build(p)
                .key(format!("logs-clear-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.previews.clear_logs(&clear_id);
                    if let Some(tile) = s.preview_states.get_mut(&clear_id) {
                        tile.state.logs.clear();
                        tile.state.last_log = None;
                    }
                    tx.instant();
                }),
        );

    let filter_box = input_frame(
        p,
        row()
            .w_full()
            .min_w(0.0)
            .h(34.0)
            .px(10.0)
            .items_center()
            .gap(8.0),
    )
    .child(icon(&icons::SEARCH, 15.0).color(t.text_muted))
    .child(
        text_input(&s.logs_search, p.ty.ui)
            .key("logs-filter")
            .label("Filter logs")
            .single_line()
            .placeholder("Filter logs…", t.text_muted)
            .color(t.text_base)
            .grow(1.0)
            .min_w(0.0)
            .on_edit(|s: &mut State| &mut s.logs_search),
    );

    let list = if lines.is_empty() {
        el().w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(100.0)
            .radius(p.radius.lg)
            .fill(p.c.bg_deep)
            .border(1.0, p.c.border_muted)
            .center()
            .child(
                col()
                    .items_center()
                    .gap(6.0)
                    .child(icon(&icons::TERMINAL, 18.0).color(t.text_faint))
                    .child(
                        text("No device logs yet")
                            .font(p.ty.text_xsmall)
                            .color(t.text_muted),
                    ),
            )
    } else {
        let mut inner = col().w_full().min_w(0.0).gap(4.0).padding(10.0);
        for (idx, line) in lines.iter().rev().enumerate() {
            inner = inner.child(
                text(line.clone())
                    .key(format!("log-{}-{idx}", d.id))
                    .w_full()
                    .min_w(0.0)
                    .font(p.ty.mono)
                    .color(p.c.text_base)
                    .wrap(),
            );
        }
        col()
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(100.0)
            .radius(p.radius.lg)
            .fill(p.c.bg_deep)
            .border(1.0, p.c.border_muted)
            .scroll(ScrollSpec::default())
            .scroll_edge_fade(14.0)
            .child(inner)
    };

    col()
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .gap(8.0)
        .child(header)
        .child(filter_box)
        .child(list)
}

fn control_confirm_banner(s: &State, d: &DeviceInfo, server: &str, p: Palette) -> El {
    let yes_id = d.id.clone();
    let cancel_id = d.id.clone();
    let escape_id = d.id.clone();
    let server_label = s
        .servers
        .iter()
        .find(|entry| entry.base_url == server)
        .map(ServerInfo::label)
        .unwrap_or_else(|| server.to_string());
    let question = format!("Take control of {} on {server_label}?", d.name);
    row()
        .w_full()
        .max_w(540.0)
        .items_center()
        .gap(10.0)
        .px(12.0)
        .py(8.0)
        .radius(p.radius.lg)
        .fill(p.c.warning.bg)
        .border(1.0, p.c.warning.border)
        .role("dialog")
        .label(question.clone())
        .focus_return(format!("control-{}", d.id))
        .on_escape(move |s: &mut State, tx: &mut Tx| {
            s.confirm_control(&escape_id, false);
            tx.instant();
        })
        .child(
            text(question.clone())
                .font(p.ty.text_xsmall)
                .color(p.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .help_when_truncated(question),
        )
        .child(
            Button::new(ButtonKind::Primary, "Allow", ButtonStyle::COMPACT)
                .build(p)
                .key(format!("control-yes-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    if let Some(enabling) = s.confirm_control(&yes_id, true) {
                        s.apply_control(&yes_id, enabling);
                    }
                    tx.instant();
                }),
        )
        .child(
            Button::new(ButtonKind::Ghost, "Cancel", ButtonStyle::COMPACT)
                .build(p)
                .key(format!("control-cancel-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.confirm_control(&cancel_id, false);
                    tx.instant();
                }),
        )
}

fn disconnect_confirm_banner(d: &DeviceInfo, p: Palette) -> El {
    let yes = d.id.clone();
    let cancel = d.id.clone();
    let escape = d.id.clone();
    row()
        .w_full()
        .max_w(540.0)
        .items_center()
        .gap(10.0)
        .px(12.0)
        .py(8.0)
        .radius(p.radius.lg)
        .fill(p.c.danger.bg)
        .border(1.0, p.c.danger.border)
        .role("dialog")
        .label("Disconnect remote session?")
        .focus_return(format!("disconnect-{}", d.id))
        .on_escape(move |s: &mut State, tx: &mut Tx| {
            if let Some(ctrl) = s.controls.get_mut(&escape) {
                ctrl.prompt = ControlPrompt::None;
            }
            tx.instant();
        })
        .child(
            text("Disconnect this remote session? The one-time code cannot be reused.")
                .font(p.ty.text_xsmall)
                .color(p.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(
            Button::new(ButtonKind::Danger, "Disconnect", ButtonStyle::COMPACT)
                .build(p)
                .key(format!("disconnect-yes-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.disconnect_relay(&yes);
                    tx.instant();
                }),
        )
        .child(
            Button::new(ButtonKind::Ghost, "Cancel", ButtonStyle::COMPACT)
                .build(p)
                .key(format!("disconnect-cancel-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    if let Some(ctrl) = s.controls.get_mut(&cancel) {
                        ctrl.prompt = ControlPrompt::None;
                    }
                    tx.instant();
                }),
        )
}

fn busy_banner(d: &DeviceInfo, reason: &str, p: Palette) -> El {
    let retry_id = d.id.clone();
    row()
        .w_full()
        .max_w(540.0)
        .items_center()
        .gap(10.0)
        .px(12.0)
        .py(8.0)
        .radius(p.radius.lg)
        .fill(p.c.danger.bg)
        .border(1.0, p.c.danger.border)
        .child(icon(&icons::ALERT, 14.0).color(p.c.danger.fg))
        .child(
            text(format!("Device in use · {reason}"))
                .font(p.ty.text_xsmall)
                .color(p.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .live_region(rune::LiveRegion::Polite),
        )
        .child(
            Button::new(ButtonKind::Secondary, "Retry", ButtonStyle::COMPACT)
                .build(p)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    if let Some(enabling) = s.press_control(&retry_id) {
                        s.apply_control(&retry_id, enabling);
                    }
                    tx.instant();
                }),
        )
}

fn attach_input(screen: El, id: &str) -> El {
    let drag_id = id.to_string();
    screen.on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
        match drag.phase {
            Phase::Down => s.pointer_down(&drag_id, drag),
            Phase::Move => s.pointer_move(&drag_id, drag),
            Phase::Up if drag.cancelled() => s.pointer_cancel(&drag_id),
            Phase::Up => s.pointer_up(&drag_id, drag),
        }
        if s.show_taps_enabled(&drag_id) {
            tx.instant();
        }
    })
}

/// Inline text input above the hardware keys.
fn text_row(d: &DeviceInfo, control: &TileControl, input_active: bool, p: Palette) -> El {
    let t = &p.c;
    let edit_id = d.id.clone();
    let submit_id = d.id.clone();
    let send_id = d.id.clone();
    let can_send = input_active && !control.text.text.trim().is_empty();
    let field = row()
        .grow(1.)
        .min_w(0.)
        .h(36.)
        .px(9.)
        .items_center()
        .radius(p.radius.md)
        .focus_within_ring(1., 0., t.border_focus)
        .child(
            text_input(&control.text, p.ty.ui_compact)
                .key(format!("text-{}", d.id))
                .label(format!("Text input for {}", d.name))
                .single_line()
                .placeholder("Type text to send…", t.text_faint)
                .color(t.text_base)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(move |s: &mut State| {
                    &mut s.controls.get_mut(&edit_id).expect("tile control").text
                })
                .on_submit(move |s: &mut State, tx: &mut Tx| {
                    if s.input_active(&submit_id) {
                        s.send_text(&submit_id);
                        tx.instant();
                    }
                }),
        );
    let send = Button::new(ButtonKind::Primary, "Send", ButtonStyle::REGULAR)
        .icon(&icons::SEND, 15.0)
        .disabled(!can_send)
        .build(p)
        .h(36.0)
        .px(14.0)
        .key(format!("send-{}", d.id))
        .label(format!("Send text to {}", d.name))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.send_text(&send_id);
            tx.instant();
        });
    row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(8.0)
        .child(field)
        .child(send)
}

fn screen_hint(
    preview: Option<&TilePreview>,
    is_relay: bool,
    status: DeviceStatus,
) -> (String, String) {
    let Some(preview) = preview else {
        if status == DeviceStatus::Offline && !is_relay {
            return (
                "Device offline".to_string(),
                "Reconnect the cable or agent to resume".to_string(),
            );
        }
        return (
            "Connecting…".to_string(),
            if is_relay {
                "Starting remote session".to_string()
            } else {
                "Opening live stream".to_string()
            },
        );
    };
    if preview.state.decode_error.is_some() {
        return ("Video decode error".to_string(), String::new());
    }
    match &preview.state.status {
        PreviewStatus::Connecting(None) => (
            "Connecting…".to_string(),
            "Opening live video stream".to_string(),
        ),
        PreviewStatus::Connecting(Some(err)) => ("Reconnecting…".to_string(), err.clone()),
        PreviewStatus::PreparingDisplay => (
            "Preparing iPhone…".to_string(),
            "Setting up the Developer Disk Image. Keep the iPhone unlocked and connected to USB."
                .to_string(),
        ),
        PreviewStatus::CaptureUnavailable(message) => {
            ("Screen unavailable".to_string(), message.clone())
        }
        PreviewStatus::Waiting => (
            "Waiting for video…".to_string(),
            "Stream connected".to_string(),
        ),
        PreviewStatus::Live => (
            "Live".to_string(),
            "Waiting for the first display frame".into(),
        ),
        PreviewStatus::Ended(reason) => ("Session ended".to_string(), reason.clone()),
    }
}

pub(super) fn tile_status(s: &State, d: &DeviceInfo, p: Palette) -> (&'static str, StateColors) {
    let preview = s.preview_states.get(&d.id);
    if s.relays.contains_key(&d.id) {
        relay_status(preview.and_then(|pr| pr.relay()), p)
    } else if d.status != DeviceStatus::Offline
        && let Some(pr) = preview
        && (s.focused.as_deref() == Some(d.id.as_str())
            || matches!(pr.control(), ControlState::Active))
    {
        match (&pr.state.status, pr.control()) {
            _ if pr.state.decode_error.is_some() => ("No video", p.c.danger),
            (PreviewStatus::Ended(_), _) => ("Ended", neutral_status(p)),
            (PreviewStatus::PreparingDisplay, _) => ("Preparing", p.c.warning),
            (PreviewStatus::CaptureUnavailable(_), _) => ("No video", p.c.danger),
            (_, ControlState::Rejected(_)) => ("In Use", p.c.warning),
            (PreviewStatus::Live, ControlState::Active) => ("Live", p.c.success),
            (PreviewStatus::Live, ControlState::Off) if d.status == DeviceStatus::Busy => {
                ("In Use", p.c.warning)
            }
            (PreviewStatus::Live, ControlState::Off) => ("Viewing", p.c.info),
            _ => ("Connecting", p.c.warning),
        }
    } else {
        status_label(d.status, p)
    }
}
