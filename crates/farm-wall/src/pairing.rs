//! The vertical Remote Pairing dialog: full-width fields, masked one-time code,
//! inline status feedback and Connect / Cancel actions.

use super::*;

pub(crate) struct PairingForm {
    /// Optional single-paste `ldf://pair?...` invite link.
    pub(crate) invite_link: TextEdit,
    pub(crate) relay_url: TextEdit,
    pub(crate) device_id: TextEdit,
    pub(crate) code: SecretInput,
    /// Whether the Custom Relay / Legacy 16-char pairing fields are expanded.
    pub(crate) show_advanced: bool,
    /// The last validation/limit error, shown inside the dialog.
    pub(crate) error: Option<String>,
    /// Device id of the session this code was submitted for.
    pub(crate) pending: Option<String>,
    /// Whether fields were restored from the previous session.
    pub(crate) prefilled: bool,
}

impl Default for PairingForm {
    fn default() -> Self {
        Self {
            invite_link: TextEdit::default(),
            relay_url: TextEdit::default(),
            device_id: TextEdit::default(),
            code: SecretInput::empty(),
            show_advanced: false,
            error: None,
            pending: None,
            prefilled: false,
        }
    }
}

impl PairingForm {
    pub(crate) fn with_relay_url(url: String) -> Self {
        Self {
            relay_url: TextEdit::new(url),
            ..Self::default()
        }
    }

    pub(crate) fn parse_target(&self) -> Result<RelayTarget, String> {
        let relay = if self.show_advanced {
            self.relay_url.text.as_str()
        } else {
            ""
        };
        let quick = self.invite_link.text.trim();
        if !quick.is_empty() {
            if quick.starts_with(device_farm_protocol::wan::INVITE_LINK_PREFIX)
                || quick.starts_with("LDF://pair?")
                || quick.starts_with("od://p2p/")
                || quick.starts_with("OD://p2p/")
            {
                return RelayTarget::from_invite_link(quick);
            }
            return RelayTarget::from_short_code(relay, quick);
        }
        self.code.expose_secret(|code| {
            RelayTarget::from_fields(relay, &self.device_id.text, code)
        })
    }

    pub(crate) fn clear_code(&mut self) {
        self.invite_link.clear();
        self.code.clear_and_hide();
    }
}

fn field(label: &str, input: El, p: Palette) -> El {
    col()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(text(label).font(CAPTION).color(p.t.text_secondary))
        .child(input)
}

