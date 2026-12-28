//! Global 1-click E2EE remote-sharing client and Apple-style Share modal.
//!
//! Talks to the local `farm-server`'s loopback-only `/api/devices/{id}/remote-share`
//! endpoints on background worker threads so the UI never blocks.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;

use super::*;

const HTTP_TIMEOUT: Duration = Duration::from_secs(25);

/// Mirrored JSON status returned by `farm-server`'s `/api/devices/{id}/remote-share`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum RemoteShareStatus {
    #[default]
    Idle,
    Connecting {
        relay_url: String,
    },
    Waiting {
        relay_url: String,
        relay_device_id: String,
        code: String,
        invite_link: String,
        scope: String,
        expires_at_ms: u64,
    },
    ConnectingPeer,
    PendingApproval {
        relay_url: String,
        relay_device_id: String,
        scope: String,
        guest_hint: String,
        verify_code: String,
        expires_at_ms: u64,
    },
    Active {
        relay_url: String,
        relay_device_id: String,
        session_id: String,
        scope: String,
        started_at_ms: u64,
        #[serde(default)]
        transport: String,
    },
    Error {
        message: String,
    },
}

impl RemoteShareStatus {
    pub(crate) fn is_live(&self) -> bool {
        matches!(
            self,
            Self::Waiting { .. }
                | Self::ConnectingPeer
                | Self::PendingApproval { .. }
                | Self::Active { .. }
        )
    }
}

/// Host-side Share Remotely modal form state.
pub(crate) struct RemoteShareForm {
    pub(crate) relay_url: TextEdit,
    pub(crate) enrollment_token: SecretInput,
    /// `true` = `control` scope (default), `false` = `view` only.
    pub(crate) allow_control: bool,
    /// Whether the self-hosted Custom Relay Server fields are expanded.
    pub(crate) show_advanced: bool,
    /// Feedback shown briefly after copying the invite link or code.
    pub(crate) copied: Option<&'static str>,
}

impl Default for RemoteShareForm {
    fn default() -> Self {
        Self {
            relay_url: TextEdit::default(),
            enrollment_token: SecretInput::empty(),
            allow_control: true,
            show_advanced: false,
            copied: None,
        }
    }
}

/// Non-blocking HTTP bridge for starting, polling, and stopping global E2EE shares.
#[derive(Clone, Default)]
pub(crate) struct RemoteShareClient {
    inner: Arc<RemoteShareInner>,
}

#[derive(Default)]
struct RemoteShareInner {
    statuses: Mutex<HashMap<String, RemoteShareStatus>>,
    dirty: Mutex<bool>,
    waker: Mutex<Option<rune::Waker>>,
}

impl RemoteShareClient {
    pub(crate) fn set_waker(&self, waker: rune::Waker) {
        *self
            .inner
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }

    pub(crate) fn take_updates(&self) -> Option<HashMap<String, RemoteShareStatus>> {
        let mut dirty = self
            .inner
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*dirty {
            return None;
        }
        *dirty = false;
        let map = self
            .inner
            .statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Some(map)
    }

    fn set_status(&self, device_id: String, status: RemoteShareStatus) {
        self.inner
            .statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(device_id, status);
        self.notify();
    }

