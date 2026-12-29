//! OS-aware right-inspector Settings pane:
//! - Android / Emulator: grouped settings with OpenCode
//!   toggle switches for boolean ADB settings, choice chips for multi-value
//!   settings, search filter, QA Preset / Reset / Refresh, and sticky Apply bar.
//! - iOS / iOS Simulator: Hides all Android-only ADB settings cleanly and
//!   presents stream controls.

use super::*;

/// OS-aware settings pane inside the right inspector.
pub(super) fn dev_section(s: &State, d: &DeviceInfo, input_active: bool, p: Palette) -> El {
    if matches!(d.platform, Platform::Ios | Platform::EmulatorIos) {
        return ios_settings_pane(s, d, input_active, p);
    }

    let t = &p.c;
    if !input_active {
        let retry_id = d.id.clone();
        let rejected = s
            .preview_states
            .get(&d.id)
            .and_then(|pr| match pr.control() {
                ControlState::Rejected(reason) => Some(reason.clone()),
                _ => None,
            });
        let mut card = col()
            .w_full()
            .min_w(0.0)
            .padding(14.0)
            .gap(10.0)
            .radius(p.radius.lg)
            .fill(p.c.layer_01)
            .border(1.0, p.c.border_muted)
            .child(
                text(if rejected.is_some() {
                    "Device in use"
                } else {
                    "Connecting to device…"
                })
                .font(p.ty.ui_medium)
                .color(t.text_base),
            )
            .child(
                text(rejected.unwrap_or_else(|| {
                    "Android developer settings will load automatically once the live session connects."
                        .to_string()
                }))
                .font(p.ty.text_xsmall)
                .color(t.text_muted)
                .wrap(),
            );
        if s.preview_states
            .get(&d.id)
            .is_some_and(|pr| matches!(pr.control(), ControlState::Rejected(_)))
        {
            card = card.child(
                Button::new(ButtonKind::Primary, "Retry", ButtonStyle::COMPACT)
                    .icon(&icons::REFRESH, 15.0)
                    .build(p)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.apply_control(&retry_id, true);
                        tx.instant();
                    }),
            );
        }
        return card;
    }

    let Some(_control) = s.controls.get(&d.id) else {
        return el();
    };
    let dev = s
        .preview_states
        .get(&d.id)
        .map(|preview| preview.state.dev.clone())
        .unwrap_or_default();

    let reset_id = d.id.clone();

    let mut section = col().w_full().grow(1.0).min_w(0.0).min_h(0.0).gap(10.0);

    let items = dev_items(d.platform, "");
    let rows_id = d.id.clone();
    let rows = col()
        .key(format!("dev-rows-{}", d.id))
        .w_full()
        .min_w(0.0)
        .role("group")
        .label("Developer settings")
        .focus_group()
        .growth(GrowthSpec::default())
        .virtual_rows(
            items.len(),
            DEV_ROW_HEIGHT,
            {
                let items = items.clone();
                move |_: &State, i| match items[i] {
                    DevItem::Group(group) => format!("dev-group-{}", group.label()).into(),
                    DevItem::Entry(entry) => entry.key.into(),
                }
            },
            {
                let items = items.clone();
                move |s: &State, i| match items[i] {
                    DevItem::Group(group) => dev_group_row(group, p),
                    DevItem::Entry(entry) => dev_row(s, &rows_id, entry, p),
                }
            },
        );

    section = section.child(
        col()
            .key(format!("dev-list-{}", d.id))
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .scroll_edge_fade(14.0)
            .child(rows),
    );

    if dev.ok == Some(false)
        && let Some(message) = &dev.message
    {
        let color = p.c.danger.fg;
        section = section.child(
            row()
                .key(format!("dev-feedback-{}", d.id))
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .items_center()
                .gap(8.0)
                .radius(p.radius.md)
                .fill(p.c.danger.bg)
                .child(dot(color, 5.0))
                .child(
                    text(message.clone())
                        .font(p.ty.mono)
                        .color(color)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap()
                        .max_lines(2)
                        .live_region(rune::LiveRegion::Polite),
                ),
        );
    }

    section = section.child(
        row()
            .key(format!("dev-footer-{}", d.id))
            .w_full()
            .min_w(0.0)
            .pt(8.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.c.border_muted)
            .child(
                Button::new(
                    ButtonKind::Secondary,
                    "Reset to Defaults",
                    ButtonStyle::COMPACT,
                )
                .icon(&icons::REFRESH, 14.0)
                .build(p)
                .key(format!("dev-reset-{}", d.id))
                .w_full()
                .label("Reset developer settings to defaults")
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.reset_dev(&reset_id);
                    tx.instant();
                }),
            ),
    );
    section
}

/// Clean iOS-native settings pane: Android-only ADB tweaks are hidden,
/// surfacing stream controls.
fn ios_settings_pane(s: &State, d: &DeviceInfo, input_active: bool, p: Palette) -> El {
    let t = &p.c;
    let preview = s.preview_states.get(&d.id);
    let keyframe_id = d.id.clone();
    let stream_card = col()
        .w_full()
        .min_w(0.0)
        .padding(4.)
        .gap(10.)
        .child(text("Stream").font(p.ty.ui_medium).color(t.text_base))
        .child(
            row()
                .w_full()
                .items_center()
                .child(text("Video").font(p.ty.ui_medium).color(t.text_base))
                .child(spacer())
                .child(
                    text(signal_label(preview))
                        .font(p.ty.mono)
                        .color(t.text_muted)
                        .truncate(),
                ),
        )
        .child(el().w_full().h(1.0).fill(p.c.border_muted))
        .child(
            row()
                .w_full()
                .items_center()
                .child(
                    text("Refresh keyframe")
                        .font(p.ty.ui_medium)
                        .color(t.text_base),
                )
                .child(spacer())
                .child(
                    Button::new(ButtonKind::Secondary, "Sync", ButtonStyle::COMPACT)
                        .icon(&icons::REFRESH, 15.0)
                        .disabled(!input_active)
                        .build(p)
                        .key(format!("ios-keyframe-{}", d.id))
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.previews.send_input(&keyframe_id, Frame::KeyframeReq);
                            tx.instant();
                        }),
                ),
        );

    stream_card
}

