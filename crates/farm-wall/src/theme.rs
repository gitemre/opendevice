//! Apple Device Hub–inspired studio palette: calm neutral charcoal in dark
//! mode and crisp macOS porcelain in light mode.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) t: tok::Theme,
    pub(super) dark: bool,
    /// Left sidebar & right inspector surface.
    pub(super) sidebar_bg: Color,
    /// Center device stage canvas.
    pub(super) stage_bg: Color,
    /// Grouped settings/inspector card surface.
    pub(super) group_card: Color,
    /// Selected row highlight inside the left device sidebar.
    pub(super) row_selected: Color,
    /// Inactive pill toggle track.
    pub(super) toggle_off: Color,
    /// Top stop for subtle vertical card/modal elevation gradients.
    pub(super) card_top: Color,
    /// Bottom stop for subtle vertical card/modal elevation gradients.
    pub(super) card_bottom: Color,
    /// Top-lit specular highlight for borders on elevated pills & modals.
    pub(super) border_top: Color,
    /// Bottom edge for specular gradient borders.
    pub(super) border_bottom: Color,
    /// Floating bottom hardware dock fill.
    pub(super) dock: Color,
    /// Subtle 1 px hairline divider between columns and grouped rows.
    pub(super) hairline: Color,
    /// Dark matte terminal background for live logs.
    pub(super) console_bg: Color,
}

impl Palette {
    pub(super) fn new(dark: bool) -> Self {
        if dark {
            Self {
                t: tok::Theme {
                    bg: Color::srgba_u8(28, 28, 30, 255),
                    card: Color::srgba_u8(44, 44, 46, 255),
                    card_border: Color::srgba_u8(255, 255, 255, 22),
                    text: Color::srgba_u8(245, 245, 247, 255),
                    text_secondary: Color::srgba_u8(152, 152, 157, 255),
                    separator: Color::srgba_u8(255, 255, 255, 20),
                    control_track: Color::srgba_u8(255, 255, 255, 16),
                    control_off: Color::srgba_u8(255, 255, 255, 26),
                    indicator: Color::srgba_u8(120, 120, 128, 255),
                    knob: Color::WHITE,
                    hover: Color::srgba_u8(255, 255, 255, 12),
                    press: Color::srgba_u8(255, 255, 255, 20),
                    shadow: Color::BLACK.alpha(0.50),
                    shadow_soft: Color::BLACK.alpha(0.28),
                    edge: Color::BLACK.alpha(0.45),
                    knob_shadow: Color::BLACK.alpha(0.32),
                },
                dark: true,
                sidebar_bg: Color::srgba_u8(35, 35, 38, 255),
                stage_bg: Color::srgba_u8(28, 28, 30, 255),
                group_card: Color::srgba_u8(44, 44, 46, 255),
                row_selected: Color::srgba_u8(58, 58, 62, 255),
                toggle_off: Color::srgba_u8(72, 72, 74, 255),
                card_top: Color::srgba_u8(46, 46, 50, 255),
                card_bottom: Color::srgba_u8(38, 38, 42, 255),
                border_top: Color::srgba_u8(255, 255, 255, 30),
                border_bottom: Color::srgba_u8(255, 255, 255, 10),
                dock: Color::srgba_u8(42, 42, 46, 245),
                hairline: Color::srgba_u8(255, 255, 255, 18),
                console_bg: Color::srgba_u8(20, 20, 22, 255),
            }
        } else {
            Self {
                t: tok::Theme {
                    bg: Color::srgba_u8(236, 238, 242, 255),
                    card: Color::srgba_u8(255, 255, 255, 255),
                    card_border: Color::srgba_u8(15, 23, 42, 22),
                    text: Color::srgba_u8(28, 28, 30, 255),
                    text_secondary: Color::srgba_u8(110, 110, 115, 255),
                    separator: Color::srgba_u8(15, 23, 42, 20),
                    control_track: Color::srgba_u8(15, 23, 42, 12),
                    control_off: Color::srgba_u8(15, 23, 42, 22),
                    indicator: Color::srgba_u8(142, 142, 147, 255),
                    knob: Color::WHITE,
                    hover: Color::srgba_u8(15, 23, 42, 10),
                    press: Color::srgba_u8(15, 23, 42, 18),
                    shadow: Color::srgba_u8(15, 23, 42, 34),
                    shadow_soft: Color::srgba_u8(15, 23, 42, 16),
                    edge: Color::srgba_u8(15, 23, 42, 28),
                    knob_shadow: Color::srgba_u8(15, 23, 42, 24),
                },
                dark: false,
                sidebar_bg: Color::srgba_u8(245, 246, 248, 255),
                stage_bg: Color::srgba_u8(234, 236, 240, 255),
                group_card: Color::srgba_u8(255, 255, 255, 255),
                row_selected: Color::srgba_u8(224, 228, 236, 255),
                toggle_off: Color::srgba_u8(199, 199, 204, 255),
                card_top: Color::srgba_u8(255, 255, 255, 255),
                card_bottom: Color::srgba_u8(248, 249, 251, 255),
                border_top: Color::srgba_u8(15, 23, 42, 22),
                border_bottom: Color::srgba_u8(15, 23, 42, 32),
                dock: Color::srgba_u8(255, 255, 255, 246),
                hairline: Color::srgba_u8(15, 23, 42, 18),
                console_bg: Color::srgba_u8(24, 24, 27, 255),
            }
        }
    }

    /// Semantic accents: 0 Apple blue, 2 red, 3 amber, 4 green, 5 slate.
    pub(super) fn accent(&self, i: usize) -> Color {
        match (self.dark, i) {
            (true, 0) => Color::srgba_u8(10, 132, 255, 255),
            (false, 0) => Color::srgba_u8(0, 122, 255, 255),
            (true, 2) => Color::srgba_u8(255, 69, 58, 255),
            (false, 2) => Color::srgba_u8(255, 59, 48, 255),
            (true, 3) => Color::srgba_u8(255, 159, 10, 255),
            (false, 3) => Color::srgba_u8(245, 158, 11, 255),
            (true, 4) => Color::srgba_u8(48, 209, 88, 255),
            (false, 4) => Color::srgba_u8(40, 205, 65, 255),
            (true, 5) => Color::srgba_u8(142, 142, 147, 255),
            (false, 5) => Color::srgba_u8(142, 142, 147, 255),
            _ => tok::accent(i, self.dark),
        }
    }

    /// Text drawn on a full accent fill: chosen from the fill's own
    /// luminance, so a bright accent gets dark ink in either appearance.
    pub(super) fn on_accent(&self, fill: Color) -> Color {
        if luminance(fill) > 0.45 {
            Color::BLACK.alpha(0.88)
        } else {
            Color::WHITE
        }
    }
}
