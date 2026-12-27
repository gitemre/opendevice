//! Apple Device Hub–inspired 3-column responsive shell:
//! - Left sidebar: search, OS/availability filter, grouped LAN/Company/Remote
//!   devices, and bottom "Share on LAN" toggle.
//! - Center stage: clean device header, frameless live screen, floating dock.
//! - Right inspector: segmented [Settings | Logs | Info] drawer.

use super::*;

pub(super) fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = Palette::new(cx.system_dark());
    cx.press_cursor(Cursor::Pointer);
    cx.disabled_cursor(Cursor::NotAllowed);

    let titlebar = cx.titlebar_inset();
    let (raw_w, raw_h) = cx.window_size();
    let win_w = if raw_w <= 0.0 { 1280.0 } else { raw_w };
    let win_h = if raw_h <= 0.0 { 800.0 } else { raw_h };
    let compact = win_w < 780.0;
    let medium = win_w < 1040.0;
    let selected = s.focused.as_deref().and_then(|id| {
        s.devices
            .iter()
            .find(|d| d.id == id)
            .or_else(|| s.relays.get(id).map(|r| &r.device))
    });

    let show_left = s.sidebar_open && (!compact || !s.inspector_open || selected.is_none());
    let show_right = selected.is_some() && s.inspector_open && (!compact || !s.sidebar_open);
    let left_w = if medium { 232.0 } else { 260.0 };
    let right_w = if medium { 284.0 } else { 316.0 };
    let stage_w =
        (win_w - if show_left { left_w } else { 0.0 } - if show_right { right_w } else { 0.0 })
            .max(240.0);
    let stage_h = (win_h - 52.0).max(200.0);

    let mut columns = row().w_full().h_full().min_w(0.0).min_h(0.0);

    if show_left {
        columns = columns.child(left_sidebar(s, left_w, titlebar, p).key("left-sidebar"));
    }

    columns = columns.child(
        center_stage(
            s, selected, show_left, show_right, compact, stage_w, stage_h, titlebar, p,
        )
        .key("center-stage"),
    );

    if show_right {
        columns = columns.child(right_inspector(s, selected, right_w, p).key("right-inspector"));
    }

    if s.report_open {
        return el().w_full().h_full().child(columns).child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color::BLACK.alpha(if p.dark { 0.56 } else { 0.30 }))
                .backdrop_blur(8.0)
                .center()
                .padding(24.0)
                .on_escape(|s: &mut State, tx: &mut Tx| {
                    s.report_open = false;
                    tx.focus("report-open", true);
                    tx.instant();
                })
                .child(
                    report_modal(s, p)
                        .w_full()
                        .max_w(480.0)
                        .focus_return("report-open")
                        .motion_intent(MotionIntent::CUT),
                ),
        );
    }

    if s.share_open
        && let Some(device) = selected
    {
        return el().w_full().h_full().child(columns).child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color::BLACK.alpha(if p.dark { 0.56 } else { 0.30 }))
                .backdrop_blur(8.0)
                .center()
                .padding(24.0)
                .on_escape(|s: &mut State, tx: &mut Tx| {
                    s.share_open = false;
                    s.share_form.copied = None;
                    tx.focus("share-remote", true);
                    tx.instant();
                })
                .child(
                    share_modal(s, device, p)
                        .w_full()
                        .max_w(460.0)
                        .focus_return("share-remote")
                        .motion_intent(MotionIntent::CUT),
                ),
        );
    }

    if s.pairing_open {
        return el().w_full().h_full().child(columns).child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color::BLACK.alpha(if p.dark { 0.56 } else { 0.30 }))
                .backdrop_blur(8.0)
                .center()
                .padding(24.0)
                .on_escape(|s: &mut State, tx: &mut Tx| {
                    s.pairing_open = false;
                    tx.focus("pair-open", true);
                    tx.instant();
                })
                .child(
                    pairing_section(s, p)
                        .w_full()
                        .max_w(440.0)
                        .focus_return("pair-open")
                        .motion_intent(MotionIntent::CUT),
                ),
        );
    }
    columns
}

