//! Browsing never claims a control session. Reuse surfaces already owned by PreviewHub.
use super::*;

fn go_back(s: &mut State, tx: &mut Tx) {
    if let Some(id) = s.close_device() {
        tx.focus(format!("overview-{id}"), true);
    }
    tx.instant();
}

pub(super) fn back_button(p: Palette) -> El {
    Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
        .icon(&icons::GRID, 15.0)
        .build(p)
        .key("back-overview")
        .label("Device Overview")
        .help("Device Overview (Esc)")
        .on_press(go_back)
}

pub(super) fn navigation(s: &State, p: Palette) -> El {
    let active = s.focused.is_none();
    row()
        .key("nav-overview")
        .w_full()
        .h(36.0)
        .items_center()
        .gap(9.0)
        .px(10.0)
        .role("button")
        .label("Device Overview")
        .focusable(true)
        .press_on_return()
        .focus_ring(1.5, 1.0, p.c.border_focus)
        .radius(p.radius.md)
        .fill(if active {
            p.c.layer_02
        } else {
            Color::TRANSPARENT
        })
        .hover(p.c.hover)
        .press(p.c.pressed)
        .on_press(go_back)
        .child(icon(&icons::GRID, 15.0).color(if active {
            p.c.text_accent
        } else {
            p.c.text_muted
        }))
        .child(
            text("Device Overview")
                .font(p.ty.ui_compact)
                .color(if active {
                    p.c.text_base
                } else {
                    p.c.text_muted
                }),
        )
}

pub(super) fn view_switch(s: &State, p: Palette) -> El {
    let mut bar = row()
        .gap(2.0)
        .radius(p.radius.md)
        .padding(2.0)
        .fill(p.c.bg_button_neutral);
    for (list, glyph, name, key) in [
        (false, &icons::GRID, "Grid view", "overview-grid"),
        (true, &icons::LIST, "List view", "overview-list"),
    ] {
        let active = list == s.list_view;
        bar = bar.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(glyph, 15.0)
                .selected(active)
                .build(p)
                .h(30.0)
                .key(key)
                .label(name)
                .help(name)
                .checked(active)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.set_list(list);
                    tx.instant();
                }),
        );
    }
    if s.list_view {
        return bar;
    }
    let mut sizes = row().items_center().gap(1.0);
    for (delta, glyph, key, label) in [
        (-1, &icons::MINUS, "zoom-out", "Smaller previews"),
        (1, &icons::PLUS, "zoom-in", "Larger previews"),
    ] {
        sizes = sizes.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(glyph, 16.)
                .disabled((s.preview_zoom + delta).abs() > 2)
                .build(p)
                .key(key)
                .help(label)
                .label(label)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.change_zoom(delta);
                    tx.instant();
                }),
        );
    }
    row().gap(8.).items_center().child(sizes).child(bar)
}

impl State {
    pub(super) fn change_zoom(&mut self, delta: i8) {
        self.preview_zoom = (self.preview_zoom + delta).clamp(-2, 2);
        if let Some(prefs) = self.prefs.as_mut() {
            let _ = prefs.set("preview_zoom", &self.preview_zoom);
        }
    }
    pub(super) fn set_list(&mut self, list: bool) {
        self.list_view = list;
        if let Some(prefs) = self.prefs.as_mut() {
            let _ = prefs.set("list_view", &list);
        }
    }
}

const GAP: f32 = 12.0;
#[derive(Clone, Copy)]
struct Grid {
    cols: usize,
    width: f32,
    height: f32,
    top: f32,
}

