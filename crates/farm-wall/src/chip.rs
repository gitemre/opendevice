//! Small non-interactive status capsules and live indicator dots.

use super::*;

/// Semantic tone for a compact status badge.
#[derive(Clone, Copy)]
pub(super) enum ChipKind {
    Neutral,
    Success,
    Warning,
}

/// Compact pill resolved from a semantic tone.
pub(super) fn tone_chip(kind: ChipKind, label: impl Into<String>, p: Palette) -> El {
    let (fg, bg) = match kind {
        ChipKind::Neutral => (p.t.text_secondary, p.t.control_track),
        ChipKind::Success => (
            p.accent(4),
            p.accent(4).alpha(if p.dark { 0.14 } else { 0.12 }),
        ),
        ChipKind::Warning => (
            p.accent(3),
            p.accent(3).alpha(if p.dark { 0.14 } else { 0.12 }),
        ),
    };
    chip(label, fg, bg)
}

pub(super) fn chip(label: impl Into<String>, fg: Color, bg: Color) -> El {
    el().h(22.0)
        .px(8.0)
        .radius(11.0)
        .continuous_corners()
        .fill(bg)
        .center()
        .max_w_full()
        .shrink()
        .child(text(label.into()).font(CAPTION).color(fg).truncate())
}

pub(super) fn dot(c: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(c)
}

/// Crisp status pill with a subtle live indicator dot.
pub(super) fn status_pill(label: &str, color: Color, bg: Color, ink: Color) -> El {
    row()
        .items_center()
        .gap(5.0)
        .h(22.0)
        .px(8.0)
        .radius(11.0)
        .continuous_corners()
        .fill(bg)
        .child(dot(color, 6.0))
        .child(text(label).font(CAPTION).color(ink))
}