#[derive(Clone, Copy)]
enum DevItem {
    Group(DevSettingGroup),
    Entry(&'static DevSettingEntry),
}

fn dev_items(platform: Platform, query: &str) -> Vec<DevItem> {
    let query = query.to_lowercase();
    let mut items = Vec::new();
    let mut last_group = None;
    for entry in dev_settings::catalog_for(platform).filter(|entry| {
        query.is_empty()
            || entry.label.to_lowercase().contains(&query)
            || entry.key.contains(&query)
    }) {
        if last_group != Some(entry.group) {
            items.push(DevItem::Group(entry.group));
            last_group = Some(entry.group);
        }
        items.push(DevItem::Entry(entry));
    }
    items
}

fn dev_group_row(group: DevSettingGroup, p: Palette) -> El {
    row()
        .w_full()
        .h(DEV_ROW_HEIGHT)
        .pt(6.0)
        .px(4.0)
        .items_center()
        .child(
            text(group.label().to_uppercase())
                .font(p.ty.text_xsmall)
                .color(p.c.text_muted),
        )
}

fn is_boolean_setting(entry: &DevSettingEntry) -> bool {
    entry.choices.len() == 2 && entry.choices[0].value == "0" && entry.choices[1].value == "1"
}

fn dev_row(s: &State, id: &str, entry: &DevSettingEntry, p: Palette) -> El {
    let pending = s
        .controls
        .get(id)
        .and_then(|control| control.dev.pending())
        .and_then(|pending| pending.get(entry.key))
        .cloned();
    let raw = s
        .preview_states
        .get(id)
        .and_then(|preview| preview.state.dev.values.get(entry.key))
        .cloned();

    let mut row_el = row()
        .w_full()
        .min_w(0.0)
        .h(DEV_ROW_HEIGHT)
        .px(8.0)
        .items_center()
        .gap(8.0)
        .radius(p.radius.md)
        .hover(p.c.hover)
        .hover_motion(p.motion.control, p.motion.control)
        .help(entry.help)
        .child(
            text(entry.label)
                .font(p.ty.ui)
                .color(p.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );

    let value_label = |value: &str| display_label(&single_line(entry.value_label(value)));

    if entry.writable() {
        let key = entry.key.to_string();
        let id = id.to_string();
        if is_boolean_setting(entry) {
            let effective = pending
                .as_deref()
                .or_else(|| raw.as_ref().and_then(|v| v.as_deref()));
            let is_on = effective == Some("1");
            let a11y = format!("{}: {}", entry.label, if is_on { "On" } else { "Off" });
            row_el = row_el
                .focusable(true)
                .role("switch")
                .checked(is_on)
                .label(a11y)
                .press_on_return()
                .focus_ring(1.5, 1.0, p.c.border_focus)
                .hover(p.c.hover)
                .press(p.c.pressed)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.cycle_dev(&id, &key);
                    tx.instant();
                })
                .child(toggle_switch(is_on, false, p));
        } else {
            let label = match (&pending, &raw) {
                (Some(new), Some(Some(old))) => {
                    format!("{} → {}", value_label(old), value_label(new))
                }
                (Some(new), _) => value_label(new),
                (None, None) => "…".to_string(),
                (None, Some(None)) => "—".to_string(),
                (None, Some(Some(value))) => value_label(value),
            };
            let a11y = format!("{}: {label}", entry.label);
            let outlined = pending.is_some();
            row_el = row_el
                .focusable(true)
                .role("button")
                .label(a11y)
                .press_on_return()
                .focus_ring(1.5, 1.0, p.c.border_focus)
                .hover(p.c.hover)
                .press(p.c.pressed)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.cycle_dev(&id, &key);
                    tx.instant();
                })
                .child(
                    el().h(28.0)
                        .min_w(72.0)
                        .max_w(118.0)
                        .px(10.0)
                        .radius(p.radius.md)
                        .fill(if outlined {
                            p.c.info.bg
                        } else {
                            p.c.bg_button_neutral
                        })
                        .border(
                            1.0,
                            if outlined {
                                p.c.info.border
                            } else {
                                p.c.border_muted
                            },
                        )
                        .center()
                        .child(
                            text(label.clone())
                                .font(p.ty.text_xsmall)
                                .color(if outlined {
                                    p.c.text_accent
                                } else {
                                    p.c.text_base
                                })
                                .truncate()
                                .help_when_truncated(label),
                        ),
                );
        }
    } else {
        let shown = match &raw {
            None => "…".to_string(),
            Some(None) => "—".to_string(),
            Some(Some(value)) => value_label(value),
        };
        row_el = row_el.child(
            text(shown.clone())
                .font(p.ty.mono)
                .color(p.c.text_muted)
                .max_w(112.0)
                .truncate()
                .help_when_truncated(shown),
        );
    }
    row_el
}

fn single_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn display_label(label: &str) -> String {
    let mut chars = label.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
