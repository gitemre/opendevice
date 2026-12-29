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
    let tone = match kind {
        ChipKind::Neutral => neutral_status(p),
        ChipKind::Success => p.c.success,
        ChipKind::Warning => p.c.warning,
    };
    el().h(22.0)
        .px(7.0)
        .radius(p.radius.sm)
        .fill(tone.bg)
        .center()
        .max_w_full()
        .shrink()
        .child(
            text(label.into())
                .font(p.ty.text_xsmall_medium)
                .color(badge_ink(p, tone))
                .truncate(),
        )
}

pub(super) fn dot(c: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(c)
}

pub(super) fn neutral_status(p: Palette) -> StateColors {
    StateColors {
        fg: p.c.text_muted,
        bg: p.c.layer_02,
        border: p.c.border_muted,
        icon: p.c.icon_muted,
    }
}

// The light theme's yellow foreground fades into its pale badge background at 12 pt.
// Retain the semantic background and dot, with the kit's regular text ink in light mode.
fn badge_ink(p: Palette, tone: StateColors) -> Color {
    if p.dark { tone.fg } else { p.c.text_base }
}

pub(super) fn status_pill(p: Palette, label: &str, tone: StateColors) -> El {
    row()
        .items_center()
        .gap(5.0)
        .h(22.0)
        .px(8.0)
        .radius(p.radius.sm)
        .fill(tone.bg)
        .child(dot(tone.icon, 6.0))
        .child(
            text(label)
                .font(p.ty.text_xsmall_medium)
                .color(badge_ink(p, tone)),
        )
}