fn layout(width: f32, height: f32, count: usize, zoom: i8, list: bool) -> Grid {
    let inner = width - 40.;
    if list {
        return Grid {
            cols: 1,
            width: inner,
            height: 62.,
            top: 20.,
        };
    }
    let scale = 1.0 + zoom as f32 * 0.15;
    let small = count <= 4;
    let target = if small { 285. } else { 265. };
    let capacity = ((inner + GAP) / (target * scale).max(224.)).floor() as usize;
    let mut cols = capacity.clamp(1, count.clamp(1, 8));
    // Four devices look better in two balanced rows than three plus a singleton.
    if count == 4 && cols == 3 {
        cols = 2;
    }
    let rows = count.div_ceil(cols);
    let slot = ((inner + GAP) / cols as f32 - GAP).floor();
    let usable = (height - 40. - (rows - 1) as f32 * GAP) / rows as f32;
    let base = match count {
        1 => (height * 0.78).clamp(320., 690.),
        2..=4 => usable.clamp(305., 520.),
        _ => 256.,
    };
    let h = (base * scale).clamp(206., (height - 40.).max(206.));
    let w = if small {
        slot.min((h * 0.92).clamp(280., 540.))
    } else {
        slot
    };
    let top = if small {
        ((height - (h + GAP) * rows as f32) / 2.).max(20.)
    } else {
        20.
    };
    Grid {
        cols,
        width: w,
        height: h.floor(),
        top: top.floor(),
    }
}

pub(super) fn devices(s: &State, width: f32, height: f32, p: Palette) -> El {
    let mut devices: Vec<_> = s
        .sorted_lan_devices()
        .into_iter()
        .chain(s.relays.values().map(|r| &r.device))
        .filter(|d| s.matches_sidebar(d))
        .collect();
    if devices.is_empty() {
        return col()
            .w_full()
            .grow(1.0)
            .center()
            .gap(12.0)
            .child(icon(&icons::SEARCH, 24.0).color(p.c.text_muted))
            .child(
                text("No matching devices")
                    .font(p.ty.ui.lh(18.))
                    .color(p.c.text_base),
            )
            .child(
                Button::new(
                    ButtonKind::Secondary,
                    "Clear search and filters",
                    ButtonStyle::COMPACT,
                )
                .build(p)
                .key("clear-overview")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.search.clear();
                    s.filter = DeviceFilter::All;
                    s.available_only = false;
                    tx.instant();
                }),
            );
    }
    devices.sort_by_key(|d| {
        (
            !s.favorites.contains(&d.id),
            s.recent
                .iter()
                .position(|id| id == &d.id)
                .unwrap_or(usize::MAX),
        )
    });
    let list = s.list_view;
    let grid = layout(width, height, devices.len(), s.preview_zoom, list);
    let cols = grid.cols;
    let row_h = grid.height + GAP;
    let center = devices.len() <= 4 && !list;
    // Only mount visible rows on large farms. A row contains device IDs, never video frames.
    let ids: Vec<_> = devices.iter().map(|d| d.id.clone()).collect();
    let rows = col()
        .w_full()
        .min_w(0.0)
        .growth(GrowthSpec::default())
        .virtual_rows(
            ids.len().div_ceil(cols),
            row_h,
            move |_: &State, i| format!("overview-row-{cols}-{row_h}-{i}").into(),
            move |s: &State, i| {
                let mut line = row().w_full().h(row_h).gap(GAP);
                if center {
                    line = line.center();
                }
                for id in ids.iter().skip(i * cols).take(cols) {
                    if let Some(d) = s.displayed_device(id) {
                        line = line.child(card(s, d, grid.width, grid.height, list, p));
                    }
                }
                line
            },
        );
    col()
        .key(if list { "device-list" } else { "device-grid" })
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(10.0)
        .child(col().w_full().px(20.).pt(grid.top).pb(8.).child(rows))
}

fn favorite(s: &State, d: &DeviceInfo, p: Palette) -> El {
    let active = s.favorites.contains(&d.id);
    let name = if active {
        "Remove from favorites"
    } else {
        "Add to favorites"
    };
    let id = d.id.clone();
    el().key(format!("favorite-{id}"))
        .size(32.0, 32.0)
        .center()
        .radius(p.radius.md)
        .role("button")
        .label(format!("{name} · {}", d.name))
        .help(name)
        .checked(active)
        .focusable(true)
        .press_on_return()
        .focus_ring(1.5, 1.0, p.c.border_focus)
        .hover(p.c.hover)
        .press(p.c.pressed)
        .child(icon(&icons::STAR, 16.0).color(if active {
            p.c.warning.fg
        } else {
            p.c.text_muted
        }))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            if let Some(pos) = s.favorites.iter().position(|v| v == &id) {
                s.favorites.remove(pos);
            } else {
                s.favorites.push(id.clone());
            }
            if let Some(prefs) = s.prefs.as_mut() {
                let _ = prefs.set("favorites", &s.favorites);
            }
            tx.instant();
        })
}