/// Left sidebar: traffic-light-safe top toolbar, Search pill, grouped device
/// list (`This Computer`, `Company Network`, `Remote`), and LAN Sharing footer.
fn left_sidebar(s: &State, width: f32, titlebar_inset: f32, p: Palette) -> El {
    let t = p.t;
    let header = row()
        .w_full()
        .h(52.0)
        .pl(titlebar_inset.max(12.0))
        .pr(10.0)
        .items_center()
        .gap(6.0)
        .child(spacer())
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::PLUS, 16.0)
                .selected(s.pairing_open)
                .build(p)
                .key("pair-open")
                .label("Connect Remote")
                .help("Connect to a phone anywhere using a 9-digit code")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.share_open = false;
                    s.report_open = false;
                    s.pairing_open = !s.pairing_open;
                    tx.focus(
                        if s.pairing_open {
                            "pair-invite"
                        } else {
                            "pair-open"
                        },
                        true,
                    );
                    tx.instant();
                }),
        )
        .child(filter_button(s, p))
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::SIDEBAR_LEFT, 16.0)
                .build(p)
                .key("toggle-sidebar")
                .label("Hide sidebar")
                .help("Hide devices sidebar")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.sidebar_open = false;
                    tx.instant();
                }),
        );

    let search_box = row()
        .w_full()
        .h(34.0)
        .px(11.0)
        .items_center()
        .gap(8.0)
        .radius(17.0)
        .continuous_corners()
        .fill(t.control_track)
        .border(1.0, p.hairline)
        .hover_border(t.text_secondary.alpha(0.45))
        .focus_within_ring(1.5, 1.0, p.accent(0))
        .child(icon(&icons::SEARCH, 15.0).color(t.text_secondary))
        .child(
            text_input(&s.search, FIELD_TEXT)
                .key("sidebar-search")
                .label("Search devices")
                .single_line()
                .placeholder("Search", t.text_secondary)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|s: &mut State| &mut s.search),
        )
        .child(if !s.search.text.is_empty() {
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::CLOSE, 13.0)
                .build(p)
                .h(24.0)
                .min_w(24.0)
                .px(4.0)
                .label("Clear search")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.search.clear();
                    tx.instant();
                })
        } else {
            el()
        });

    let mut local_devices = Vec::new();
    let mut company_devices = Vec::new();
    for d in s.sorted_lan_devices() {
        if !s.matches_sidebar(d) {
            continue;
        }
        let server = s.device_server(&d.id);
        if s.is_default_server(&server) {
            local_devices.push(d);
        } else {
            company_devices.push(d);
        }
    }
    let remote_devices: Vec<&DeviceInfo> = s
        .relays
        .values()
        .map(|r| &r.device)
        .filter(|d| s.matches_sidebar(d))
        .collect();

    let mut list = col().w_full().min_w(0.0).gap(12.0).px(10.0).pb(12.0);
    if !local_devices.is_empty() {
        list = list.child(device_group(s, "This Computer", &local_devices, false, p));
    }
    if !company_devices.is_empty() {
        list = list.child(device_group(
            s,
            "Company Network",
            &company_devices,
            true,
            p,
        ));
    }
    if !remote_devices.is_empty() {
        list = list.child(device_group(s, "Remote", &remote_devices, false, p));
    }
    if local_devices.is_empty() && company_devices.is_empty() && remote_devices.is_empty() {
        let empty_msg = if s.devices.is_empty() && s.relays.is_empty() {
            "No devices found"
        } else {
            "No matching devices"
        };
        list = list.child(
            col()
                .w_full()
                .py(28.0)
                .items_center()
                .gap(6.0)
                .child(icon(&icons::SMARTPHONE, 18.0).color(t.text_secondary.alpha(0.55)))
                .child(text(empty_msg).font(CAPTION).color(t.text_secondary)),
        );
    }

    col()
        .w(width)
        .min_w(width)
        .max_w(width)
        .h_full()
        .min_h(0.0)
        .fill(p.sidebar_bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.hairline)
        .child(header)
        .child(
            col()
                .w_full()
                .px(10.0)
                .pb(10.0)
                .gap(6.0)
                .child(search_box)
                .child(if s.filter != DeviceFilter::All {
                    row()
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .child(tone_chip(
                            ChipKind::Neutral,
                            format!("Filter: {}", s.filter.label()),
                            p,
                        ))
                        .child(spacer())
                        .child(
                            Button::new(ButtonKind::Ghost, "Reset", ButtonStyle::COMPACT)
                                .build(p)
                                .h(20.0)
                                .on_press(|s: &mut State, tx: &mut Tx| {
                                    s.filter = DeviceFilter::All;
                                    tx.instant();
                                }),
                        )
                } else {
                    el()
                }),
        )
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(12.0)
                .child(list),
        )
        .child(sharing_footer(s, p))
}