    fn notify(&self) {
        *self
            .inner
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        if let Some(waker) = self
            .inner
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            waker();
        }
    }

    pub(crate) fn start(
        &self,
        base_url: String,
        device_id: String,
        relay_url: String,
        enrollment_token: String,
        scope: &'static str,
    ) {
        self.set_status(
            device_id.clone(),
            RemoteShareStatus::Connecting {
                relay_url: relay_url.clone(),
            },
        );
        let client = self.clone();
        std::thread::spawn(move || {
            let endpoint = format!(
                "{}/api/devices/{}/remote-share",
                base_url.trim_end_matches('/'),
                encode_path_segment(&device_id)
            );
            let body = serde_json::json!({
                "relay_url": relay_url,
                "enrollment_token": enrollment_token,
                "scope": scope,
                "ttl_secs": 300u64,
                "require_approval": true,
            })
            .to_string();
            let agent = ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT).build();
            let mut req = agent
                .post(&endpoint)
                .set("Content-Type", "application/json");
            if let Some(token) = crate::auth::bearer_token_for_url(&endpoint) {
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            let status = match req.send_string(&body) {
                Ok(resp) => parse_status_response(resp),
                Err(ureq::Error::Status(_, resp)) => parse_status_response(resp),
                Err(err) => RemoteShareStatus::Error {
                    message: format!("Local server request failed: {err}"),
                },
            };
            client.set_status(device_id, status);
        });
    }

    pub(crate) fn stop(&self, base_url: String, device_id: String) {
        self.set_status(device_id.clone(), RemoteShareStatus::Idle);
        let client = self.clone();
        std::thread::spawn(move || {
            let endpoint = format!(
                "{}/api/devices/{}/remote-share",
                base_url.trim_end_matches('/'),
                encode_path_segment(&device_id)
            );
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(5))
                .build();
            let mut req = agent.delete(&endpoint);
            if let Some(token) = crate::auth::bearer_token_for_url(&endpoint) {
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            let _ = req.call();
            client.set_status(device_id, RemoteShareStatus::Idle);
        });
    }

    pub(crate) fn decide(&self, base_url: String, device_id: String, approve: bool) {
        self.set_status(
            device_id.clone(),
            if approve {
                RemoteShareStatus::ConnectingPeer
            } else {
                RemoteShareStatus::Idle
            },
        );
        let client = self.clone();
        std::thread::spawn(move || {
            let endpoint = format!(
                "{}/api/devices/{}/remote-share/decision",
                base_url.trim_end_matches('/'),
                encode_path_segment(&device_id)
            );
            let body = serde_json::json!({ "approve": approve }).to_string();
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(5))
                .build();
            let mut req = agent
                .post(&endpoint)
                .set("Content-Type", "application/json");
            if let Some(token) = crate::auth::bearer_token_for_url(&endpoint) {
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            match req.send_string(&body) {
                Ok(_) => client.refresh(base_url, device_id),
                Err(err) => client.set_status(
                    device_id,
                    RemoteShareStatus::Error {
                        message: format!("Could not confirm the connection request. {err}"),
                    },
                ),
            }
        });
    }

    pub(crate) fn refresh(&self, base_url: String, device_id: String) {
        let before = self
            .inner
            .statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&device_id)
            .cloned();
        let client = self.clone();
        std::thread::spawn(move || {
            let endpoint = format!(
                "{}/api/devices/{}/remote-share",
                base_url.trim_end_matches('/'),
                encode_path_segment(&device_id)
            );
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(3))
                .build();
            let mut req = agent.get(&endpoint);
            if let Some(token) = crate::auth::bearer_token_for_url(&endpoint) {
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            if let Ok(resp) = req.call()
                && let Ok(text) = resp.into_string()
                && let Ok(status) = serde_json::from_str::<RemoteShareStatus>(&text)
            {
                // A poll started before Accept must never resurrect the buttons.
                let mut statuses = client
                    .inner
                    .statuses
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if statuses.get(&device_id) != before.as_ref()
                    || (matches!(before, Some(RemoteShareStatus::ConnectingPeer))
                        && matches!(status, RemoteShareStatus::PendingApproval { .. }))
                {
                    return;
                }
                statuses.insert(device_id, status);
                drop(statuses);
                client.notify();
            }
        });
    }
}

fn parse_status_response(resp: ureq::Response) -> RemoteShareStatus {
    match resp.into_string() {
        Ok(text) => serde_json::from_str::<RemoteShareStatus>(&text).unwrap_or_else(|_| {
            RemoteShareStatus::Error {
                message: if text.trim().is_empty() {
                    "Unexpected response from local server".to_string()
                } else {
                    text.trim().to_string()
                },
            }
        }),
        Err(err) => RemoteShareStatus::Error {
            message: format!("Failed to read response: {err}"),
        },
    }
}

