//! Center frameless device viewport, floating hardware dock, and the
//! Apple Device Hub–style right inspector ([Settings | Logs | Info]).

use super::*;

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
    let mut used_h = 32.0 + 46.0 + 12.0; // py(16)*2 + dock(46) + gap(12)
    if s.keyboard_bar_open && s.controls.contains_key(&d.id) {
        used_h += 54.0 + 12.0;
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

    if s.keyboard_bar_open
        && let Some(ctrl) = s.controls.get(&d.id)
    {
        stage = stage.child(
            el().key("stage-keyboard-bar")
                .w_full()
                .max_w(460.0)
                .padding(9.0)
                .radius(13.0)
                .continuous_corners()
                .fill(p.dock)
                .border_gradient(1.0, p.border_top, p.border_bottom)
                .shadow(4.0, 14.0, p.t.shadow_soft)
                .child(text_row(d, ctrl, input_active, p)),
        );
    }

    stage = stage.child(hardware_dock(d, input_active, stage_w, p).key("stage-dock"));

    // Floating zero-layout-shift overlays: drag-drop target banner & status toast.
    if s.drop_hover && !is_relay {
        let ext = if matches!(d.platform, Platform::Ios | Platform::EmulatorIos) {
            ".ipa"
        } else {
            ".apk"
        };
        stage = stage.child(
            row()
                .key("stage-drop-overlay")
                .absolute(20.0, 16.0)
                .px(14.0)
                .py(9.0)
                .items_center()
                .gap(8.0)
                .radius(11.0)
                .continuous_corners()
                .fill(p.accent(0).alpha(if p.dark { 0.92 } else { 0.94 }))
                .shadow(6.0, 20.0, p.t.shadow)
                .child(icon(&icons::PACKAGE, 15.0).color(Color::WHITE))
                .child(
                    text(format!("Drop {ext} to install on {}", d.name))
                        .font(ACTION_COMPACT)
                        .color(Color::WHITE),
                ),
        );
    } else if let Some(toast) = &s.toast {
        let tone = if toast.ok { p.accent(4) } else { p.accent(2) };
        stage = stage.child(
            row()
                .key("stage-toast")
                .absolute(20.0, 16.0)
                .max_w((stage_w - 40.0).max(200.0))
                .px(13.0)
                .py(8.0)
                .items_center()
                .gap(8.0)
                .radius(11.0)
                .continuous_corners()
                .fill(p.dock)
                .border(1.0, tone.alpha(0.45))
                .shadow(6.0, 20.0, p.t.shadow)
                .child(el().size(7.0, 7.0).radius(4.0).fill(tone))
                .child(
                    text(toast.message.clone())
                        .font(CAPTION)
                        .color(p.t.text)
                        .truncate(),
                ),
        );
    }

    stage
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
            let mut viewport = el().w(vis_w).h(vis_h).clip_rounded(0.0).child(surface_node);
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
                        p.accent(2)
                    } else {
                        p.t.text_secondary
                    }),
                )
                .child(text(hint).font(SECTION).color(p.t.text));
            if !detail.is_empty() {
                body = body.child(
                    text(detail)
                        .font(CAPTION)
                        .color(p.t.text_secondary)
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
                        .font(CAPTION)
                        .color(p.t.text_secondary),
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
                        .font(MONO_CAPTION)
                        .color(p.accent(2))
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
fn hardware_dock(d: &DeviceInfo, input_active: bool, stage_w: f32, p: Palette) -> El {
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
    let show_labels = stage_w >= if is_ios { 480.0 } else { 560.0 };

    let mut dock = row()
        .h(46.0)
        .max_w_full()
        .min_w(0.0)
        .px(6.0)
        .items_center()
        .gap(4.0)
        .radius(23.0)
        .continuous_corners()
        .fill(p.dock)
        .border_gradient(1.0, p.border_top, p.border_bottom)
        .shadow(6.0, 18.0, p.t.shadow_soft)
        .focus_group();

    for &(label, glyph, key) in keys {
        let id = d.id.clone();
        let text_label = if show_labels { label } else { "" };
        let mut btn = Button::new(ButtonKind::Keycap, text_label, ButtonStyle::KEYCAP)
            .icon(glyph, 16.0)
            .disabled(!input_active)
            .build(p)
            .h(36.0)
            .min_w(38.0)
            .radius(18.0)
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
        if show_labels {
            btn = btn.px(12.0);
        } else {
            btn = btn.px(9.0);
        }
        dock = dock.child(btn);
    }
    dock
}

/// Topbar right-side controls for the selected device on the stage.
#[allow(clippy::too_many_arguments)]
pub(super) fn stage_toolbar_actions(
    s: &State,
    d: &DeviceInfo,
    control: Option<&ControlState>,
    relay: Option<&RelayPhase>,
    p: Palette,
    is_relay: bool,
    show_right: bool,
    compact: bool,
) -> El {
    let mut actions = row().items_center().gap(8.0);

    if !is_relay && s.is_default_server(&s.device_server(&d.id)) {
        let share_state = s
            .remote_share_states
            .get(&d.id)
            .cloned()
            .unwrap_or_default();
        let (label, dot_color, selected) = match &share_state {
            RemoteShareStatus::Waiting { .. } => ("Shared", Some(p.accent(0)), true),
            RemoteShareStatus::PendingApproval { .. } => ("Approve?", Some(p.accent(3)), true),
            RemoteShareStatus::Active { transport, .. } if transport == "p2p" => {
                ("Direct P2P", Some(p.accent(4)), true)
            }
            RemoteShareStatus::Active { .. } => ("Guest Live", Some(p.accent(4)), true),
            RemoteShareStatus::ConnectingPeer => ("Connecting…", Some(p.accent(3)), true),
            RemoteShareStatus::Connecting { .. } => ("Sharing…", Some(p.accent(3)), true),
            RemoteShareStatus::Idle | RemoteShareStatus::Error { .. } => {
                ("Share", None, s.share_open)
            }
        };
        let mut btn = Button::new(ButtonKind::Secondary, label, ButtonStyle::COMPACT)
            .icon(&icons::GLOBE, 15.0)
            .selected(selected);
        if let Some(color) = dot_color {
            btn = btn.leading_dot(color);
        }
        let share_id = d.id.clone();
        actions = actions.child(
            btn.build(p)
                .key("share-remote")
                .label(format!("Share {} globally", d.name))
                .help("Create a one-time E2EE invite link to share this device globally")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.pairing_open = false;
                    s.share_open = !s.share_open;
                    s.share_form.copied = None;
                    if s.share_open {
                        s.remote_share.refresh(s.base_url.clone(), share_id.clone());
                        tx.focus("share-create", true);
                    }
                    tx.instant();
                }),
        );
    }

    actions = actions.child(
        Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
            .icon(&icons::CAMERA, 16.0)
            .build(p)
            .key("device-screenshot")
            .label("Take screenshot")
            .help("Copy PNG screenshot to clipboard and save to Desktop")
            .on_press({
                let shot_id = d.id.clone();
                let shot_name = d.name.clone();
                move |s: &mut State, tx: &mut Tx| {
                    s.take_screenshot(&shot_id, &shot_name, tx);
                    tx.instant();
                }
            }),
    );

    let recording_started = s.previews.recording_started_at(&d.id);
    if let Some(started) = recording_started {
        let secs = started.elapsed().as_secs();
        let rec_label = format!("{:02}:{:02}", secs / 60, secs % 60);
        let rec_id = d.id.clone();
        let rec_name = d.name.clone();
        actions = actions.child(
            Button::new(ButtonKind::Danger, rec_label, ButtonStyle::COMPACT)
                .icon(&icons::STOP, 12.0)
                .leading_dot(p.accent(2))
                .build(p)
                .key("device-record")
                .label("Stop recording")
                .help("Stop recording and save video")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.toggle_recording(&rec_id, &rec_name);
                    tx.instant();
                }),
        );
    } else {
        let rec_id = d.id.clone();
        let rec_name = d.name.clone();
        actions = actions.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::RECORD, 16.0)
                .build(p)
                .key("device-record")
                .label("Record screen")
                .help("Record screen manually (1 GB total across devices)")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.toggle_recording(&rec_id, &rec_name);
                    tx.instant();
                }),
        );
    }

    if !is_relay {
        let is_ios = matches!(d.platform, Platform::Ios | Platform::EmulatorIos);
        let installing = s.actions.is_installing(&d.id);
        let inst_id = d.id.clone();
        let inst_name = d.name.clone();
        let inst_platform = d.platform;
        actions = actions.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::PACKAGE, 16.0)
                .selected(installing)
                .disabled(installing)
                .build(p)
                .key("device-install-app")
                .label(if is_ios { "Install IPA" } else { "Install APK" })
                .help(if is_ios {
                    "Install .ipa app (or drag & drop onto screen)"
                } else {
                    "Install .apk app (or drag & drop onto screen)"
                })
                .on_press(move |_s: &mut State, tx: &mut Tx| {
                    let ext = if is_ios { "ipa" } else { "apk" };
                    let title = if is_ios {
                        "Install iOS App (.ipa)"
                    } else {
                        "Install Android App (.apk)"
                    };
                    let opts = rune::FileDialogOptions {
                        title: title.into(),
                        ..Default::default()
                    }
                    .filter(if is_ios { "iOS App" } else { "Android App" }, &[ext]);
                    let id = inst_id.clone();
                    let name = inst_name.clone();
                    tx.open_file(opts, move |s: &mut State, result, tx| {
                        if let Ok(Some(path)) = result {
                            s.install_package_file(&id, &name, inst_platform, path);
                            tx.instant();
                        }
                    });
                }),
        );
    }

    let paste_id = d.id.clone();
    actions = actions.child(
        Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
            .icon(&icons::PASTE, 16.0)
            .disabled(!s.input_active(&d.id))
            .build(p)
            .key("device-paste-clipboard")
            .label("Paste clipboard to device")
            .help("Send your computer clipboard text directly to the device")
            .on_press(move |_s: &mut State, tx: &mut Tx| {
                let id = paste_id.clone();
                tx.read_clipboard(move |s: &mut State, content, tx| {
                    let text = content.text().to_string();
                    s.paste_clipboard_text(&id, &text);
                    tx.instant();
                });
            }),
    );

    actions = actions.child(
        Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
            .icon(&icons::KEYBOARD, 16.0)
            .selected(s.keyboard_bar_open)
            .build(p)
            .key("toggle-keyboard-bar")
            .label("Toggle quick text bar")
            .help("Type text to device")
            .on_press(|s: &mut State, tx: &mut Tx| {
                s.keyboard_bar_open = !s.keyboard_bar_open;
                tx.instant();
            }),
    );

    if is_relay {
        let id = d.id.clone();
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
            p.accent(4)
        } else {
            relay_tone(relay, p)
        };
        actions = actions
            .child(
                status_pill(&pill_label, tone, tone.alpha(0.14), p.t.text)
                    .key(format!("relay-scope-{}", d.id)),
            )
            .child(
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
    } else if !s.preview_states.get(&d.id).is_some_and(|pr| {
        matches!(
            pr.state.status,
            PreviewStatus::PreparingDisplay | PreviewStatus::CaptureUnavailable(_)
        )
    }) {
        // A working control socket does not mean video is live.
        actions = actions.child(control_status_badge(d, control, p));
    }

    if !show_right {
        actions = actions.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::INSPECTOR, 16.0)
                .build(p)
                .key("reveal-inspector")
                .label("Show inspector")
                .help("Show inspector")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.reveal_inspector(compact);
                    tx.instant();
                }),
        );
    }
    actions
}

