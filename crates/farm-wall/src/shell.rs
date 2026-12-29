//! OpenCode 3-column responsive shell:
//! - Left sidebar: search, OS/availability filter, grouped LAN/Company/Remote
//!   devices, and bottom "Share on LAN" toggle.
//! - Center stage: clean device header, frameless live screen, floating dock.
//! - Right inspector: segmented [Settings | Logs | Info] drawer.

use super::*;

pub(super) fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = wall_kit(cx.system_dark());
    cx.press_cursor(Cursor::Pointer);
    cx.disabled_cursor(Cursor::NotAllowed);

    let titlebar = cx.titlebar_inset();
    let (raw_w, raw_h) = cx.window_size();
    let win_w = if raw_w <= 0.0 { 1280.0 } else { raw_w };
    let win_h = if raw_h <= 0.0 { 800.0 } else { raw_h };
    // Below 1200 pt the drawers share a slot. At the minimum size,
    // leave both closed until the user explicitly chooses one.
    let compact = win_w < 1200.0;
    let medium = win_w < 1040.0;
    let selected = s.focused.as_deref().and_then(|id| s.displayed_device(id));

    let show_left = s.sidebar_open && (win_w >= 780.0 || !s.inspector_open || selected.is_none());
    let show_right = selected.is_some() && s.inspector_open && (!compact || !s.sidebar_open);
    // Preserve the preferred sizes on resize. Never squeeze the overview or
    // the focused stage below the space required by its controls.
    let left_max = (win_w - 448.0).clamp(232.0, 380.0);
    let single_device = s.devices.len() + s.relays.len() == 1;
    let left_w = s
        .sidebar_width
        .unwrap_or(if medium || single_device {
            240.0
        } else {
            260.0
        })
        .clamp(232.0, left_max);
    let left_taken = if show_left { left_w } else { 0.0 };
    let right_max = (win_w - left_taken - 396.0).clamp(284.0, 420.0);
    let right_w = s
        .inspector_width
        .unwrap_or(if medium { 284.0 } else { 316.0 })
        .clamp(284.0, right_max);
    let stage_w = win_w - left_taken - if show_right { right_w } else { 0.0 };
    let mut columns = row()
        .key_layer(move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
            shortcut_event(s, ev, compact, show_left, tx)
        })
        .on_key_preview(move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
            shortcut_event(s, ev, compact, show_left, tx)
        })
        .fill(p.c.bg_deep)
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0);

    if show_left {
        columns = columns.child(left_sidebar(s, left_w, titlebar, p).key("left-sidebar"));
    }

    // Leave a gutter at the window edge when the sidebar is hidden.
    let inset = 8.0;
    let leading = if show_left { 0.0 } else { inset };
    columns = columns.child(
        el().grow(1.0)
            .min_w(0.0)
            .h_full()
            .py(inset)
            .pl(leading)
            .pr(inset)
            .child(
                center_stage(
                    s,
                    selected,
                    StageLayout {
                        show_left,
                        show_right,
                        compact,
                        stage_w: stage_w - inset - leading,
                        win_h: win_h - 2.0 * inset,
                        titlebar_inset: titlebar,
                    },
                    p,
                )
                .radius(p.radius.xl)
                .clip_rounded(p.radius.xl)
                .border(1.0, p.c.border_muted),
            )
            .key("center-stage"),
    );

    if show_right {
        columns = columns.child(
            el().w(right_w)
                .min_w(right_w)
                .h_full()
                .py(inset)
                .pr(inset)
                .key("right-inspector")
                .child(right_inspector(s, selected, right_w - inset, p)),
        );
    }

    if show_left && left_max > 232.0 {
        columns = columns.child(resizer(true, left_w, left_w, left_max, p));
    }
    if show_right && right_max > 284.0 {
        columns = columns.child(resizer(false, win_w - right_w, right_w, right_max, p));
    }

    if s.report_open {
        return el().w_full().h_full().child(columns).child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(p.c.scrim)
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
                .fill(p.c.scrim)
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
                        .max_h(win_h - 48.0)
                        .scroll(ScrollSpec::default())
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
                .fill(p.c.scrim)
                .center()
                .padding(24.0)
                .on_escape(|s: &mut State, tx: &mut Tx| {
                    s.pairing_open = false;
                    tx.focus("pair-open", true);
                    tx.instant();
                })
                .child(
                    pairing_section(s, win_h, p)
                        .w_full()
                        .max_w(440.0)
                        .focus_return("pair-open")
                        .motion_intent(MotionIntent::CUT),
                ),
        );
    }
    command_layer(s, columns, selected, win_h, compact, show_left, p)
}