fn filter_button(s: &State, p: Palette) -> El {
    let active = s.filter != DeviceFilter::All;
    let label = if active { s.filter.label() } else { "" };
    Button::new(
        ButtonKind::Ghost,
        label,
        if active {
            ButtonStyle::COMPACT
        } else {
            ButtonStyle::ICON
        },
    )
    .icon(&icons::FILTER, 16.0)
    .selected(active)
    .build(p)
    .key("sidebar-filter")
    .label("Filter devices")
    .help("Cycle filter: All → Available → iOS → Android")
    .on_press(|s: &mut State, tx: &mut Tx| {
        s.filter = s.filter.next();
        tx.instant();
    })
}

fn device_group(
    s: &State,
    heading: &str,
    devices: &[&DeviceInfo],
    show_host: bool,
    p: Palette,
) -> El {
    let mut group = col().w_full().min_w(0.0).gap(2.0).child(
        row()
            .w_full()
            .px(8.0)
            .pb(4.0)
            .items_center()
            .child(text(heading).font(CAPTION).color(p.t.text_secondary))
            .child(spacer())
            .child(
                text(format!("{}", devices.len()))
                    .font(MONO_CAPTION)
                    .color(p.t.text_secondary.alpha(0.7)),
            ),
    );
    for device in devices {
        group = group.child(sidebar_device_row(s, device, show_host, p));
    }
    group
}

fn sidebar_device_row(s: &State, d: &DeviceInfo, show_host: bool, p: Palette) -> El {
    let t = p.t;
    let selected = s.focused.as_deref() == Some(d.id.as_str());
    let is_relay = s.relays.contains_key(&d.id);
    let (status_text, status_color) = tile_status(s, d, p);
    let os_badge = d
        .os_version
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| platform_label(d.platform).to_string());

    let friendly_model = display_model(d.model.as_deref());
    let sub = if is_relay {
        "Remote".to_string()
    } else if show_host {
        let host = s.server_label(&d.id).unwrap_or_else(|| "LAN".to_string());
        match friendly_model {
            Some(m) => format!("{m} · {host}"),
            None => format!("{} · {host}", platform_label(d.platform)),
        }
    } else {
        match friendly_model {
            Some(m) => m.to_string(),
            None => platform_label(d.platform).to_string(),
        }
    };

    let id = d.id.clone();
    let mut row_el = row()
        .key(format!("nav-{}", d.id))
        .w_full()
        .min_w(0.0)
        .h(52.0)
        .px(10.0)
        .gap(10.0)
        .items_center()
        .radius(9.0)
        .continuous_corners()
        .focusable(true)
        .role("button")
        .label(format!("Open {}", d.name))
        .press_on_return()
        .focus_ring(1.5, 1.0, p.accent(0))
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.select_device(&id);
            tx.instant();
        })
        .child(
            el().size(34.0, 34.0)
                .radius(8.0)
                .continuous_corners()
                .fill(if selected {
                    p.accent(0).alpha(if p.dark { 0.22 } else { 0.14 })
                } else {
                    t.control_track
                })
                .center()
                .child(icon(&icons::SMARTPHONE, 17.0).color(if selected {
                    p.accent(0)
                } else {
                    t.text_secondary
                })),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(d.name.clone())
                        .font(ACTION_COMPACT)
                        .color(t.text)
                        .truncate(),
                )
                .child(text(sub).font(CAPTION).color(t.text_secondary).truncate()),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(dot(status_color, 6.0).help(status_text))
                .child(text(os_badge).font(MONO_CAPTION).color(t.text_secondary)),
        );

    if selected {
        row_el = row_el.fill(p.row_selected);
    }
    row_el
}