/// Quiet live-control status indicator for LAN devices; control stays active
/// automatically, and only surfaces a Retry button if another teammate holds
/// the exclusive control lease.
fn control_status_badge(d: &DeviceInfo, control: Option<&ControlState>, p: Palette) -> El {
    let id = d.id.clone();
    match control.cloned().unwrap_or_default() {
        ControlState::Active => status_pill(
            "Live",
            p.accent(4),
            p.accent(4).alpha(if p.dark { 0.16 } else { 0.12 }),
            p.t.text,
        )
        .key(format!("control-{}", d.id)),
        ControlState::Connecting | ControlState::Off => status_pill(
            "Connecting…",
            p.accent(3),
            p.accent(3).alpha(if p.dark { 0.16 } else { 0.12 }),
            p.t.text,
        )
        .key(format!("control-{}", d.id)),
        ControlState::Rejected(_) => {
            Button::new(ButtonKind::Danger, "Busy · Retry", ButtonStyle::COMPACT)
                .leading_dot(p.accent(2))
                .build(p)
                .label(format!("Retry control for {}", d.name))
                .key(format!("control-{}", d.id))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.apply_control(&id, true);
                    tx.instant();
                })
        }
    }
}

/// Right inspector drawer (`Settings` / `Logs` / `Info`), modeled after
/// Apple Device Hub's top-right 3-icon segmented inspector.
pub(super) fn right_inspector(
    s: &State,
    selected: Option<&DeviceInfo>,
    width: f32,
    p: Palette,
) -> El {
    let top = row()
        .w_full()
        .h(52.0)
        .px(12.0)
        .items_center()
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.hairline)
        .child(inspector_segmented_tabs(s, selected, p))
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::INSPECTOR, 16.0)
                .build(p)
                .key("toggle-inspector")
                .label("Hide inspector")
                .help("Hide inspector")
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
            UseTab::Input => info_pane(s, d, preview, is_relay, input_active, p)
                .key(format!("pane-info-{}", d.id)),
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
                    .font(CAPTION)
                    .color(p.t.text_secondary),
            )
    };

    col()
        .w(width)
        .min_w(width)
        .max_w(width)
        .h_full()
        .min_h(0.0)
        .fill(p.sidebar_bg)
        .border_sides([0.0, 0.0, 0.0, 1.0], p.hairline)
        .child(top)
        .child(body)
}