/// Centered vertical modal card for pairing a remote relay device.
pub(super) fn pairing_section(s: &State, p: Palette) -> El {
    let t = p.t;
    let full = !can_add_relay(s.relays.len());
    let parsed = s.pairing.parse_target();
    let duplicate = parsed
        .as_ref()
        .ok()
        .filter(|target| s.relays.contains_key(&target.device_id))
        .map(|target| target.device_id.clone());
    let can_connect = !full && parsed.is_ok() && duplicate.is_none();

    let has_quick = !s.pairing.invite_link.text.trim().is_empty();
    let (gate_label, gate_kind) = if full {
        (format!("Wall full ({MAX_PREVIEWS} max)"), ChipKind::Warning)
    } else if duplicate.is_some() {
        ("Already connected".to_string(), ChipKind::Warning)
    } else if !has_quick && s.pairing.code.is_empty() {
        ("Enter 9-digit code".to_string(), ChipKind::Neutral)
    } else if parsed.is_err() {
        ("Check code or relay".to_string(), ChipKind::Warning)
    } else {
        ("Ready to connect".to_string(), ChipKind::Success)
    };

    let mut gate = tone_chip(gate_kind, gate_label, p);
    if let Err(reason) = &parsed
        && !full
        && duplicate.is_none()
    {
        gate = gate.help(reason.clone());
    }

    let input_style = |input: El| {
        row()
            .w_full()
            .min_w(0.0)
            .h(36.0)
            .px(11.0)
            .items_center()
            .radius(9.0)
            .continuous_corners()
            .fill(t.control_track)
            .border(1.0, t.separator)
            .hover_border(t.text_secondary.alpha(0.5))
            .focus_within_ring(1.5, 1.0, p.accent(0))
            .child(input.color(t.text).grow(1.0).min_w(0.0))
    };

    let access_code_style = tok::TextStyle::new(18.0, 600.0).mono().tracking(0.06);
    let invite_link = row()
        .w_full()
        .min_w(0.0)
        .h(44.0)
        .px(12.0)
        .items_center()
        .radius(10.0)
        .continuous_corners()
        .fill(t.control_track)
        .border(1.0, t.separator)
        .hover_border(t.text_secondary.alpha(0.5))
        .focus_within_ring(1.5, 1.0, p.accent(0))
        .child(
            text_input(&s.pairing.invite_link, access_code_style)
                .key("pair-invite")
                .single_line()
                .label("9-digit access code")
                .placeholder("482 917 305", t.text_secondary)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .max_len(512)
                .on_edit(|s: &mut State| {
                    s.pairing.error = None;
                    s.pairing.pending = None;
                    &mut s.pairing.invite_link
                })
                .on_submit(|s: &mut State, tx: &mut Tx| {
                    if s.pairing_ready() {
                        s.connect_relay(tx);
                    }
                }),
        );

    let relay_url = input_style(
        text_input(&s.pairing.relay_url, FIELD_TEXT)
            .key("pair-url")
            .single_line()
            .label("Relay URL")
            .placeholder("wss://relay.example.com:8443", t.text_secondary)
            .w_full()
            .min_w(0.0)
            .max_len(256)
            .on_edit(|s: &mut State| {
                s.pairing.pending = None;
                s.pairing.prefilled = false;
                &mut s.pairing.relay_url
            })
            .on_submit(|s: &mut State, tx: &mut Tx| {
                if s.pairing_ready() {
                    s.connect_relay(tx);
                }
            }),
    );

    let device_id = input_style(
        text_input(&s.pairing.device_id, FIELD_TEXT)
            .key("pair-device")
            .single_line()
            .label("Device ID")
            .placeholder("16-character device ID", t.text_secondary)
            .w_full()
            .min_w(0.0)
            .max_len(32)
            .on_edit(|s: &mut State| {
                s.pairing.pending = None;
                s.pairing.prefilled = false;
                &mut s.pairing.device_id
            })
            .on_submit(|s: &mut State, tx: &mut Tx| {
                if s.pairing_ready() {
                    s.connect_relay(tx);
                }
            }),
    );

    let code_input = input_style(
        secret_input(&s.pairing.code, FIELD_TEXT)
            .key("pair-code")
            .label("Pairing code")
            .placeholder("XXXX-XXXX-XXXX-XXXX", t.text_secondary)
            .grow(1.0)
            .min_w(0.0)
            .max_len(32)
            .on_secret_edit(|s: &mut State| {
                s.pairing.pending = None;
                s.pairing.prefilled = false;
                &mut s.pairing.code
            })
            .on_submit(|s: &mut State, tx: &mut Tx| {
                if s.pairing_ready() {
                    s.connect_relay(tx);
                }
            }),
    );

    let code_row = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(6.0)
        .child(code_input.grow(1.0))
        .child(
            Button::new(ButtonKind::Secondary, "", ButtonStyle::ICON)
                .icon(&icons::EYE, 16.0)
                .build(p)
                .h(36.0)
                .w(36.0)
                .label("Show or hide the pairing code")
                .help("Show or hide code")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.pairing.code.toggle_visibility();
                    tx.instant();
                }),
        )
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::CLOSE, 13.0)
                .build(p)
                .h(34.0)
                .w(34.0)
                .label("Clear the pairing code")
                .help("Clear code")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.pairing.code.clear_and_hide();
                    s.pairing.error = None;
                    s.pairing.pending = None;
                    s.pairing.prefilled = false;
                    tx.instant();
                }),
        );

    let header = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(12.0)
        .child(
            el().size(34.0, 34.0)
                .radius(10.0)
                .continuous_corners()
                .fill(p.accent(0).alpha(if p.dark { 0.16 } else { 0.10 }))
                .border(1.0, p.accent(0).alpha(0.30))
                .center()
                .child(icon(&icons::LINK, 15.0).color(p.accent(0))),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text("Connect Remote Device").font(TITLE_LG).color(t.text))
                .child(
                    text("Enter the 9-digit one-time code from your colleague.")
                        .font(CAPTION)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::CLOSE, 14.0)
                .build(p)
                .label("Close pairing dialog")
                .help("Close (Esc)")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.pairing_open = false;
                    tx.focus("pair-open", true);
                    tx.instant();
                }),
        );

    let divider = row()
        .w_full()
        .items_center()
        .gap(10.0)
        .py(2.0)
        .child(el().grow(1.0).h(1.0).fill(p.hairline))
        .child(
            text("legacy 16-char agent pairing")
                .font(CAPTION)
                .color(t.text_secondary),
        )
        .child(el().grow(1.0).h(1.0).fill(p.hairline));

    let adv_label = if s.pairing.show_advanced {
        "▾ Custom Relay / Legacy Code"
    } else {
        "▸ Custom Relay / Legacy Code"
    };
    let adv_toggle = Button::new(ButtonKind::Ghost, adv_label, ButtonStyle::COMPACT)
        .build(p)
        .key("pair-advanced-toggle")
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.pairing.show_advanced = !s.pairing.show_advanced;
            tx.instant();
        });

    let mut fields = col()
        .w_full()
        .min_w(0.0)
        .gap(12.0)
        .child(field("9-Digit Access Code", invite_link, p))
        .child(row().w_full().items_center().child(adv_toggle));
    if s.pairing.show_advanced {
        fields = fields
            .child(field("Relay URL", relay_url, p))
            .child(divider)
            .child(field("Device ID (optional)", device_id, p))
            .child(field("16-Char Code (optional)", code_row, p));
    }

    let footer = row()
        .w_full()
        .min_w(0.0)
        .pt(12.0)
        .items_center()
        .gap(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.hairline)
        .child(gate)
        .child(spacer())
        .child(
            Button::new(ButtonKind::Ghost, "Cancel", ButtonStyle::REGULAR)
                .build(p)
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.pairing_open = false;
                    tx.focus("pair-open", true);
                    tx.instant();
                }),
        )
        .child(
            Button::new(ButtonKind::Primary, "Connect", ButtonStyle::REGULAR)
                .disabled(!can_connect)
                .build(p)
                .key("pair-connect")
                .on_press(|s: &mut State, tx: &mut Tx| s.connect_relay(tx)),
        );

    let mut card = col()
        .w_full()
        .min_w(0.0)
        .padding(22.0)
        .gap(16.0)
        .radius(18.0)
        .continuous_corners()
        .fill(t.card)
        .gradient(p.card_top, p.card_bottom)
        .border_gradient(1.0, p.border_top, p.border_bottom)
        .shadow(16.0, 48.0, t.shadow)
        .child(header)
        .child(fields);

    if let Some(err) = &s.pairing.error {
        card = card.child(
            row()
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .items_center()
                .gap(8.0)
                .radius(8.0)
                .continuous_corners()
                .fill(p.accent(2).alpha(if p.dark { 0.14 } else { 0.08 }))
                .border(1.0, p.accent(2).alpha(0.30))
                .role("alert")
                .child(icon(&icons::ALERT, 13.0).color(p.accent(2)))
                .child(
                    text(err.clone())
                        .font(CAPTION)
                        .color(p.accent(2))
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap()
                        .max_lines(2),
                ),
        );
    }

    card.child(footer)
}
