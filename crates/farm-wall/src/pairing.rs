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
        self.code
            .expose_secret(|code| RelayTarget::from_fields(relay, &self.device_id.text, code))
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
        .child(text(label).font(p.ty.text_xsmall).color(p.c.text_muted))
        .child(input)
}

/// Centered vertical modal card for pairing a remote relay device.
pub(super) fn pairing_section(s: &State, win_h: f32, p: Palette) -> El {
    let t = &p.c;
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
        input_frame(p, row().w_full().min_w(0.0).h(36.0).px(11.0).items_center())
            .child(input.color(t.text_base).grow(1.0).min_w(0.0))
    };

    let access_code_style = tok::TextStyle::new(18.0, 600.0).mono().tracking(0.06);
    let invite_link = input_frame(p, row().w_full().min_w(0.0).h(44.0).px(12.0).items_center())
        .child(
            text_input(&s.pairing.invite_link, access_code_style)
                .key("pair-invite")
                .single_line()
                .label("9-digit access code")
                .placeholder("482 917 305", t.text_muted)
                .color(t.text_base)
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
        text_input(&s.pairing.relay_url, p.ty.ui)
            .key("pair-url")
            .single_line()
            .label("Relay URL")
            .placeholder("wss://relay.example.com:8443", t.text_muted)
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
        text_input(&s.pairing.device_id, p.ty.ui)
            .key("pair-device")
            .single_line()
            .label("Device ID")
            .placeholder("16-character device ID", t.text_muted)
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
        secret_input(&s.pairing.code, p.ty.ui)
            .key("pair-code")
            .label("Pairing code")
            .placeholder("XXXX-XXXX-XXXX-XXXX", t.text_muted)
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
                .radius(p.radius.lg)
                .fill(p.c.info.bg)
                .border(1.0, p.c.info.border)
                .center()
                .child(icon(&icons::LINK, 15.0).color(p.c.text_accent)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text("Connect Remote Device")
                        .font(p.ty.body_medium)
                        .color(t.text_base),
                )
                .child(
                    text("Enter the 9-digit one-time code from your colleague.")
                        .font(p.ty.text_xsmall)
                        .color(t.text_muted)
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
        .child(el().grow(1.0).h(1.0).fill(p.c.border_muted))
        .child(
            text("legacy 16-char agent pairing")
                .font(p.ty.text_xsmall)
                .color(t.text_muted),
        )
        .child(el().grow(1.0).h(1.0).fill(p.c.border_muted));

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
        .border_sides([1.0, 0.0, 0.0, 0.0], p.c.border_muted)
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

    let mut card = p
        .elevate(
            col()
                .w_full()
                .min_w(0.0)
                .padding(22.0)
                .gap(16.0)
                .radius(p.radius.xl)
                .fill(t.layer_01)
                .fill(p.c.layer_01)
                .border(1.0, p.c.border_base),
            &p.elevation.overlay,
        )
        .child(header)
        .child(
            fields
                .max_h((win_h - 300.0).max(160.0))
                .scroll(ScrollSpec::default()),
        );

    if let Some(err) = &s.pairing.error {
        card = card.child(
            row()
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .items_center()
                .gap(8.0)
                .radius(p.radius.md)
                .fill(p.c.danger.bg)
                .border(1.0, p.c.danger.border)
                .role("alert")
                .child(icon(&icons::ALERT, 13.0).color(p.c.danger.fg))
                .child(
                    text(err.clone())
                        .font(p.ty.text_xsmall)
                        .color(p.c.danger.fg)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap()
                        .max_lines(2),
                ),
        );
    }

    card.child(footer)
}