pub(super) fn metadata(s: &State, d: &DeviceInfo) -> String {
    let os = platform_label(d.platform);
    let source = if s.relays.contains_key(&d.id) {
        "Remote".into()
    } else if !s.is_default_server(&s.device_server(&d.id)) {
        s.server_label(&d.id).unwrap_or_else(|| "LAN".into())
    } else if matches!(
        d.platform,
        Platform::EmulatorAndroid | Platform::EmulatorIos
    ) {
        "Local".into()
    } else {
        "USB".into()
    };
    match d.os_version.as_deref().filter(|v| !v.is_empty()) {
        Some(v) => format!("{os} {v} · {source}"),
        None => format!("{os} · {source}"),
    }
}

pub(super) fn activity(s: &State, d: &DeviceInfo, p: Palette) -> Option<El> {
    let recording = s.previews.recording_started_at(&d.id).is_some();
    let shared = s
        .remote_share_states
        .get(&d.id)
        .is_some_and(RemoteShareStatus::is_live);
    if !recording && !shared {
        return None;
    }
    let mut marks = row().items_center().gap(4.0);
    if recording {
        marks = marks.child(
            icon(&icons::RECORD, 14.0)
                .color(p.c.danger.fg)
                .label("Recording")
                .help("Recording"),
        );
    }
    if shared {
        marks = marks.child(
            icon(&icons::GLOBE, 14.0)
                .color(p.c.text_accent)
                .label("Sharing")
                .help("Remote sharing active"),
        );
    }
    Some(marks)
}

fn card(s: &State, d: &DeviceInfo, w: f32, h: f32, list: bool, p: Palette) -> El {
    let id = d.id.clone();
    let (label, tone) = tile_status(s, d, p);
    let mut status = row()
        .items_center()
        .gap(7.0)
        .child(status_pill(p, label, tone));
    if (list || w >= 250.)
        && let Some(level) = d.battery_level
    {
        status = status.child(
            text(format!("{:.0}%", level.clamp(0.0, 1.0) * 100.0))
                .font(p.ty.text_xsmall)
                .color(p.c.text_muted),
        );
    }
    if let Some(activity) = activity(s, d, p) {
        status = status.child(activity);
    }
    let mut subtitle = metadata(s, d);
    if !list
        && let Some(model) = display_model(d.model.as_deref())
        && model != d.name
    {
        subtitle = format!("{model} · {subtitle}");
    }
    let title = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(
            text(d.name.clone())
                .font(p.ty.ui.lh(18.))
                .color(p.c.text_base)
                .truncate(),
        )
        .child(
            text(subtitle.clone())
                .font(p.ty.text_xsmall)
                .color(p.c.text_muted)
                .truncate(),
        );
    let details = row().w_full().items_center().gap(8.0).child(title);
    let mut content = if list {
        row()
            .size(w, h)
            .items_center()
            .pl(14.0)
            .pr(84.0)
            .gap(12.0)
            .child(icon(&icons::SMARTPHONE, 20.0).color(p.c.text_muted))
            .child(details.grow(1.0).min_w(0.0))
            .child(status)
    } else {
        col()
            .size(w, h)
            .padding(14.0)
            .gap(8.0)
            .child(status)
            .child(thumbnail(s, d, w - 32.0, h - 116., p))
            .child(details.child(icon(&icons::NEXT, 14.0).color(p.c.text_muted)))
    };
    content = content
        .key(format!("overview-{id}"))
        .role("button")
        .label(format!("Open {} · {label} · {subtitle}", d.name))
        .help(d.name.clone())
        .focusable(true)
        .press_on_return()
        .focus_ring(1.5, 1.0, p.c.border_focus)
        .radius(p.radius.xl)
        .fill(p.c.layer_01)
        .border(1.0, p.c.border_muted)
        .hover_border(p.c.border_strong)
        .hover(p.c.hover)
        .press(p.c.pressed)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.select_device(&id);
            tx.instant();
        });
    let copy_y = if list { (h - 32.) / 2. } else { 9. };
    // Keep quick actions outside the open button. A click never claims a session.
    let mut quick = col().items_center().gap(2.);
    if !list
        && s.preview_states.get(&d.id).is_some_and(|tile| {
            tile.state.status == PreviewStatus::Live
                && tile.surface.is_some()
                && tile.state.decode_error.is_none()
        })
    {
        let (device, name) = (d.id.clone(), d.name.clone());
        quick = quick.child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::CAMERA, 15.)
                .build(p)
                .h(32.)
                .min_w(32.)
                .px(6.)
                .key(format!("quick-shot-{device}"))
                .label(format!("Take screenshot of {name}"))
                .help("Copy screenshot and save to Desktop")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.take_screenshot(&device, &name, tx);
                    tx.instant();
                }),
        );
    }
    let quick_top = if list { copy_y } else { 48. };
    quick = quick
        .child(copy_id_button(d, p))
        .group_opacity(0., 1.)
        .hover_motion(p.motion.control, p.motion.control);
    let quick = if list {
        quick.absolute(w - 76., quick_top)
    } else {
        quick
            .absolute(w - 48., quick_top)
            .w(36.)
            .padding(2.)
            .radius(p.radius.md)
            .fill(p.c.layer_02)
    };
    el().size(w, h)
        .hover_group()
        .child(content)
        .child(quick)
        .child(favorite(s, d, p).absolute(w - 42.0, if list { (h - 32.0) / 2.0 } else { 9.0 }))
}