fn encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn remaining_label(expires_at_ms: u64) -> String {
    let rem_secs = expires_at_ms.saturating_sub(now_millis()) / 1000;
    if rem_secs == 0 {
        "Expiring…".to_string()
    } else if rem_secs >= 60 {
        format!("Expires in {}m {:02}s", rem_secs / 60, rem_secs % 60)
    } else {
        format!("Expires in {rem_secs}s")
    }
}

/// Centered modal for sharing the selected local device globally via E2EE relay.
pub(super) fn share_modal(s: &State, device: &DeviceInfo, p: Palette) -> El {
    let t = p.t;
    let status = s
        .remote_share_states
        .get(&device.id)
        .cloned()
        .unwrap_or_default();
    let device_id = device.id.clone();

    let header = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(12.0)
        .child(
            el().size(36.0, 36.0)
                .radius(10.0)
                .continuous_corners()
                .fill(p.accent(0).alpha(if p.dark { 0.16 } else { 0.10 }))
                .border(1.0, p.accent(0).alpha(0.30))
                .center()
                .child(icon(&icons::GLOBE, 17.0).color(p.accent(0))),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(format!("Share {}", device.name))
                        .font(TITLE_LG)
                        .color(t.text)
                        .truncate(),
                )
                .child(
                    text("Zero-server Direct P2P · 9-digit one-time code (E2EE).")
                        .font(CAPTION)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::CLOSE, 15.0)
                .build(p)
                .label("Close share dialog")
                .help("Close (Esc)")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.share_open = false;
                    s.share_form.copied = None;
                    tx.focus("share-remote", true);
                    tx.instant();
                }),
        );

    let input_wrap = |inner: El| {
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
            .child(inner.color(t.text).grow(1.0).min_w(0.0))
    };

    let body = match &status {
        RemoteShareStatus::Idle
        | RemoteShareStatus::Connecting { .. }
        | RemoteShareStatus::Error { .. } => {
            let busy = matches!(status, RemoteShareStatus::Connecting { .. });
            let start_id = device_id.clone();

            let relay_field = col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(
                    text("Relay Server URL")
                        .font(CAPTION)
                        .color(t.text_secondary),
                )
                .child(input_wrap(
                    text_input(&s.share_form.relay_url, FIELD_TEXT)
                        .key("share-relay-url")
                        .single_line()
                        .label("Relay server URL")
                        .placeholder("wss://relay.example.com", t.text_secondary)
                        .max_len(256)
                        .on_edit(|s: &mut State| &mut s.share_form.relay_url),
                ));

            let token_row = row()
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(6.0)
                .child(
                    input_wrap(
                        secret_input(&s.share_form.enrollment_token, FIELD_TEXT)
                            .key("share-token")
                            .label("Enrollment token")
                            .placeholder("Relay enrollment token", t.text_secondary)
                            .max_len(256)
                            .on_secret_edit(|s: &mut State| &mut s.share_form.enrollment_token),
                    )
                    .grow(1.0),
                )
                .child(
                    Button::new(ButtonKind::Secondary, "", ButtonStyle::ICON)
                        .icon(&icons::EYE, 16.0)
                        .build(p)
                        .h(36.0)
                        .w(36.0)
                        .label("Show or hide enrollment token")
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            s.share_form.enrollment_token.toggle_visibility();
                            tx.instant();
                        }),
                );

            let token_field = col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(
                    text("Enrollment Token")
                        .font(CAPTION)
                        .color(t.text_secondary),
                )
                .child(token_row);

            let scope_row = col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(
                    text("Guest Permissions")
                        .font(CAPTION)
                        .color(t.text_secondary),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .child(
                            Button::new(ButtonKind::Secondary, "Control", ButtonStyle::REGULAR)
                                .selected(s.share_form.allow_control)
                                .build(p)
                                .key("share-scope-control")
                                .grow(1.0)
                                .on_press(|s: &mut State, tx: &mut Tx| {
                                    s.share_form.allow_control = true;
                                    tx.instant();
                                }),
                        )
                        .child(
                            Button::new(ButtonKind::Secondary, "View Only", ButtonStyle::REGULAR)
                                .selected(!s.share_form.allow_control)
                                .build(p)
                                .key("share-scope-view")
                                .grow(1.0)
                                .on_press(|s: &mut State, tx: &mut Tx| {
                                    s.share_form.allow_control = false;
                                    tx.instant();
                                }),
                        ),
                );

            let adv_label = if s.share_form.show_advanced {
                "▾ Custom Relay Server"
            } else {
                "▸ Custom Relay Server"
            };
            let adv_toggle = Button::new(ButtonKind::Ghost, adv_label, ButtonStyle::COMPACT)
                .build(p)
                .key("share-advanced-toggle")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.share_form.show_advanced = !s.share_form.show_advanced;
                    tx.instant();
                });

            let mut form_col = col()
                .w_full()
                .min_w(0.0)
                .gap(12.0)
                .child(scope_row)
                .child(row().w_full().items_center().child(adv_toggle));

            if s.share_form.show_advanced {
                form_col = form_col.child(relay_field).child(token_field);
            }

            if let RemoteShareStatus::Error { message } = &status {
                form_col = form_col.child(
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
                        .child(icon(&icons::ALERT, 15.0).color(p.accent(2)))
                        .child(
                            text(message.clone())
                                .font(CAPTION)
                                .color(p.accent(2))
                                .grow(1.0)
                                .min_w(0.0)
                                .wrap()
                                .max_lines(5),
                        ),
                );
            }

            let footer = row()
                .w_full()
                .min_w(0.0)
                .pt(12.0)
                .items_center()
                .gap(8.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.hairline)
                .child(tone_chip(
                    ChipKind::Neutral,
                    if busy {
                        "Publishing P2P…"
                    } else if s.share_form.show_advanced
                        && !s.share_form.relay_url.text.trim().is_empty()
                    {
                        "Custom Relay · E2EE"
                    } else {
                        "Direct P2P · E2EE"
                    },
                    p,
                ))
                .child(spacer())
                .child(
                    Button::new(ButtonKind::Ghost, "Cancel", ButtonStyle::REGULAR)
                        .build(p)
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            s.share_open = false;
                            tx.focus("share-remote", true);
                            tx.instant();
                        }),
                )
                .child(
                    Button::new(
                        ButtonKind::Primary,
                        if busy {
                            "Generating…"
                        } else {
                            "Generate 9-Digit Code"
                        },
                        ButtonStyle::REGULAR,
                    )
                    .disabled(busy)
                    .build(p)
                    .key("share-create")
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.start_remote_share(&start_id);
                        tx.instant();
                    }),
                );

            form_col.child(footer)
        }
        RemoteShareStatus::Waiting {
            code,
            scope,
            expires_at_ms,
            ..
        } => {
            let code_to_copy = code.clone();
            let stop_id = device_id.clone();
            let code_style = tok::TextStyle::new(30.0, 700.0).mono().tracking(0.08);

            let badge_row = row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(status_pill(
                    &format!("Waiting · {scope}"),
                    p.accent(0),
                    p.accent(0).alpha(if p.dark { 0.16 } else { 0.12 }),
                    t.text,
                ))
                .child(spacer())
                .child(
                    text(remaining_label(*expires_at_ms))
                        .font(MONO_CAPTION)
                        .color(t.text_secondary),
                );

            let code_card = col()
                .w_full()
                .min_w(0.0)
                .py(20.0)
                .px(16.0)
                .items_center()
                .gap(8.0)
                .radius(14.0)
                .continuous_corners()
                .fill(p.group_card)
                .border(1.0, p.hairline)
                .child(
                    text("ONE-TIME ACCESS CODE")
                        .font(CAPTION)
                        .color(t.text_secondary),
                )
                .child(text(code.clone()).font(code_style).color(t.text))
                .child(
                    text("Tell your colleague to enter these 9 digits in Connect Remote.")
                        .font(CAPTION)
                        .color(t.text_secondary)
                        .align(rune::Align::Center)
                        .wrap(),
                );

            let actions = row().w_full().gap(8.0).child(
                Button::new(
                    ButtonKind::Primary,
                    if s.share_form.copied == Some("code") {
                        "Copied Code!"
                    } else {
                        "Copy Code"
                    },
                    ButtonStyle::REGULAR,
                )
                .icon(&icons::COPY, 15.0)
                .build(p)
                .key("share-copy-code")
                .grow(1.0)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    tx.copy(code_to_copy.clone());
                    s.share_form.copied = Some("code");
                    tx.instant();
                }),
            );

            let footer = row()
                .w_full()
                .pt(12.0)
                .items_center()
                .gap(8.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.hairline)
                .child(
                    Button::new(ButtonKind::Danger, "Stop Sharing", ButtonStyle::REGULAR)
                        .icon(&icons::DISCONNECT, 15.0)
                        .build(p)
                        .key("share-stop")
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.stop_remote_share(&stop_id);
                            tx.instant();
                        }),
                )
                .child(spacer())
                .child(
                    Button::new(ButtonKind::Ghost, "Done", ButtonStyle::REGULAR)
                        .build(p)
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            s.share_open = false;
                            tx.focus("share-remote", true);
                            tx.instant();
                        }),
                );

            col()
                .w_full()
                .min_w(0.0)
                .gap(12.0)
                .child(badge_row)
                .child(code_card)
                .child(actions)
                .child(footer)
        }
        RemoteShareStatus::ConnectingPeer => {
            let stop_id = device_id.clone();
            row()
                .w_full()
                .items_center()
                .gap(10.0)
                .py(16.0)
                .key("share-connecting-peer")
                .child(
                    el().size(10.0, 10.0)
                        .radius(5.0)
                        .fill(p.accent(0))
                        .cycle(rune::Cycle {
                            period: 1.2,
                            phase: 0.0,
                            stops: &[(0.0, 0.25), (0.5, 1.0), (1.0, 0.25)],
                            still: 1.0,
                            fps: 30.0,
                        }),
                )
                .child(text("Connecting…").font(SECTION).color(t.text))
                .child(spacer())
                .child(
                    Button::new(ButtonKind::Secondary, "Cancel", ButtonStyle::REGULAR)
                        .build(p)
                        .key("share-stop")
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.stop_remote_share(&stop_id);
                            tx.instant();
                        }),
                )
        }
        RemoteShareStatus::PendingApproval {
            scope,
            guest_hint,
            verify_code,
            expires_at_ms,
            ..
        } => {
            let accept_id = device_id.clone();
            let reject_id = device_id.clone();
            let code_style = tok::TextStyle::new(26.0, 700.0).mono().tracking(0.08);
            let warn_accent = if scope == "control" {
                p.accent(3)
            } else {
                p.accent(0)
            };

            let badge_row = row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(status_pill(
                    "Incoming Connection Request",
                    warn_accent,
                    warn_accent.alpha(if p.dark { 0.18 } else { 0.12 }),
                    t.text,
                ))
                .child(spacer())
                .child(
                    text(remaining_label(*expires_at_ms))
                        .font(MONO_CAPTION)
                        .color(t.text_secondary),
                );

            let detail_card = col()
                .w_full()
                .min_w(0.0)
                .py(18.0)
                .px(16.0)
                .items_center()
                .gap(8.0)
                .radius(14.0)
                .continuous_corners()
                .fill(p.group_card)
                .border(1.0, warn_accent.alpha(0.40))
                .child(
                    text(format!("Peer: {guest_hint} · Requested scope: {scope}"))
                        .font(FIELD_TEXT)
                        .color(t.text)
                        .align(rune::Align::Center)
                        .wrap(),
                )
                .child(
                    text("VERIFICATION CODE")
                        .font(CAPTION)
                        .color(t.text_secondary),
                )
                .child(text(verify_code.clone()).font(code_style).color(t.text))
                .child(
                    text("Only accept if you intentionally shared your 9-digit code with this colleague.")
                        .font(CAPTION)
                        .color(t.text_secondary)
                        .align(rune::Align::Center)
                        .wrap(),
                );

            let actions = row()
                .w_full()
                .pt(8.0)
                .items_center()
                .gap(10.0)
                .child(
                    Button::new(ButtonKind::Danger, "Reject", ButtonStyle::REGULAR)
                        .icon(&icons::CLOSE, 15.0)
                        .build(p)
                        .key("share-reject")
                        .grow(1.0)
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.decide_remote_share(&reject_id, false);
                            s.share_open = false;
                            tx.instant();
                        }),
                )
                .child(
                    Button::new(
                        ButtonKind::Primary,
                        "Accept Connection",
                        ButtonStyle::REGULAR,
                    )
                    .icon(&icons::CHECK, 15.0)
                    .build(p)
                    .key("share-accept")
                    .grow(1.0)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.decide_remote_share(&accept_id, true);
                        tx.instant();
                    }),
                );

            col()
                .w_full()
                .min_w(0.0)
                .gap(12.0)
                .child(badge_row)
                .child(detail_card)
                .child(actions)
        }
        RemoteShareStatus::Active {
            relay_url,
            scope,
            transport,
            ..
        } => {
            let stop_id = device_id.clone();
            let is_p2p = transport == "p2p";
            let status_label = if is_p2p {
                format!("Direct P2P · {scope}")
            } else {
                format!("Guest Live · {scope}")
            };
            let transport_detail = if is_p2p {
                "Direct QUIC (TLS 1.3 pinned) — zero relay hop".to_string()
            } else {
                format!("Relay · {relay_url}")
            };
            col()
                .w_full()
                .min_w(0.0)
                .gap(12.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(8.0)
                        .child(status_pill(
                            &status_label,
                            p.accent(4),
                            p.accent(4).alpha(if p.dark { 0.16 } else { 0.12 }),
                            t.text,
                        ))
                        .child(spacer())
                        .child(
                            text(transport_detail)
                                .font(MONO_CAPTION)
                                .color(t.text_secondary)
                                .truncate(),
                        ),
                )
                .child(
                    text(if is_p2p && device_farm_p2p::is_serverless_p2p_url(relay_url) {
                        "Streaming directly over encrypted QUIC. If the connection drops, generate a new code to reconnect."
                    } else if is_p2p {
                        "Streaming directly over hole-punched QUIC with certificate pinning. If the direct link drops, OpenDevice falls back automatically to the E2EE relay."
                    } else {
                        "Live screen and input are end-to-end encrypted. You can keep using the device locally or disconnect the guest at any time."
                    })
                    .font(FIELD_TEXT)
                    .color(t.text_secondary)
                    .wrap(),
                )
                .child(
                    row()
                        .w_full()
                        .pt(12.0)
                        .items_center()
                        .gap(8.0)
                        .border_sides([1.0, 0.0, 0.0, 0.0], p.hairline)
                        .child(
                            Button::new(
                                ButtonKind::Danger,
                                "Disconnect Guest",
                                ButtonStyle::REGULAR,
                            )
                            .icon(&icons::DISCONNECT, 15.0)
                            .build(p)
                            .key("share-stop")
                            .on_press(move |s: &mut State, tx: &mut Tx| {
                                s.stop_remote_share(&stop_id);
                                tx.instant();
                            }),
                        )
                        .child(spacer())
                        .child(
                            Button::new(ButtonKind::Secondary, "Keep Running", ButtonStyle::REGULAR)
                                .build(p)
                                .on_press(|s: &mut State, tx: &mut Tx| {
                                    s.share_open = false;
                                    tx.focus("share-remote", true);
                                    tx.instant();
                                }),
                        ),
                )
        }
    };

    col()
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
        .child(body)
}