/// 3-icon segmented switcher: `[Sliders (Dev) | Terminal (Logs) | Info]`.
fn inspector_segmented_tabs(s: &State, selected: Option<&DeviceInfo>, p: Palette) -> El {
    let t = p.t;
    let mut track = row()
        .grow(1.0)
        .h(36.0)
        .padding(3.0)
        .gap(3.0)
        .radius(10.0)
        .continuous_corners()
        .fill(t.control_track)
        .border(1.0, p.hairline);

    let tabs: &[(UseTab, &str, &'static Icon)] = &[
        (UseTab::Dev, "Dev", &icons::SLIDERS),
        (UseTab::Logs, "Logs", &icons::TERMINAL),
        (UseTab::Input, "Info", &icons::INFO),
    ];

    for &(tab, label, glyph) in tabs {
        let active = s.use_tab == tab;
        let selected_id = selected.map(|d| d.id.clone());
        let selected_platform = selected.map(|d| d.platform);
        let mut item = el()
            .role("tab")
            .label(label)
            .help(label)
            .checked(active)
            .focusable(true)
            .press_on_return()
            .focus_ring(1.5, 1.0, p.accent(0))
            .grow(1.0)
            .h_full()
            .min_w(0.0)
            .radius(7.0)
            .continuous_corners()
            .center()
            .child(icon(glyph, 16.0).color(if active { t.text } else { t.text_secondary }))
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
            item = item
                .fill(p.group_card)
                .border_gradient(1.0, p.border_top, p.border_bottom)
                .shadow(1.0, 3.0, t.shadow_soft);
        } else {
            item = item.hover(t.hover).press(t.press);
        }
        track = track.child(item);
    }
    track
}