/// Bottom sidebar control: "Share on LAN" toggle for company-wide discovery.
fn sharing_footer(s: &State, p: Palette) -> El {
    let t = p.t;
    let shared = s.sharing.as_ref().is_some_and(|sh| sh.shared);
    let supported = s.sharing.is_some();
    let health_color = match &s.server {
        ServerState::Live => p.accent(4),
        ServerState::Waiting => p.accent(3),
        ServerState::Unreachable(_) => p.accent(2),
    };
    let sub = if let Some(sh) = &s.sharing {
        if sh.shared {
            sh.lan_address
                .as_deref()
                .map(|ip| format!("Visible at {ip}"))
                .unwrap_or_else(|| "Visible on LAN".to_string())
        } else {
            "Localhost only".to_string()
        }
    } else {
        match &s.server {
            ServerState::Live => "Server connected".to_string(),
            ServerState::Waiting => "Connecting…".to_string(),
            ServerState::Unreachable(_) => "Server offline".to_string(),
        }
    };

    let mut bar = row()
        .w_full()
        .h(58.0)
        .px(12.0)
        .items_center()
        .gap(10.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.hairline)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(dot(health_color, 7.0))
                .child(icon(&icons::WIFI_SHARE, 16.0).color(if shared {
                    p.accent(0)
                } else {
                    t.text_secondary
                })),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text("Share on LAN").font(ACTION_COMPACT).color(t.text))
                .child(text(sub).font(CAPTION).color(t.text_secondary).truncate()),
        );

    if supported {
        bar = bar.child(
            el().key("lan-share-toggle")
                .role("switch")
                .checked(shared)
                .focusable(!s.sharing_busy)
                .press_on_return()
                .focus_ring(1.5, 1.5, p.accent(0))
                .help(if shared {
                    "Stop sharing your USB devices on the company network"
                } else {
                    "Share your USB devices with teammates on the same network"
                })
                .child(toggle_switch(shared, s.sharing_busy, p))
                .on_press(|s: &mut State, tx: &mut Tx| {
                    if !s.sharing_busy {
                        s.toggle_lan_sharing();
                        tx.instant();
                    }
                }),
        );
    }
    bar
}

/// Center stage: clean 52 px header + frameless device screen + floating dock.
#[allow(clippy::too_many_arguments)]
fn center_stage(
    s: &State,
    selected: Option<&DeviceInfo>,
    show_left: bool,
    show_right: bool,
    compact: bool,
    stage_w: f32,
    stage_h: f32,
    titlebar_inset: f32,
    p: Palette,
) -> El {
    let t = p.t;
    let lead_pad = if show_left {
        16.0
    } else {
        titlebar_inset.max(16.0)
    };

    let mut header = row()
        .w_full()
        .h(52.0)
        .pl(lead_pad)
        .pr(16.0)
        .items_center()
        .gap(10.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.hairline);

    if !show_left {
        header = header.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::SIDEBAR_LEFT, 16.0)
                .build(p)
                .key("reveal-sidebar")
                .label("Show sidebar")
                .help("Show devices sidebar")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.reveal_sidebar(compact);
                    tx.instant();
                }),
        );
    }

    if let Some(device) = selected {
        let is_relay = s.relays.contains_key(&device.id);
        let preview = s.preview_states.get(&device.id);
        let control = preview.map(|pr| pr.control());

        let mut sub_parts = Vec::new();
        if is_relay {
            sub_parts.push("Remote session".to_string());
        } else {
            let plat = match &device.os_version {
                Some(ver) if !ver.is_empty() => {
                    format!("{} {ver}", platform_label(device.platform))
                }
                _ => platform_label(device.platform).to_string(),
            };
            sub_parts.push(plat);
        }
        if let Some(model) = display_model(device.model.as_deref()) {
            sub_parts.push(model.to_string());
        }
        if let Some(battery) = device.battery_level {
            let pct = (battery.clamp(0.0, 1.0) * 100.0).round() as u32;
            sub_parts.push(format!("{pct}%"));
        }
        if !is_relay && let Some(server) = s.server_label(&device.id) {
            sub_parts.push(server);
        }

        header = header
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(device.name.clone())
                            .font(APP_TITLE)
                            .color(t.text)
                            .truncate(),
                    )
                    .child(
                        text(sub_parts.join(" · "))
                            .font(CAPTION)
                            .color(t.text_secondary)
                            .truncate(),
                    ),
            )
            .child(stage_toolbar_actions(
                s,
                device,
                control,
                preview.and_then(|pr| pr.relay()),
                p,
                is_relay,
                show_right,
                compact,
            ));
    } else {
        header = header
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(text("OpenDevice").font(APP_TITLE).color(t.text))
                    .child(
                        text(summary(s))
                            .font(CAPTION)
                            .color(t.text_secondary)
                            .truncate(),
                    ),
            )
            .child(
                Button::new(ButtonKind::Ghost, "Report Problem", ButtonStyle::COMPACT)
                    .icon(&icons::BUG, 14.0)
                    .selected(s.report_open)
                    .build(p)
                    .key("report-open")
                    .help("Export redacted diagnostic logs or open a GitHub Issue")
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        s.share_open = false;
                        s.pairing_open = false;
                        s.report_open = !s.report_open;
                        s.report_form.status_msg = None;
                        if s.report_open {
                            s.readiness_client.probe();
                        }
                        tx.focus(
                            if s.report_open {
                                "report-title"
                            } else {
                                "report-open"
                            },
                            true,
                        );
                        tx.instant();
                    }),
            );
    }

    let body = if let Some(device) = selected {
        stage_canvas(s, device, stage_w, stage_h, p)
    } else {
        stage_empty(s, stage_w, p)
    };

    col()
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.stage_bg)
        .child(header)
        .child(body)
}