/// Left sidebar: traffic-light-safe top toolbar, search field, grouped device
/// list (`This Computer`, `Company Network`, `Remote`), and LAN Sharing footer.
fn left_sidebar(s: &State, width: f32, titlebar_inset: f32, p: Palette) -> El {
    let t = &p.c;
    let header = row()
        .w_full()
        .h(44.0)
        .pl(titlebar_inset.max(12.0))
        .pr(10.0)
        .items_center()
        .gap(2.0)
        .child(spacer())
        .child(command_button(p))
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::SIDEBAR_LEFT, 16.0)
                .build(p)
                .key("toggle-sidebar")
                .label("Hide sidebar")
                .help(shortcut("Hide devices sidebar", "B"))
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.sidebar_open = false;
                    tx.instant();
                }),
        );

    let search_box = row()
        .grow(1.)
        .min_w(0.)
        .h(34.)
        .px(10.)
        .items_center()
        .gap(8.)
        .radius(p.radius.md)
        .fill(t.bg_base)
        .focus_within_ring(1.5, 0., t.border_focus)
        .child(icon(&icons::SEARCH, 15.0).color(t.icon_muted))
        .child(
            text_input(&s.search, p.ty.ui_compact)
                .key("sidebar-search")
                .label("Search devices")
                .single_line()
                .placeholder("Search devices", t.text_faint)
                .help(shortcut("Search devices", "F"))
                .color(t.text_base)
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
    let mut remote_devices: Vec<&DeviceInfo> = s
        .relays
        .values()
        .map(|r| &r.device)
        .filter(|d| s.matches_sidebar(d))
        .collect();

    for devices in [
        &mut local_devices,
        &mut company_devices,
        &mut remote_devices,
    ] {
        devices.sort_by_key(|d| !s.favorites.contains(&d.id));
    }
    let mut list = col().w_full().min_w(0.0).gap(12.0).px(10.0).pb(12.0);
    if !local_devices.is_empty() {
        list = list.child(device_group("This Computer", &local_devices, p));
    }
    if !company_devices.is_empty() {
        list = list.child(device_group("Company Network", &company_devices, p));
    }
    if !remote_devices.is_empty() {
        list = list.child(device_group("Remote", &remote_devices, p));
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
                .child(icon(&icons::SMARTPHONE, 18.0).color(t.text_faint))
                .child(text(empty_msg).font(p.ty.text_xsmall).color(t.text_muted)),
        );
    }

    col()
        .w(width)
        .min_w(width)
        .max_w(width)
        .h_full()
        .min_h(0.0)
        .fill(p.c.bg_deep)
        .child(header)
        .child(
            col()
                .w_full()
                .px(10.0)
                .pb(10.0)
                .gap(6.0)
                .child(if has_overview(s) || s.focused.is_some() {
                    overview::navigation(s, p)
                } else {
                    el()
                })
                .child(
                    row()
                        .key("device-search-row")
                        .w_full()
                        .items_center()
                        .gap(6.)
                        .child(search_box.key("device-search-box"))
                        .child(filter_button(s, p)),
                )
                .child(filters(s, p).key("device-filters")),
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
        .child(
            row().px(10.).py(6.).w_full().child(
                Button::new(ButtonKind::Ghost, "Connect device", ButtonStyle::COMPACT)
                    .icon(&icons::PLUS, 16.)
                    .build(p)
                    .w_full()
                    .h(36.)
                    .px(10.)
                    .justify_start()
                    .key("pair-open")
                    .label("Connect Remote")
                    .help(shortcut("Connect with a remote code", "J"))
                    .on_press(|s: &mut State, tx: &mut Tx| run_command(s, Command::Connect, tx)),
            ),
        )
        .child(sharing_footer(s, p))
}