/// Inspector "Info" tab: Device details grouped card + Type on device card.
fn info_pane(
    s: &State,
    d: &DeviceInfo,
    preview: Option<&TilePreview>,
    is_relay: bool,
    input_active: bool,
    p: Palette,
) -> El {
    let t = p.t;
    let mut pane = col().w_full().grow(1.0).min_w(0.0).min_h(0.0).gap(12.0);

    // Type text card
    let composer = col()
        .key(format!("info-composer-{}", d.id))
        .w_full()
        .min_w(0.0)
        .padding(14.0)
        .gap(10.0)
        .radius(12.0)
        .continuous_corners()
        .fill(p.group_card)
        .border(1.0, p.hairline)
        .child(text("Type on device").font(CAPTION).color(t.text_secondary))
        .child(if let Some(control) = s.controls.get(&d.id) {
            text_row(d, control, input_active, p)
        } else {
            text("Connect device to type")
                .font(CAPTION)
                .color(t.text_secondary)
        });
    pane = pane.child(composer);

    let (screen_w, screen_h) = preview
        .and_then(|pr| pr.state.screen)
        .unwrap_or((d.screen_width, d.screen_height));
    let stream_text = if is_relay {
        relay_label(preview)
    } else {
        compact_stream_label(preview)
    };

    let mut specs = col()
        .key(format!("info-specs-{}", d.id))
        .w_full()
        .min_w(0.0)
        .padding(14.0)
        .gap(8.0)
        .radius(12.0)
        .continuous_corners()
        .fill(p.group_card)
        .border(1.0, p.hairline)
        .child(spec_row(
            "Platform",
            match &d.os_version {
                Some(v) if !v.is_empty() => format!("{} {v}", platform_label(d.platform)),
                _ => platform_label(d.platform).to_string(),
            },
            p,
        ));

    if let Some(model) = display_model(d.model.as_deref()) {
        specs = specs.child(spec_row("Model", model.to_string(), p));
    }
    if screen_w > 0 && screen_h > 0 {
        specs = specs.child(spec_row("Display", format!("{screen_w} × {screen_h}"), p));
    }
    if let Some(battery) = d.battery_level {
        let pct = (battery.clamp(0.0, 1.0) * 100.0).round() as u32;
        specs = specs.child(spec_row("Battery", format!("{pct}%"), p));
    }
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
    specs = specs
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(spec_row("Stream", stream_text, p))
        .child(spec_row("Device ID", d.id.clone(), p));

    if let Some(dropped) = s.controls.get(&d.id).map(|c| c.dropped).filter(|&n| n > 0) {
        specs = specs.child(
            text(format!("{dropped} input events dropped"))
                .w_full()
                .min_w(0.0)
                .h(18.0)
                .font(MONO_CAPTION)
                .color(p.accent(3))
                .truncate(),
        );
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
        PreviewStatus::Live => {
            let frames = if preview.state.decoded >= 10_000 {
                format!("{:.1}k", preview.state.decoded as f64 / 1000.0)
            } else {
                preview.state.decoded.to_string()
            };
            match &preview.state.hint {
                Some(hint) => format!("Live · {} fps · {frames}", hint.max_fps),
                None => format!("Live · {frames} frames"),
            }
        }
    }
}