/// First-time onboarding & calm empty state when no device is selected.
fn stage_empty(s: &State, stage_w: f32, p: Palette) -> El {
    let t = p.t;
    let first_run = matches!(s.server, ServerState::Live)
        && s.devices.is_empty()
        && s.relays.is_empty();

    if first_run {
        return first_run_stage(s, stage_w, p);
    }

    let (headline, subtitle, accent, is_error) = match &s.server {
        ServerState::Unreachable(err) => (
            "Local device service isn't responding",
            format!("Try restarting OpenDevice, or export logs below so we can help.\n({err})"),
            p.accent(2),
            true,
        ),
        ServerState::Waiting => (
            "Starting OpenDevice…",
            "Warming up USB discovery and peer-to-peer networking.".to_string(),
            p.accent(3),
            false,
        ),
        _ => (
            "Select a device",
            "Choose a phone from the left sidebar to mirror and control its screen.".to_string(),
            p.accent(0),
            false,
        ),
    };

    let mut box_el = col()
        .items_center()
        .gap(14.0)
        .w_full()
        .max_w(440.0)
        .child(
            el().size(44.0, 44.0)
                .radius(13.0)
                .continuous_corners()
                .fill(accent.alpha(if p.dark { 0.14 } else { 0.10 }))
                .border(1.0, accent.alpha(0.30))
                .center()
                .child(
                    icon(
                        if is_error {
                            &icons::ALERT
                        } else {
                            &icons::SMARTPHONE
                        },
                        20.0,
                    )
                    .color(accent),
                ),
        )
        .child(
            col()
                .items_center()
                .gap(6.0)
                .w_full()
                .child(text(headline).font(TITLE_LG).color(t.text))
                .child(
                    text(subtitle)
                        .font(if is_error { MONO_CAPTION } else { FIELD_TEXT })
                        .color(t.text_secondary)
                        .align(rune::Align::Center)
                        .wrap(),
                ),
        );

    if is_error {
        box_el = box_el.child(
            Button::new(ButtonKind::Primary, "Report a Problem…", ButtonStyle::REGULAR)
                .icon(&icons::BUG, 14.0)
                .build(p)
                .key("empty-error-report")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.report_open = true;
                    s.report_form.status_msg = None;
                    s.readiness_client.probe();
                    tx.focus("report-title", true);
                    tx.instant();
                }),
        );
    }

    el().w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .center()
        .padding(24.0)
        .child(box_el)
}