fn filter_button(s: &State, p: Palette) -> El {
    Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
        .icon(&icons::FILTER, 16.0)
        .selected(s.filter_open || s.filter != DeviceFilter::All || s.available_only)
        .build(p)
        .key("sidebar-filter")
        .label("Filter devices")
        .help("Filter devices")
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.filter_open = !s.filter_open;
            tx.instant();
        })
}

fn filters(s: &State, p: Palette) -> El {
    if !s.filter_open {
        if !s.available_only && s.filter == DeviceFilter::All {
            return el();
        }
        let label = match (s.filter, s.available_only) {
            (DeviceFilter::All, _) => "Available".to_string(),
            (os, true) => format!("{} · Available", os.label()),
            (os, false) => os.label().to_string(),
        };
        return row()
            .w_full()
            .items_center()
            .child(tone_chip(ChipKind::Neutral, label, p))
            .child(spacer())
            .child(
                Button::new(ButtonKind::Ghost, "Reset", ButtonStyle::COMPACT)
                    .build(p)
                    .h(28.0)
                    .key("filter-reset")
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        s.filter = DeviceFilter::All;
                        s.available_only = false;
                        tx.instant();
                    }),
            );
    }
    let mut platforms = row().w_full().gap(2.0);
    for os in [DeviceFilter::All, DeviceFilter::Ios, DeviceFilter::Android] {
        platforms = platforms.child(
            Button::new(ButtonKind::Ghost, os.label(), ButtonStyle::COMPACT)
                .selected(os == s.filter)
                .build(p)
                .px(6.0)
                .grow(1.0)
                .checked(os == s.filter)
                .key(format!("filter-{}", os.label()))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.filter = os;
                    tx.instant();
                }),
        );
    }
    col().w_full().gap(4.0).child(platforms).child(
        row()
            .key("available-only")
            .w_full()
            .h(34.0)
            .px(6.0)
            .items_center()
            .radius(p.radius.md)
            .role("switch")
            .label("Available only")
            .checked(s.available_only)
            .hover(p.c.hover)
            .focusable(true)
            .press_on_return()
            .focus_ring(1.5, 1.0, p.c.border_focus)
            .child(
                text("Available only")
                    .font(p.ty.ui_medium)
                    .color(p.c.text_base),
            )
            .child(spacer())
            .child(toggle_switch(s.available_only, false, p))
            .on_press(|s: &mut State, tx: &mut Tx| {
                s.available_only = !s.available_only;
                tx.instant();
            }),
    )
}

const DEVICE_ROW_HEIGHT: f32 = 50.;

fn device_group(heading: &str, devices: &[&DeviceInfo], p: Palette) -> El {
    let group = col()
        .key(format!("group-{heading}"))
        .w_full()
        .min_w(0.0)
        .gap(2.0)
        .child(
            row()
                .w_full()
                .px(8.0)
                .pb(4.0)
                .items_center()
                .child(text(heading).font(p.ty.text_xsmall).color(p.c.text_muted))
                .child(spacer())
                .child(
                    text(format!("{}", devices.len()))
                        .font(p.ty.text_xsmall)
                        .color(p.c.text_faint),
                ),
        );
    const ROW_STEP: f32 = DEVICE_ROW_HEIGHT + 2.;
    let ids: std::sync::Arc<[_]> = devices.iter().map(|d| d.id.clone()).collect();
    let keys = ids.clone();
    group.child(col().w_full().growth(GrowthSpec::default()).virtual_rows(
        ids.len(),
        ROW_STEP,
        move |_: &State, i| format!("row-{}", keys[i]).into(),
        move |s: &State, i| {
            s.displayed_device(&ids[i])
                .map(|d| {
                    col()
                        .w_full()
                        .h(ROW_STEP)
                        .child(sidebar_device_row(s, d, p))
                })
                .unwrap_or_else(el)
        },
    ))
}