pub(super) fn copy_id_button(d: &DeviceInfo, p: Palette) -> El {
    let id = d.id.clone();
    Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
        .icon(&icons::COPY, 15.)
        .build(p)
        .key(format!("copy-id-{id}"))
        .h(32.)
        .min_w(32.)
        .px(6.)
        .label(format!("Copy device ID for {}", d.name))
        .help("Copy device ID")
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.copy(id.clone());
            s.show_toast(true, "Device ID copied");
            tx.instant();
        })
}

fn thumbnail(s: &State, d: &DeviceInfo, width: f32, height: f32, p: Palette) -> El {
    let preview = s.preview_states.get(&d.id);
    let screen = preview
        .and_then(|pr| pr.state.screen)
        .filter(|&(w, h)| w > 0 && h > 0)
        .or_else(|| {
            (d.screen_width > 0 && d.screen_height > 0).then_some((d.screen_width, d.screen_height))
        });
    let fitted = input::fit_rect(width, height, screen.or(Some((9, 19))));
    let (w, h) = (fitted.w, fitted.h);
    let holder = el().w_full().grow(1.0).center();
    if let Some(pr) = preview
        && pr.state.status == PreviewStatus::Live
        && pr.state.decode_error.is_none()
        && let Some(surface) = &pr.surface
    {
        let (sx, sy) = input::screen_crop_scale(screen, pr.state.coded);
        return holder.child(
            el().size(w, h).clip_rounded(p.radius.md).child(
                el().absolute(0.0, 0.0)
                    .size(w * sx, h * sy)
                    .native_surface(surface, SurfaceFit::Stretch),
            ),
        );
    }
    let tint = if d.status == DeviceStatus::Offline {
        p.c.icon_faint
    } else {
        p.c.icon_muted
    };
    let device = el()
        .size(w, h)
        .radius(p.radius.lg)
        .fill(p.c.bg_base)
        .border(1.0, p.c.border_strong)
        .center()
        .child(
            el().absolute(w * 0.36, 6.0)
                .size(w * 0.28, 3.0)
                .radius(1.5)
                .fill(p.c.icon_faint),
        )
        .child(
            el().absolute(w * 0.32, h - 7.0)
                .size(w * 0.36, 2.0)
                .radius(1.0)
                .fill(p.c.icon_faint),
        )
        .child(
            if s.relays.contains_key(&d.id) || d.status == DeviceStatus::Offline {
                icon(
                    if d.status == DeviceStatus::Offline {
                        &icons::POWER
                    } else {
                        &icons::GLOBE
                    },
                    20.0,
                )
                .color(tint)
            } else {
                // A neutral app grid distinguishes the placeholder from a live stream.
                let mut grid = col().gap(4.0);
                for _ in 0..2 {
                    let mut line = row().gap(4.0);
                    for _ in 0..2 {
                        line = line.child(el().size(9.0, 9.0).radius(p.radius.xs).fill(tint));
                    }
                    grid = grid.child(line);
                }
                grid
            },
        );
    holder.child(device)
}