fn spec_row(label: &str, value: String, p: Palette) -> El {
    row()
        .w_full()
        .min_w(0.0)
        .h(24.0)
        .items_center()
        .gap(10.0)
        .child(text(label).font(CAPTION).color(p.t.text_secondary))
        .child(
            text(value.clone())
                .font(MONO_CAPTION)
                .color(p.t.text)
                .align(rune::Align::End)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .help_when_truncated(value),
        )
}

/// Live device logcat / iOS syslog viewer inside the right inspector.
fn logs_pane(s: &State, d: &DeviceInfo, p: Palette) -> El {
    let t = p.t;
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
                .font(MONO_CAPTION)
                .color(t.text_secondary),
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

    let filter_box = row()
        .w_full()
        .min_w(0.0)
        .h(34.0)
        .px(10.0)
        .items_center()
        .gap(8.0)
        .radius(9.0)
        .continuous_corners()
        .fill(t.control_track)
        .border(1.0, p.hairline)
        .focus_within_ring(1.5, 1.0, p.accent(0))
        .child(icon(&icons::SEARCH, 15.0).color(t.text_secondary))
        .child(
            text_input(&s.logs_search, FIELD_TEXT)
                .key("logs-filter")
                .label("Filter logs")
                .single_line()
                .placeholder("Filter logs…", t.text_secondary)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|s: &mut State| &mut s.logs_search),
        );

    let list = if lines.is_empty() {
        el().w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(100.0)
            .radius(10.0)
            .continuous_corners()
            .fill(p.console_bg)
            .border(1.0, p.hairline)
            .center()
            .child(
                col()
                    .items_center()
                    .gap(6.0)
                    .child(icon(&icons::TERMINAL, 18.0).color(t.text_secondary.alpha(0.6)))
                    .child(
                        text("No device logs yet")
                            .font(CAPTION)
                            .color(t.text_secondary),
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
                    .font(MONO_CAPTION)
                    .color(Color::srgba_u8(220, 226, 236, 255))
                    .wrap(),
            );
        }
        col()
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(100.0)
            .radius(10.0)
            .continuous_corners()
            .fill(p.console_bg)
            .border(1.0, p.hairline)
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
        .radius(10.0)
        .continuous_corners()
        .fill(p.accent(3).alpha(if p.dark { 0.14 } else { 0.12 }))
        .border(1.0, p.accent(3).alpha(0.35))
        .role("dialog")
        .label(question.clone())
        .focus_return(format!("control-{}", d.id))
        .on_escape(move |s: &mut State, tx: &mut Tx| {
            s.confirm_control(&escape_id, false);
            tx.instant();
        })
        .child(
            text(question.clone())
                .font(CAPTION)
                .color(p.t.text)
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
        .radius(10.0)
        .continuous_corners()
        .fill(p.accent(2).alpha(if p.dark { 0.14 } else { 0.10 }))
        .border(1.0, p.accent(2).alpha(0.35))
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
                .font(CAPTION)
                .color(p.t.text)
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
        .radius(10.0)
        .continuous_corners()
        .fill(p.accent(2).alpha(if p.dark { 0.12 } else { 0.09 }))
        .border(1.0, p.accent(2).alpha(0.32))
        .child(icon(&icons::ALERT, 14.0).color(p.accent(2)))
        .child(
            text(format!("Device in use · {reason}"))
                .font(CAPTION)
                .color(p.t.text)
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

/// Text composer shared by the Info tab and the floating quick-text bar.
pub(super) fn text_row(
    d: &DeviceInfo,
    control: &TileControl,
    input_active: bool,
    p: Palette,
) -> El {
    let t = p.t;
    let edit_id = d.id.clone();
    let submit_id = d.id.clone();
    let send_id = d.id.clone();
    let can_send = input_active && !control.text.text.trim().is_empty();
    let field = row()
        .grow(1.0)
        .min_w(0.0)
        .h(36.0)
        .px(11.0)
        .items_center()
        .radius(9.0)
        .continuous_corners()
        .fill(t.control_track)
        .border(1.0, p.hairline)
        .hover_border(t.text_secondary.alpha(0.5))
        .focus_within_ring(1.5, 1.0, p.accent(0))
        .child(
            text_input(&control.text, FIELD_TEXT)
                .key(format!("text-{}", d.id))
                .label(format!("Text input for {}", d.name))
                .single_line()
                .placeholder("Type text to send…", t.text_secondary)
                .color(t.text)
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
            format!("{} frames decoded", preview.state.decoded),
        ),
        PreviewStatus::Ended(reason) => ("Session ended".to_string(), reason.clone()),
    }
}

pub(super) fn tile_status(s: &State, d: &DeviceInfo, p: Palette) -> (&'static str, Color) {
    let preview = s.preview_states.get(&d.id);
    if s.relays.contains_key(&d.id) {
        relay_status(preview.and_then(|pr| pr.relay()), p)
    } else {
        let (label, accent) = status_label(d.status);
        (label, p.accent(accent))
    }
}