fn sidebar_device_row(s: &State, d: &DeviceInfo, p: Palette) -> El {
    let t = &p.c;
    let selected = s.focused.as_deref() == Some(d.id.as_str());
    let (status_text, status_tone) = tile_status(s, d, p);
    let meta = overview::metadata(s, d);
    // The header identifies the phone model. Keep connection source visible here.
    let battery = d
        .battery_level
        .map(|v| format!(" · {:.0}%", v.clamp(0., 1.) * 100.))
        .unwrap_or_default();
    let id = d.id.clone();
    let mut row_el = row()
        .key(format!("nav-{}", d.id))
        .w_full()
        .min_w(0.0)
        .h(DEVICE_ROW_HEIGHT)
        .px(10.0)
        .gap(10.0)
        .items_center()
        .radius(p.radius.md)
        .focusable(true)
        .role("button")
        .label(format!("Open {} · {status_text} · {meta}{battery}", d.name))
        .help(format!("{} · {meta} · {status_text}{battery}", d.name))
        .press_on_return()
        .focus_ring(1.5, 1.0, p.c.border_focus)
        .hover(t.hover)
        .press(t.pressed)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.select_device(&id);
            tx.instant();
        })
        .child(
            icon(
                if s.favorites.contains(&d.id) {
                    &icons::STAR
                } else if s.relays.contains_key(&d.id) {
                    &icons::GLOBE
                } else {
                    &icons::SMARTPHONE
                },
                16.0,
            )
            .color(if s.favorites.contains(&d.id) {
                t.warning.icon
            } else if selected {
                t.icon_base
            } else {
                t.icon_muted
            }),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(4.0)
                        .child(
                            text(d.name.clone())
                                .font(p.ty.ui_compact)
                                .color(if selected { t.text_base } else { t.text_muted })
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(overview::activity(s, d, p).unwrap_or_else(el)),
                )
                .child(
                    text(meta)
                        .font(p.ty.text_xsmall)
                        .color(t.text_muted.mix(t.text_faint, 0.3))
                        .truncate(),
                ),
        )
        .child(dot(status_tone.icon, 6.).help(status_text));

    if selected {
        row_el = row_el.fill(if p.dark {
            t.layer_01.mix(t.bg_deep, 0.20)
        } else {
            t.layer_03
        });
    }
    row_el
}

