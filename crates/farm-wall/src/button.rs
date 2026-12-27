//! The wall's unified button system: visual hierarchy, continuous squircle
//! corners, subtle top-lit borders and spring feedback.

use super::*;

/// WCAG relative luminance of an sRGB colour (alpha ignored).
pub(super) fn luminance(c: Color) -> f32 {
    fn linear(v: f32) -> f32 {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

/// Visual weight of a studio action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ButtonKind {
    /// Primary call to action (Connect, Send, Apply): vivid accent fill.
    Primary,
    /// Standard toolbar / panel action: elevated neutral pill with crisp edge.
    Secondary,
    /// Quiet icon or inline toggle: transparent at rest, reveals fill on hover.
    Ghost,
    /// Destructive action (Disconnect, Retry): quiet surface with danger ink.
    Danger,
    /// Hardware dock key button: tactile cap with icon & subtle shadow.
    Keycap,
}

/// Resolved colours for one [`ButtonKind`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ButtonLook {
    pub(super) fill: Color,
    pub(super) border: Color,
    pub(super) ink: Color,
    pub(super) hover: Color,
    pub(super) press: Color,
    pub(super) disabled_opacity: f32,
}

/// Resolves a button kind against the active studio palette.
pub(super) fn button_look(kind: ButtonKind, selected: bool, p: Palette) -> ButtonLook {
    let t = p.t;
    let accent = p.accent(0);
    let danger = p.accent(2);
    let look = match kind {
        ButtonKind::Primary => ButtonLook {
            fill: accent,
            border: Color::WHITE.alpha(if p.dark { 0.16 } else { 0.22 }),
            ink: p.on_accent(accent),
            hover: Color::WHITE.alpha(0.10),
            press: Color::BLACK.alpha(0.14),
            disabled_opacity: 0.42,
        },
        ButtonKind::Secondary => ButtonLook {
            fill: t.control_track,
            border: t.separator,
            ink: t.text,
            hover: t.hover,
            press: t.press,
            disabled_opacity: 0.45,
        },
        ButtonKind::Ghost => ButtonLook {
            fill: Color::TRANSPARENT,
            border: Color::TRANSPARENT,
            ink: t.text_secondary,
            hover: t.control_track,
            press: t.press,
            disabled_opacity: 0.45,
        },
        ButtonKind::Danger => ButtonLook {
            fill: t.control_track,
            border: danger.alpha(0.28),
            ink: danger,
            hover: danger.alpha(0.14),
            press: danger.alpha(0.22),
            disabled_opacity: 0.45,
        },
        ButtonKind::Keycap => ButtonLook {
            fill: t.text.alpha(if p.dark { 0.045 } else { 0.035 }),
            border: Color::TRANSPARENT,
            ink: t.text_secondary,
            hover: t.control_off,
            press: t.press,
            disabled_opacity: 0.35,
        },
    };
    if selected && !matches!(kind, ButtonKind::Primary) {
        if kind == ButtonKind::Keycap {
            ButtonLook {
                fill: t.control_off,
                ink: t.text,
                ..look
            }
        } else {
            ButtonLook {
                fill: accent.alpha(if p.dark { 0.18 } else { 0.12 }),
                border: accent.alpha(if p.dark { 0.48 } else { 0.40 }),
                ink: t.text,
                hover: accent.alpha(0.24),
                press: accent.alpha(0.30),
                ..look
            }
        }
    } else {
        look
    }
}

/// Geometry and typography presets for [`Button`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ButtonStyle {
    height: f32,
    pad_x: f32,
    radius: f32,
    font: tok::TextStyle,
}

impl ButtonStyle {
    /// Standard toolbar & inspector action.
    pub(super) const COMPACT: Self = Self {
        height: 32.0,
        pad_x: 12.0,
        radius: 8.5,
        font: ACTION_COMPACT,
    };
    /// Primary form / modal action.
    pub(super) const REGULAR: Self = Self {
        height: 36.0,
        pad_x: 16.0,
        radius: 9.0,
        font: ACTION,
    };
    /// Hardware dock button inside the floating pill under the phone.
    pub(super) const KEYCAP: Self = Self {
        height: 36.0,
        pad_x: 12.0,
        radius: 18.0,
        font: KEYCAP,
    };
    /// Square icon-only toolbar action (`34 × 34` hit target).
    pub(super) const ICON: Self = Self {
        height: 34.0,
        pad_x: 9.0,
        radius: 8.5,
        font: ACTION_COMPACT,
    };
}

/// Studio button builder over Rune's hover/press/focus/spring primitives.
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
        let mut look = button_look(self.kind, self.selected, p);
        if self.disabled && matches!(self.kind, ButtonKind::Primary | ButtonKind::Ghost) {
            look.fill = if self.kind == ButtonKind::Ghost {
                Color::TRANSPARENT
            } else {
                p.t.control_track
            };
            look.border = if self.kind == ButtonKind::Ghost {
                Color::TRANSPARENT
            } else {
                p.t.separator
            };
            look.ink = p.t.text_secondary;
            look.disabled_opacity = 0.65;
        }
        let mut button = el()
            .role("button")
            .h(self.style.height)
            .px(self.style.pad_x)
            .radius(self.style.radius)
            .continuous_corners()
            .fill(look.fill)
            .border(1.0, look.border)
            .center();
        if self.label.is_empty() {
            button = button.min_w(self.style.height);
        }
        if self.kind == ButtonKind::Primary && !self.disabled {
            button = button.shadow(
                1.0,
                4.0,
                p.accent(0).alpha(if p.dark { 0.35 } else { 0.22 }),
            );
        }
        if self.disabled {
            button = button.disabled(true).focusable(false);
            if look.disabled_opacity < 1.0 {
                button = button.layer_opacity(look.disabled_opacity);
            }
        } else {
            button = button
                .focusable(true)
                .press_on_return()
                .focus_ring(1.5, 1.5, p.accent(0))
                .hover(look.hover)
                .press(look.press)
                .press_motion(tok::motion::INSTANT, tok::motion::SNAP)
                .press_scale(0.98);
        }
        let mut content = row().items_center().gap(6.0).min_w(0.0);
        if let Some(color) = self.dot_color {
            content = content.child(dot(color, 6.0));
        }
        if let Some((glyph, size)) = self.icon {
            content = content.child(icon(glyph, size).color(look.ink));
        }
        if !self.label.is_empty() {
            content = content.child(
                text(self.label)
                    .font(self.style.font)
                    .color(look.ink)
                    .truncate(),
            );
        }
        button.child(content)
    }
}

/// Apple-style 40×24 pill toggle switch used in LAN Sharing and OS Dev Settings.
pub(super) fn toggle_switch(on: bool, disabled: bool, p: Palette) -> El {
    let track = if on { p.accent(0) } else { p.toggle_off };
    let knob = el()
        .absolute(if on { 18.0 } else { 2.0 }, 2.0)
        .size(20.0, 20.0)
        .radius(10.0)
        .fill(Color::WHITE)
        .shadow(1.0, 2.5, p.t.knob_shadow);
    let track_el = el()
        .w(40.0)
        .h(24.0)
        .radius(12.0)
        .continuous_corners()
        .fill(track)
        .child(knob);
    if disabled {
        track_el.layer_opacity(0.45)
    } else {
        track_el
    }
}
