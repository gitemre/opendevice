//! OpenCode controls with the wall's existing hit targets and keyboard bindings.

use super::*;
use rune_kit_core::{ButtonSkin, ButtonVariant, State as KitState, Switch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ButtonKind {
    Primary,
    Secondary,
    Ghost,
    Danger,
    Keycap,
}

pub(super) fn button_look(kind: ButtonKind, selected: bool, p: Palette) -> ButtonSkin {
    let variant = match kind {
        ButtonKind::Primary => ButtonVariant::Contrast,
        ButtonKind::Secondary => ButtonVariant::Neutral,
        ButtonKind::Ghost => ButtonVariant::GhostMuted,
        ButtonKind::Danger => ButtonVariant::Danger,
        ButtonKind::Keycap => ButtonVariant::Ghost,
    };
    let skin = ButtonSkin::for_variant(p, variant);
    if selected && !matches!(kind, ButtonKind::Primary | ButtonKind::Danger) {
        skin.fill(p.c.layer_03)
            .ink(p.c.text_base)
            .icon(p.c.icon_base)
            .ring(Some((1.0, p.c.border_base)))
            .shadows(Vec::new())
    } else {
        skin
    }
}

/// Geometry presets for [`Button`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ButtonStyle {
    height: f32,
    pad_x: f32,
}

impl ButtonStyle {
    /// Standard toolbar & inspector action.
    pub(super) const COMPACT: Self = Self {
        height: 32.0,
        pad_x: 12.0,
    };
    /// Primary form / modal action.
    pub(super) const REGULAR: Self = Self {
        height: 36.0,
        pad_x: 16.0,
    };
    /// Hardware dock button inside the floating dock under the phone.
    pub(super) const KEYCAP: Self = Self {
        height: 36.0,
        pad_x: 12.0,
    };
    /// Square icon-only toolbar action (`34 × 34` hit target).
    pub(super) const ICON: Self = Self {
        height: 34.0,
        pad_x: 9.0,
    };
}

/// Adapts the kit skin to device controls with optional activity dots.
pub(super) struct Button {
    kind: ButtonKind,
    label: String,
    style: ButtonStyle,
    icon: Option<(&'static Icon, f32)>,
    dot_color: Option<Color>,
    disabled: bool,
    selected: bool,
}

impl Button {
    pub(super) fn new(kind: ButtonKind, label: impl Into<String>, style: ButtonStyle) -> Self {
        Self {
            kind,
            label: label.into(),
            style,
            icon: None,
            dot_color: None,
            disabled: false,
            selected: false,
        }
    }

    pub(super) fn icon(mut self, icon: &'static Icon, size: f32) -> Self {
        self.icon = Some((icon, size));
        self
    }

    pub(super) fn leading_dot(mut self, color: Color) -> Self {
        self.dot_color = Some(color);
        self
    }

    pub(super) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(super) fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub(super) fn build(self, p: Palette) -> El {
        let look = button_look(self.kind, self.selected, p);
        let mut button = el()
            .role("button")
            .h(self.style.height)
            .px(self.style.pad_x)
            .radius(p.radius.md)
            .center();
        if self.label.is_empty() {
            button = button.min_w(self.style.height);
        }
        if self.disabled {
            button = look
                .paint(p, button, KitState::Disabled, false)
                .disabled(true)
                .layer_opacity(look.disabled_opacity);
        } else {
            button = look
                .paint(p, button, KitState::Rest, true)
                .press_on_return()
                .press_motion(p.motion.control, p.motion.control);
        }
        let mut content = row().items_center().gap(6.0).min_w(0.0);
        if let Some(color) = self.dot_color {
            content = content.child(dot(color, 6.0));
        }
        if let Some((glyph, size)) = self.icon {
            let ink = if self.kind == ButtonKind::Ghost && !self.selected && !self.disabled {
                look.icon.mix(p.c.icon_base, 0.55)
            } else {
                look.icon
            };
            content = content.child(icon(glyph, size).color(ink));
        }
        if !self.label.is_empty() {
            content = content.child(
                text(self.label)
                    .font(match self.kind {
                        ButtonKind::Keycap | ButtonKind::Ghost => p.ty.ui_compact,
                        _ => p.ty.ui_medium.lh(16.),
                    })
                    .color(look.ink)
                    .truncate(),
            );
        }
        button.child(content)
    }
}

/// The full row owns the switch role and input, including keyboard activation.
pub(super) fn toggle_switch(on: bool, disabled: bool, p: Palette) -> El {
    let control = el().size(40.0, 24.0).center().child(
        Switch::new(on)
            .web()
            .build(p)
            .a11y_hidden()
            .focusable(false),
    );
    if disabled {
        control.layer_opacity(0.5)
    } else {
        control
    }
}

/// Keep the custom text editors and apply the same OpenCode field chrome to all of them.
pub(super) fn input_frame(p: Palette, row: El) -> El {
    let m = p
        .metrics
        .field
        .unwrap_or_else(|| rune_kit_core::FieldMetrics::kit(p));
    p.elevate(
        row.radius(m.radius)
            .fill(p.c.bg_base)
            .hover(p.c.hover)
            .focus_within_ring(m.focus_width, m.focus_offset, p.c.border_focus),
        p.elevation.input(),
    )
}