/// Crystal-clear 3-path onboarding screen shown when OpenDevice is live with
/// zero devices attached: USB (with live iOS/Android readiness & copyable fix
/// commands), 9-Digit Direct P2P, and Share on Company Wi-Fi.
fn first_run_stage(s: &State, stage_w: f32, p: Palette) -> El {
    let t = p.t;
    let wide = stage_w >= 720.0;

    let hero = col()
        .items_center()
        .gap(8.0)
        .w_full()
        .max_w(520.0)
        .child(
            el().size(46.0, 46.0)
                .radius(14.0)
                .continuous_corners()
                .fill(p.accent(0).alpha(if p.dark { 0.16 } else { 0.10 }))
                .border(1.0, p.accent(0).alpha(0.30))
                .center()
                .child(icon(&icons::SMARTPHONE, 21.0).color(p.accent(0))),
        )
        .child(
            text("Connect a phone to get started")
                .font(TITLE_LG)
                .color(t.text),
        )
        .child(
            text("Control iOS & Android at 60 fps over USB, your company Wi-Fi, or anywhere using a 9-digit code.")
                .font(FIELD_TEXT)
                .color(t.text_secondary)
                .align(rune::Align::Center)
                .wrap(),
        );

    let usb_card = onboarding_card(
        &icons::SMARTPHONE,
        p.accent(0),
        "1. Plug in via USB",
        "Connect an iPhone or Android phone with a USB cable. It appears automatically in the left sidebar.",
        p,
        if s.readiness.checked {
            usb_readiness_rows(s, p)
        } else {
            text("Checking iOS & Android USB setup…")
                .font(CAPTION)
                .color(t.text_secondary)
        },
    );

    let p2p_card = onboarding_card(
        &icons::GLOBE,
        p.accent(4),
        "2. Join with a 9-Digit Code",
        "No USB needed. Enter a teammate's 9-digit code to connect directly peer-to-peer (zero server, E2EE).",
        p,
        row().w_full().pt(4.0).child(
            Button::new(ButtonKind::Primary, "Enter 9-Digit Code", ButtonStyle::REGULAR)
                .icon(&icons::PLUS, 13.0)
                .build(p)
                .key("empty-pair")
                .w_full()
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.pairing_open = true;
                    tx.focus("pair-invite", true);
                    tx.instant();
                }),
        ),
    );

    let lan_shared = s.sharing.as_ref().is_some_and(|sh| sh.shared);
    let lan_card = onboarding_card(
        &icons::WIFI_SHARE,
        p.accent(3),
        "3. Share on Company Wi-Fi",
        if lan_shared {
            "LAN sharing is ON — teammates on your Wi-Fi can see and control phones plugged into this computer."
        } else {
            "Turn on Share on LAN to let teammates on the same Wi-Fi view and control your USB phones."
        },
        p,
        row().w_full().pt(4.0).child(
            Button::new(
                if lan_shared {
                    ButtonKind::Secondary
                } else {
                    ButtonKind::Secondary
                },
                if lan_shared {
                    "LAN Sharing Active"
                } else {
                    "Enable Share on LAN"
                },
                ButtonStyle::REGULAR,
            )
            .icon(&icons::WIFI_SHARE, 13.0)
            .selected(lan_shared)
            .disabled(s.sharing.is_none() || s.sharing_busy)
            .build(p)
            .key("empty-lan-toggle")
            .w_full()
            .on_press(|s: &mut State, tx: &mut Tx| {
                if !s.sharing_busy {
                    s.toggle_lan_sharing();
                    tx.instant();
                }
            }),
        ),
    );

    let cards = if wide {
        row()
            .w_full()
            .max_w(860.0)
            .gap(12.0)
            .items_stretch()
            .child(usb_card.grow(1.25).min_w(0.0))
            .child(p2p_card.grow(1.0).min_w(0.0))
            .child(lan_card.grow(1.0).min_w(0.0))
    } else {
        col()
            .w_full()
            .max_w(480.0)
            .gap(12.0)
            .child(usb_card)
            .child(p2p_card)
            .child(lan_card)
    };

    let footer_actions = row()
        .items_center()
        .gap(8.0)
        .child(
            Button::new(ButtonKind::Ghost, "Re-check USB", ButtonStyle::COMPACT)
                .icon(&icons::REFRESH, 12.0)
                .build(p)
                .key("readiness-recheck")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.readiness_client.probe();
                    tx.instant();
                }),
        )
        .child(text("·").font(CAPTION).color(t.text_secondary))
        .child(
            Button::new(ButtonKind::Ghost, "Phone not showing up? Report a Problem", ButtonStyle::COMPACT)
                .icon(&icons::BUG, 12.0)
                .build(p)
                .key("readiness-report")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.report_open = true;
                    s.report_form.status_msg = None;
                    s.readiness_client.probe();
                    tx.focus("report-title", true);
                    tx.instant();
                }),
        );

    let mut content = col()
        .w_full()
        .items_center()
        .gap(20.0)
        .padding(24.0)
        .child(hero)
        .child(cards)
        .child(footer_actions);

    if let Some(toast) = &s.toast {
        let tone = if toast.ok { p.accent(4) } else { p.accent(2) };
        content = content.child(
            row()
                .px(12.0)
                .py(7.0)
                .items_center()
                .gap(8.0)
                .radius(9.0)
                .continuous_corners()
                .fill(t.card)
                .border(1.0, tone.alpha(0.40))
                .child(dot(tone, 7.0))
                .child(text(toast.message.clone()).font(CAPTION).color(t.text)),
        );
    }

    el().w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .center()
        .child(content)
}