/// Bottom sidebar control: "Share on LAN" toggle for company-wide discovery.
fn sharing_footer(s: &State, p: Palette) -> El {
    let t = &p.c;
    let shared = s.sharing.as_ref().is_some_and(|sh| sh.shared);
    let supported = s.sharing.is_some();
    let health_color = match &s.server {
        ServerState::Live if shared => p.c.success.fg,
        ServerState::Live => p.c.icon_faint,
        ServerState::Waiting => p.c.warning.fg,
        ServerState::Unreachable(_) => p.c.danger.fg,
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
        .h(57.0)
        .items_center()
        .gap(10.0)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(dot(health_color, 7.0))
                .child(icon(&icons::WIFI_SHARE, 16.0).color(if shared {
                    p.c.text_accent
                } else {
                    t.text_muted
                })),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text("Share on LAN")
                        .font(p.ty.ui_compact)
                        .color(t.text_base),
                )
                .child(
                    text(sub)
                        .font(p.ty.text_xsmall)
                        .color(t.text_muted.mix(t.text_faint, 0.3))
                        .truncate(),
                ),
        );

    if supported {
        bar = bar.child(
            el().key("lan-share-toggle")
                .role("switch")
                .checked(shared)
                .focusable(!s.sharing_busy)
                .press_on_return()
                .focus_ring(1.5, 1.5, p.c.border_focus)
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
    col()
        .w_full()
        .px(12.0)
        .child(el().w_full().h(1.0).fill(t.border_muted))
        .child(bar)
}

fn resizer(left: bool, x: f32, width: f32, max: f32, p: Palette) -> El {
    let (key, min) = if left {
        ("sidebar_width", 232.0)
    } else {
        ("inspector_width", 284.0)
    };
    el().key(key)
        .absolute(x - 3.0, 0.0)
        .w(6.0)
        .h_full()
        .cursor(Cursor::ResizeColumn)
        // Keep the full drag target without painting through the rounded corners.
        .hover_group()
        .center()
        .child(
            el().size(2.0, 40.0)
                .radius(1.0)
                .fill(p.c.icon_muted)
                .group_opacity(0.0, 1.0)
                .hover_motion(p.motion.control, p.motion.control),
        )
        .help("Drag to resize. Double-click to reset.")
        .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            let pref = if left {
                &mut s.sidebar_width
            } else {
                &mut s.inspector_width
            };
            match drag.phase {
                Phase::Down => {
                    drag.data = width;
                    drag.data_xy[0] = pref.unwrap_or_default();
                    return;
                }
                Phase::Up if drag.cancelled() => {
                    *pref = (drag.data_xy[0] > 0.0).then_some(drag.data_xy[0]);
                }
                Phase::Up if drag.clicks == 2 => {
                    *pref = None;
                }
                _ => {
                    let delta = if left { drag.dx } else { -drag.dx };
                    *pref = Some((drag.data + delta).clamp(min, max).round());
                }
            }
            if matches!(drag.phase, Phase::Up)
                && !drag.cancelled()
                && let Some(prefs) = s.prefs.as_mut()
            {
                if let Some(value) = pref {
                    let _ = prefs.set(key, value);
                } else {
                    let _ = prefs.remove(key);
                }
            }
            tx.instant();
        })
}

fn battery_level(level: f32, p: Palette) -> El {
    let level = level.clamp(0., 1.);
    let ink = p.c.icon_muted;
    let mut cell = el().size(16., 9.).radius(2.).border(1., ink);
    if level > 0. {
        cell = cell.child(
            el().absolute(2., 2.)
                .size((12. * level).max(1.), 5.)
                .radius(1.)
                .fill(if level <= 0.15 { p.c.warning.icon } else { ink }),
        );
    }
    row()
        .key("stage-battery")
        .items_center()
        .gap(5.)
        .child(
            row()
                .items_center()
                .gap(1.)
                .child(cell)
                .child(el().size(1.5, 4.).radius(0.75).fill(ink)),
        )
        .child(
            text(format!("{:.0}%", level * 100.))
                .font(p.ty.text_xsmall.features("'tnum' 1"))
                .color(p.c.text_muted),
        )
        .help("Battery level")
}

struct StageLayout {
    show_left: bool,
    show_right: bool,
    compact: bool,
    stage_w: f32,
    win_h: f32,
    titlebar_inset: f32,
}