fn onboarding_card(
    ic: &'static Icon,
    accent: Color,
    title: &str,
    description: &str,
    p: Palette,
    body: El,
) -> El {
    let t = p.t;
    col()
        .w_full()
        .min_w(0.0)
        .padding(16.0)
        .gap(10.0)
        .radius(14.0)
        .continuous_corners()
        .fill(t.card)
        .border(1.0, p.hairline)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    el().size(28.0, 28.0)
                        .radius(8.0)
                        .continuous_corners()
                        .fill(accent.alpha(if p.dark { 0.16 } else { 0.10 }))
                        .center()
                        .child(icon(ic, 14.0).color(accent)),
                )
                .child(text(title).font(ACTION_COMPACT).color(t.text)),
        )
        .child(
            text(description)
                .font(CAPTION)
                .color(t.text_secondary)
                .wrap(),
        )
        .child(spacer())
        .child(body)
}

/// Compact iOS & Android USB readiness indicators with 1-click copyable
/// install commands when `adb` or `scrcpy-server` is missing.
fn usb_readiness_rows(s: &State, p: Palette) -> El {
    let t = p.t;
    let mut list = col().w_full().min_w(0.0).gap(8.0).pt(4.0);
    for item in s
        .readiness
        .items
        .iter()
        .filter(|i| i.label != "Direct P2P")
    {
        let dot_color = if item.ok { p.accent(4) } else { p.accent(3) };
        let mut col_el = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(3.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(text(item.label).font(CAPTION).color(t.text))
                    .child(spacer())
                    .child(
                        text(if item.ok { "Ready" } else { "Setup needed" })
                            .font(CAPTION)
                            .color(dot_color),
                    ),
            )
            .child(
                text(item.detail.clone())
                    .font(CAPTION)
                    .color(t.text_secondary)
                    .wrap(),
            );

        if let Some(hint) = &item.hint {
            if item.hint_is_command {
                let cmd_copy = hint.clone();
                col_el = col_el.child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .mt(2.0)
                        .pl(8.0)
                        .pr(4.0)
                        .py(3.0)
                        .items_center()
                        .gap(6.0)
                        .radius(7.0)
                        .continuous_corners()
                        .fill(t.control_track)
                        .border(1.0, p.hairline)
                        .help(hint.clone())
                        .child(
                            text(hint.clone())
                                .font(MONO_CAPTION)
                                .color(t.text)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(
                            Button::new(ButtonKind::Ghost, "Copy", ButtonStyle::COMPACT)
                                .icon(&icons::COPY, 11.0)
                                .build(p)
                                .h(22.0)
                                .on_press(move |s: &mut State, tx: &mut Tx| {
                                    tx.copy(cmd_copy.clone());
                                    s.show_toast(true, "Copied install command to clipboard");
                                    tx.instant();
                                }),
                        ),
                );
            } else {
                col_el = col_el.child(
                    el().w_full()
                        .mt(2.0)
                        .px(8.0)
                        .py(5.0)
                        .radius(7.0)
                        .continuous_corners()
                        .fill(t.control_track)
                        .border(1.0, p.hairline)
                        .child(text(hint.clone()).font(CAPTION).color(t.text).wrap()),
                );
            }
        }

        list = list.child(
            row()
                .w_full()
                .min_w(0.0)
                .items_start()
                .gap(7.0)
                .child(el().pt(5.0).child(dot(dot_color, 6.5)))
                .child(col_el),
        );
    }
    list
}

/// Concise device count summary.
fn summary(s: &State) -> String {
    let lan_count = s
        .devices
        .iter()
        .filter(|d| !s.relays.contains_key(&d.id))
        .count();
    let total = lan_count + s.relays.len();
    let mut parts = vec![format!("{total} device{}", plural(total))];
    if !s.relays.is_empty() {
        parts.push(format!("{} remote", s.relays.len()));
    }
    if !s.duplicates.is_empty() {
        parts.push(format!("{} dup", s.duplicates.len()));
    }
    parts.join(" · ")
}