fn center_stage(s: &State, selected: Option<&DeviceInfo>, layout: StageLayout, p: Palette) -> El {
    let StageLayout {
        show_left,
        show_right,
        compact,
        stage_w,
        win_h,
        titlebar_inset,
    } = layout;
    let t = &p.c;
    let lead_pad = if show_left {
        16.0
    } else {
        titlebar_inset.max(16.0)
    };

    let nav_width = if show_left { 0.0 } else { 88.0 };
    let inspector_button = if show_right { 0.0 } else { 44.0 };
    let inline_w = stage_w - lead_pad - 16.0 - nav_width - inspector_button;
    let stacked = selected.is_some_and(|d| {
        let wide_status = s.relays.contains_key(&d.id)
            || s.remote_share_states.get(&d.id).is_some_and(|status| {
                !matches!(
                    status,
                    RemoteShareStatus::Idle | RemoteShareStatus::Error { .. }
                )
            });
        inline_w
            < if wide_status || s.previews.recording_started_at(&d.id).is_some() {
                620.
            } else {
                510.
            }
    });
    let stage_h = win_h - if stacked { 96.0 } else { 52.0 };
    let mut second_row = None;
    let mut header = row()
        .w_full()
        .h(52.0)
        .pl(lead_pad)
        .pr(16.0)
        .items_center()
        .gap(10.0);

    if !show_left {
        header = header.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::SIDEBAR_LEFT, 16.0)
                .build(p)
                .key("reveal-sidebar")
                .label("Show sidebar")
                .help(shortcut("Show devices sidebar", "B"))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.reveal_sidebar(compact);
                    tx.instant();
                }),
        );
    }

    if let Some(device) = selected {
        if !show_left {
            header = header.child(overview::back_button(p));
        }
        let is_relay = s.relays.contains_key(&device.id);
        let mut sub_parts = Vec::new();
        if let Some(model) = display_model(device.model.as_deref()).filter(|m| *m != device.name) {
            sub_parts.push(model.to_string());
        }
        if is_relay {
            sub_parts.push("Remote session".to_string());
        } else {
            let platform = platform_label(device.platform);
            sub_parts.push(
                match device.os_version.as_deref().filter(|v| !v.is_empty()) {
                    Some(ver) => format!("{platform} {ver}"),
                    None => platform.to_string(),
                },
            );
            if let Some(server) = s.server_label(&device.id) {
                sub_parts.push(server);
            }
        }

        let title = row()
            .w_full()
            .items_center()
            .gap(9.)
            .child(
                text(device.name.clone())
                    .key("stage-device-title")
                    .font(rune::TextStyle::new(14., 530.).lh(18.).tracking(-0.04))
                    .color(t.text_base)
                    .min_w(0.)
                    .shrink()
                    .truncate()
                    .help_when_truncated(device.name.clone()),
            )
            .child(stage_status(s, device, p));
        let subtitle = sub_parts.join(" · ");
        let mut metadata = row().w_full().items_center().gap(10.).child(
            text(subtitle.clone())
                .font(p.ty.text_xsmall)
                .color(t.text_muted)
                .min_w(0.)
                .shrink()
                .truncate()
                .help_when_truncated(subtitle),
        );
        if let Some(level) = device.battery_level {
            metadata = metadata.child(battery_level(level, p));
        }
        header = header.child(
            col()
                .grow(1.)
                .min_w(0.)
                .gap(2.)
                .child(title)
                .child(metadata),
        );
        let actions = stage_toolbar_actions(s, device, p);
        if stacked {
            second_row = Some(
                row()
                    .w_full()
                    .h(44.0)
                    .items_center()
                    .px(8.0)
                    .child(spacer())
                    .child(actions)
                    .child(spacer()),
            );
        } else {
            header = header.child(actions);
        }
        if !show_right {
            header = header.child(
                Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                    .icon(&icons::INSPECTOR, 16.0)
                    .build(p)
                    .key("reveal-inspector")
                    .label("Show inspector")
                    .help(shortcut("Show inspector", "⇧B"))
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.reveal_inspector(compact);
                        tx.instant();
                    }),
            );
        }
    } else {
        if !show_left {
            header = header.child(command_button(p));
        }
        header = header
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(if has_overview(s) {
                            "Device Overview"
                        } else {
                            "OpenDevice"
                        })
                        .font(p.ty.ui_compact)
                        .color(t.text_base),
                    )
                    .child(
                        text(summary(s))
                            .font(p.ty.text_xsmall)
                            .color(t.text_muted)
                            .truncate(),
                    ),
            )
            .child(if has_overview(s) {
                overview::view_switch(s, p)
            } else {
                el()
            })
            .child(
                Button::new(
                    ButtonKind::Ghost,
                    if stage_w < 600.0 || has_overview(s) {
                        ""
                    } else {
                        "Report Problem"
                    },
                    ButtonStyle::COMPACT,
                )
                .icon(&icons::BUG, 14.0)
                .selected(s.report_open)
                .build(p)
                .key("report-open")
                .label("Report a problem")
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
        stage_empty(s, stage_w, stage_h, p)
    };

    let mut stage = col()
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.c.bg_base)
        .child(header.key("stage-header"));
    if let Some(bar) = second_row {
        stage = stage.child(bar.key("stage-actions"));
    }
    stage.child(body)
}

/// Keep active remote sessions accessible even if local discovery is unavailable.
fn has_overview(s: &State) -> bool {
    (!s.devices.is_empty() && matches!(s.server, ServerState::Live)) || !s.relays.is_empty()
}

fn stage_empty(s: &State, stage_w: f32, stage_h: f32, p: Palette) -> El {
    let t = &p.c;

    if has_overview(s) {
        let grid = overview::devices(s, stage_w, stage_h, p);
        return if let Some(toast) = &s.toast {
            col()
                .grow(1.)
                .min_h(0.)
                .w_full()
                .child(grid)
                .child(notice_view(toast, stage_w, p))
        } else {
            grid
        };
    }
    let (headline, subtitle, accent, is_error) = match &s.server {
        ServerState::Unreachable(err) => (
            "Local device service isn't responding",
            format!("Try restarting OpenDevice, or export logs below so we can help.\n({err})"),
            p.c.danger,
            true,
        ),
        ServerState::Waiting => (
            "Starting OpenDevice…",
            "Warming up USB discovery and peer-to-peer networking.".to_string(),
            p.c.warning,
            false,
        ),
        ServerState::Live => return first_run_stage(s, stage_w, stage_h, p).key("first-run"),
    };

    let mut box_el = col()
        .items_center()
        .gap(14.0)
        .w_full()
        .max_w(440.0)
        .child(
            el().size(44.0, 44.0)
                .radius(p.radius.lg)
                .fill(accent.bg)
                .border(1.0, accent.border)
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
                    .color(accent.fg),
                ),
        )
        .child(
            col()
                .items_center()
                .gap(6.0)
                .w_full()
                .child(text(headline).font(p.ty.body_medium).color(t.text_base))
                .child(
                    text(subtitle)
                        .font(if is_error { p.ty.mono } else { p.ty.ui })
                        .color(t.text_muted)
                        .align(rune::Align::Center)
                        .wrap(),
                ),
        );

    if is_error {
        box_el = box_el.child(
            Button::new(
                ButtonKind::Primary,
                "Report a Problem…",
                ButtonStyle::REGULAR,
            )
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
fn first_run_stage(s: &State, stage_w: f32, stage_h: f32, p: Palette) -> El {
    let t = &p.c;
    let wide = stage_w >= 860.0;

    let hero = col()
        .items_center()
        .gap(8.0)
        .w_full()
        .max_w(520.0)
        .child(
            el().size(46.0, 46.0)
                .radius(p.radius.xl)
                .fill(p.c.info.bg)
                .border(1.0, p.c.info.border)
                .center()
                .child(icon(&icons::SMARTPHONE, 21.0).color(p.c.text_accent)),
        )
        .child(
            text("Connect a phone to get started")
                .font(p.ty.body_medium)
                .color(t.text_base),
        )
        .child(
            text("Plug in your phone or enter a code to connect remotely.")
                .max_w_full()
                .font(p.ty.ui)
                .color(t.text_muted)
                .align(rune::Align::Center)
                .wrap(),
        );

    let usb_card = onboarding_card(
        &icons::SMARTPHONE,
        p.c.info,
        "Connect via USB",
        "Connect an iPhone or Android phone with a USB cable. It appears automatically in the left sidebar.",
        p,
        if s.readiness.checked {
            usb_readiness_rows(s, p)
        } else {
            text("Checking iOS & Android USB setup…")
                .font(p.ty.text_xsmall)
                .color(t.text_muted)
        },
    );

    let p2p_card = onboarding_card(
        &icons::GLOBE,
        p.c.success,
        "Connect remotely",
        "Enter a teammate’s 9-digit code to connect to their phone. No USB needed.",
        p,
        row().w_full().pt(4.0).child(
            Button::new(
                ButtonKind::Primary,
                "Enter 9-Digit Code",
                ButtonStyle::REGULAR,
            )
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
        p.c.warning,
        "Share on Wi-Fi",
        if lan_shared {
            "LAN sharing is ON — teammates on your Wi-Fi can see and control phones plugged into this computer."
        } else {
            "Turn on Share on LAN to let teammates on the same Wi-Fi view and control your USB phones."
        },
        p,
        row().w_full().pt(4.0).child(
            Button::new(
                ButtonKind::Secondary,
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
        .child(text("·").font(p.ty.text_xsmall).color(t.text_muted))
        .child(
            Button::new(
                ButtonKind::Ghost,
                if stage_w < 520.0 {
                    "Report a Problem"
                } else {
                    "Phone not showing up? Report a Problem"
                },
                ButtonStyle::COMPACT,
            )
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
        let tone = if toast.ok { p.c.success } else { p.c.danger };
        content = content.child(
            row()
                .px(12.0)
                .py(7.0)
                .items_center()
                .gap(8.0)
                .radius(p.radius.md)
                .fill(t.layer_01)
                .border(1.0, tone.border)
                .child(dot(tone.icon, 7.0))
                .child(
                    text(toast.message.clone())
                        .font(p.ty.text_xsmall)
                        .color(t.text_base),
                ),
        );
    }

    el().w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(if wide && stage_h > 525.0 {
            col().w_full().min_h(stage_h).center().child(content)
        } else {
            content
        })
}

fn onboarding_card(
    ic: &'static Icon,
    accent: StateColors,
    title: &str,
    description: &str,
    p: Palette,
    body: El,
) -> El {
    let t = &p.c;
    col()
        .w_full()
        .min_w(0.0)
        .padding(16.0)
        .gap(10.0)
        .radius(p.radius.xl)
        .fill(t.layer_01)
        .border(1.0, p.c.border_muted)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    el().size(28.0, 28.0)
                        .radius(p.radius.md)
                        .fill(accent.bg)
                        .center()
                        .child(icon(ic, 14.0).color(accent.fg)),
                )
                .child(text(title).font(p.ty.ui_medium).color(t.text_base)),
        )
        .child(
            text(description)
                .font(p.ty.text_xsmall)
                .color(t.text_muted)
                .wrap(),
        )
        .child(spacer())
        .child(body)
}

/// Compact iOS & Android USB readiness indicators with 1-click copyable
/// install commands when `adb` or `scrcpy-server` is missing.
fn usb_readiness_rows(s: &State, p: Palette) -> El {
    let t = &p.c;
    let mut list = col().w_full().min_w(0.0).gap(8.0).pt(4.0);
    for item in s.readiness.items.iter().filter(|i| i.label != "Direct P2P") {
        let tone = if item.ok { p.c.success } else { p.c.warning };
        let dot_color = if p.dark { tone.fg } else { tone.icon };
        let mut col_el = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(3.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(text(item.label).font(p.ty.text_xsmall).color(t.text_base))
                    .child(spacer())
                    .child(
                        text(if item.ok { "Ready" } else { "Setup needed" })
                            .font(p.ty.text_xsmall)
                            .color(dot_color),
                    ),
            )
            .child(
                text(item.detail.clone())
                    .font(p.ty.text_xsmall)
                    .color(t.text_muted)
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
                        .radius(p.radius.md)
                        .fill(t.bg_button_neutral)
                        .border(1.0, p.c.border_muted)
                        .help(hint.clone())
                        .child(
                            text(hint.clone())
                                .font(p.ty.mono)
                                .color(t.text_base)
                                .grow(1.0)
                                .min_w(0.0)
                                .wrap(),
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
                        .radius(p.radius.md)
                        .fill(t.bg_button_neutral)
                        .border(1.0, p.c.border_muted)
                        .child(
                            text(hint.clone())
                                .font(p.ty.text_xsmall)
                                .color(t.text_base)
                                .wrap(),
                        ),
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
