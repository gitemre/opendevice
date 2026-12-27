//! "Report a Problem" diagnostic bundle builder, privacy redactor, and
//! pre-filled GitHub Issue launcher.
//!
//! Lets any user who runs into an issue export redacted app + agent logs,
//! system readiness checks, and environment metadata in one click — or jump
//! straight to a pre-filled GitHub Issue on `gitemre/opendevice`.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use chrono::Local;

use super::*;

const GITHUB_NEW_ISSUE_URL: &str = "https://github.com/gitemre/opendevice/issues/new";
const MAX_TAIL_LINES: usize = 60;
const MAX_URL_BODY_CHARS: usize = 2_800;

/// Modal form state for "Report a Problem".
#[derive(Default)]
pub(crate) struct ReportForm {
    pub(crate) title: TextEdit,
    pub(crate) details: TextEdit,
    pub(crate) saved_path: Option<String>,
    pub(crate) status_msg: Option<(bool, String)>,
}

/// Persistent per-user directory where OpenDevice writes `opendevice.log` and
/// `agent.log` (mirrors `farm_app::server::log_dir`).
pub(crate) fn log_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("OPENDEVICE_LOG_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Logs")
                .join("OpenDevice");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("OpenDevice").join("logs");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Ok(state) = std::env::var("XDG_STATE_HOME")
            && !state.trim().is_empty()
        {
            return PathBuf::from(state).join("opendevice").join("logs");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("opendevice")
                .join("logs");
        }
    }
    std::env::temp_dir().join("opendevice-logs")
}

/// Redacts local user paths, bearer/admin/query/enrollment tokens, invite
/// links, one-time pairing codes, P2P candidate lists, non-loopback IPv4
/// addresses, and Apple UDIDs so diagnostic reports are safe to paste into
/// public GitHub Issues.
pub(crate) fn redact_sensitive(input: &str) -> String {
    let mut out = input.to_string();
    for env_key in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(env_key) {
            let trimmed = home.trim();
            if trimmed.len() > 3 {
                out = out.replace(trimmed, "~");
            }
        }
    }
    let mut redacted_lines = Vec::new();
    for line in out.lines() {
        let mut s = line.to_string();
        for (prefix, stop_on) in [
            ("Bearer ", " \"'&,;)}"),
            ("X-Admin-Token: ", " \"'&,;)}"),
            ("x-admin-token: ", " \"'&,;)}"),
            ("?token=", " \"'&,;)}"),
            ("&token=", " \"'&,;)}"),
            ("token=", " \"'&,;)}"),
            ("enrollment_token\":\"", "\""),
            ("enrollment_token=", " \"'&,;)}"),
            ("od://p2p/", " \"',;)}"),
            ("ldf://pair?", " \"',;)}"),
            ("\"code\":\"", "\""),
            ("candidates=[", "]"),
        ] {
            let mut search_from = 0;
            while search_from < s.len() {
                let Some(rel_pos) = s[search_from..].find(prefix) else {
                    break;
                };
                let start = search_from + rel_pos + prefix.len();
                let end = s[start..]
                    .find(|c: char| stop_on.contains(c))
                    .map(|off| start + off)
                    .unwrap_or(s.len());
                s.replace_range(start..end, "<redacted>");
                search_from = start + "<redacted>".len();
            }
        }
        s = redact_apple_udids(&s);
        s = redact_non_loopback_ipv4(&s);
        redacted_lines.push(s);
    }
    redacted_lines.join("\n")
}

/// Redacts Apple UDIDs (`XXXXXXXX-XXXXXXXXXXXXXXXX`, 8 hex + `-` + 16 hex).
fn redact_apple_udids(line: &str) -> String {
    let bytes = line.as_bytes();
    if bytes.len() < 25 {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 25 <= bytes.len()
            && bytes[i + 8] == b'-'
            && bytes[i..i + 8].iter().all(u8::is_ascii_hexdigit)
            && bytes[i + 9..i + 25].iter().all(u8::is_ascii_hexdigit)
            && (i == 0 || !bytes[i - 1].is_ascii_hexdigit())
            && (i + 25 == bytes.len() || !bytes[i + 25].is_ascii_hexdigit())
        {
            out.push_str("<udid>");
            i += 25;
        } else {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Redacts non-loopback IPv4 addresses (keeping `127.0.0.1` and `0.0.0.0` for
/// local troubleshooting).
fn redact_non_loopback_ipv4(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch.is_ascii_digit() {
            let prev_is_ident = start > 0
                && line.as_bytes()[start - 1]
                    .is_ascii_alphanumeric();
            let mut end = start + ch.len_utf8();
            while let Some(&(idx, next_ch)) = chars.peek() {
                if next_ch.is_ascii_digit() || next_ch == '.' {
                    end = idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let token = &line[start..end];
            let next_is_ident = line
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_alphanumeric);
            if !prev_is_ident
                && !next_is_ident
                && let Ok(ip) = token.parse::<std::net::Ipv4Addr>()
                && !ip.is_loopback()
                && !ip.is_unspecified()
            {
                out.push_str("<ip>");
                continue;
            }
            out.push_str(token);
        } else {
            out.push(ch);
        }
    }
    out
}

fn read_tail_lines(path: &Path, max_lines: usize) -> String {
    let Ok(raw) = fs::read_to_string(path) else {
        return format!("(not present at {})", redact_sensitive(&path.display().to_string()));
    };
    let lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return "(empty)".to_string();
    }
    let start = lines.len().saturating_sub(max_lines);
    redact_sensitive(&lines[start..].join("\n"))
}

/// Builds the full redacted diagnostic report (saved to disk / copied to clipboard).
pub(crate) fn build_full_diagnostic_report(s: &State) -> String {
    let dir = log_dir();
    let app_log = read_tail_lines(&dir.join("opendevice.log"), MAX_TAIL_LINES);
    let agent_log = read_tail_lines(&dir.join("agent.log"), MAX_TAIL_LINES);
    let mut out = String::new();

    out.push_str("## OpenDevice Diagnostic Report\n\n");
    if !s.report_form.details.text.trim().is_empty() {
        out.push_str("### What Happened\n");
        out.push_str(s.report_form.details.text.trim());
        out.push_str("\n\n");
    }

    out.push_str("### Environment\n");
    out.push_str(&format!("- **Version**: `{}`\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "- **OS / Arch**: `{}` / `{}`\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let server_str = match &s.server {
        ServerState::Live => format!("Live ({})", s.base_url),
        ServerState::Waiting => format!("Waiting ({})", s.base_url),
        ServerState::Unreachable(err) => format!("Unreachable ({}): {}", s.base_url, redact_sensitive(err)),
    };
    out.push_str(&format!("- **Local Server**: `{server_str}`\n"));
    out.push_str(&format!(
        "- **Share on LAN**: `{}`\n",
        s.sharing.as_ref().is_some_and(|sh| sh.shared)
    ));
    out.push_str(&format!(
        "- **Connected Devices**: {} local/LAN, {} remote P2P\n",
        s.devices.len(),
        s.relays.len()
    ));
    for d in &s.devices {
        out.push_str(&format!(
            "  - `{:?}` {} ({}, {:?})\n",
            d.platform,
            d.os_version.as_deref().unwrap_or("?"),
            d.model.as_deref().unwrap_or("unknown"),
            d.status
        ));
    }

    out.push_str("\n### Host Readiness\n");
    if s.readiness.items.is_empty() {
        out.push_str("- (readiness check not yet completed)\n");
    } else {
        for item in &s.readiness.items {
            let mark = if item.ok { "OK" } else { "WARN" };
            out.push_str(&format!(
                "- **[{}]** {}: {}\n",
                mark,
                item.label,
                redact_sensitive(&item.detail)
            ));
            if let Some(hint) = &item.hint {
                out.push_str(&format!("  - Hint: `{}`\n", redact_sensitive(hint)));
            }
        }
    }

    out.push_str("\n### Recent Application Log (`opendevice.log`)\n```text\n");
    out.push_str(&app_log);
    out.push_str("\n```\n");

    out.push_str("\n### Recent Device Agent Log (`agent.log`)\n```text\n");
    out.push_str(&agent_log);
    out.push_str("\n```\n");

    out
}

/// Saves the redacted diagnostic report to Desktop (falling back to the log
/// directory if Desktop is unavailable).
pub(crate) fn save_diagnostic_bundle(report: &str) -> Result<PathBuf, String> {
    let ts = Local::now().format("%Y%m%d-%H%M%S");
    let filename = format!("OpenDevice-diagnostics-{ts}.txt");
    let dest_dir = desktop_dir().unwrap_or_else(log_dir);
    let _ = fs::create_dir_all(&dest_dir);
    let path = dest_dir.join(filename);
    fs::write(&path, report).map_err(|e| format!("failed to write diagnostic bundle: {e}"))?;
    Ok(path)
}

fn desktop_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from)?;
    #[cfg(not(target_os = "windows"))]
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let desktop = home.join("Desktop");
    desktop.is_dir().then_some(desktop)
}

/// Builds a browser-safe pre-filled GitHub New Issue URL.
pub(crate) fn github_issue_url(title: &str, full_report: &str) -> String {
    let clean_title = if title.trim().is_empty() {
        format!(
            "[Bug] Issue on {} ({})",
            std::env::consts::OS,
            env!("CARGO_PKG_VERSION")
        )
    } else {
        title.trim().to_string()
    };
    let mut body = String::new();
    for ch in full_report.chars() {
        if body.len() + ch.len_utf8() > MAX_URL_BODY_CHARS {
            body.push_str(
                "\n```\n\n*(Full redacted logs were copied to your clipboard — paste here or attach the saved `.txt` diagnostic bundle.)*",
            );
            break;
        }
        body.push(ch);
    }
    format!(
        "{GITHUB_NEW_ISSUE_URL}?labels=bug&title={}&body={}",
        percent_encode(&clean_title),
        percent_encode(&body)
    )
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push_str("%20");
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Validates that `url` is a safe `https://` URL with no whitespace or control
/// characters before passing it to an OS URL launcher.
fn validate_browser_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://")
        || url.len() > 12_000
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("refusing to open non-HTTPS or malformed URL".to_string());
    }
    Ok(())
}

/// Opens `url` in the user's default system browser without blocking the UI.
pub(crate) fn open_url_in_browser(url: &str) -> Result<(), String> {
    validate_browser_url(url)?;
    #[cfg(target_os = "macos")]
    let res = Command::new("open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(target_os = "windows")]
    let res = {
        use std::os::windows::process::CommandExt;
        // Use rundll32 url.dll,FileProtocolHandler instead of `cmd /C start`
        // so `&`, `|`, `^`, and `%VAR%` in query strings can never be
        // interpreted by cmd.exe.
        let mut cmd = Command::new("rundll32.exe");
        cmd.args(["url.dll,FileProtocolHandler", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000);
        cmd.spawn()
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let res = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    res.map(|_| ()).map_err(|e| format!("could not open browser: {e}"))
}

/// Centered "Report a Problem" modal card.
pub(super) fn report_modal(s: &State, p: Palette) -> El {
    let t = p.t;
    let header = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(12.0)
        .child(
            el().size(36.0, 36.0)
                .radius(10.0)
                .continuous_corners()
                .fill(p.accent(3).alpha(if p.dark { 0.16 } else { 0.10 }))
                .border(1.0, p.accent(3).alpha(0.30))
                .center()
                .child(icon(&icons::BUG, 17.0).color(p.accent(3))),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text("Report a Problem").font(TITLE_LG).color(t.text))
                .child(
                    text("Export redacted logs or open a pre-filled GitHub Issue.")
                        .font(CAPTION)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(
            Button::new(ButtonKind::Ghost, "", ButtonStyle::ICON)
                .icon(&icons::CLOSE, 15.0)
                .build(p)
                .label("Close report dialog")
                .help("Close (Esc)")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.report_open = false;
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

    let title_field = col()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(text("Summary (optional)").font(CAPTION).color(t.text_secondary))
        .child(input_wrap(
            text_input(&s.report_form.title, FIELD_TEXT)
                .key("report-title")
                .single_line()
                .label("Issue summary")
                .placeholder("e.g. Android phone not detected on Windows", t.text_secondary)
                .max_len(120)
                .on_edit(|s: &mut State| &mut s.report_form.title),
        ));

    let details_field = col()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(
            text("What happened? (optional)")
                .font(CAPTION)
                .color(t.text_secondary),
        )
        .child(input_wrap(
            text_input(&s.report_form.details, FIELD_TEXT)
                .key("report-details")
                .single_line()
                .label("Problem details")
                .placeholder("Steps you took and what you expected…", t.text_secondary)
                .max_len(512)
                .on_edit(|s: &mut State| &mut s.report_form.details),
        ));

    let log_path_display = redact_sensitive(&log_dir().display().to_string());
    let ready_summary = if s.readiness.items.is_empty() {
        "Checking host prerequisites…".to_string()
    } else {
        s.readiness
            .items
            .iter()
            .map(|i| format!("{}: {}", i.label, if i.ok { "OK" } else { "Needs setup" }))
            .collect::<Vec<_>>()
            .join(" · ")
    };

    let info_box = col()
        .w_full()
        .min_w(0.0)
        .padding(10.0)
        .gap(4.0)
        .radius(9.0)
        .continuous_corners()
        .fill(t.control_track)
        .border(1.0, p.hairline)
        .child(
            text(format!(
                "OpenDevice {} · {} ({}) · {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH,
                ready_summary
            ))
            .font(CAPTION)
            .color(t.text)
            .wrap(),
        )
        .child(
            text(format!("Logs: {log_path_display} (secrets & codes auto-redacted)"))
                .font(MONO_CAPTION)
                .color(t.text_secondary)
                .wrap(),
        );

    let mut body = col()
        .w_full()
        .min_w(0.0)
        .gap(12.0)
        .child(title_field)
        .child(details_field)
        .child(info_box);

    if let Some((ok, msg)) = &s.report_form.status_msg {
        let tone = if *ok { p.accent(4) } else { p.accent(2) };
        body = body.child(
            row()
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .items_center()
                .gap(8.0)
                .radius(8.0)
                .continuous_corners()
                .fill(tone.alpha(if p.dark { 0.14 } else { 0.08 }))
                .border(1.0, tone.alpha(0.30))
                .child(
                    text(msg.clone())
                        .font(CAPTION)
                        .color(tone)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap()
                        .max_lines(3),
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
        .child(
            Button::new(ButtonKind::Secondary, "Save Logs (.txt)", ButtonStyle::REGULAR)
                .icon(&icons::COPY, 13.0)
                .build(p)
                .key("report-save-logs")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    let report = build_full_diagnostic_report(s);
                    tx.copy(report.clone());
                    match save_diagnostic_bundle(&report) {
                        Ok(path) => {
                            let name = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("diagnostics.txt")
                                .to_string();
                            s.report_form.saved_path = Some(path.display().to_string());
                            s.report_form.status_msg = Some((
                                true,
                                format!("Saved {name} & copied full redacted logs to clipboard."),
                            ));
                        }
                        Err(err) => {
                            s.report_form.status_msg = Some((false, err));
                        }
                    }
                    tx.instant();
                }),
        )
        .child(spacer())
        .child(
            Button::new(ButtonKind::Primary, "Open GitHub Issue", ButtonStyle::REGULAR)
                .icon(&icons::GLOBE, 13.0)
                .build(p)
                .key("report-open-github")
                .on_press(|s: &mut State, tx: &mut Tx| {
                    let report = build_full_diagnostic_report(s);
                    tx.copy(report.clone());
                    let _ = save_diagnostic_bundle(&report);
                    let url = github_issue_url(&s.report_form.title.text, &report);
                    match open_url_in_browser(&url) {
                        Ok(()) => {
                            s.report_form.status_msg = Some((
                                true,
                                "Opened GitHub Issue in your browser & copied full redacted logs to clipboard.".to_string(),
                            ));
                        }
                        Err(err) => {
                            s.report_form.status_msg = Some((false, err));
                        }
                    }
                    tx.instant();
                }),
        );

    col()
        .w_full()
        .min_w(0.0)
        .padding(20.0)
        .gap(16.0)
        .radius(16.0)
        .continuous_corners()
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(header)
        .child(body)
        .child(footer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_codes_ips_udids_and_multiple_occurrences() {
        let sample = "Authorization: Bearer supersecret123 and Bearer secondsecret456\n\
                      X-Admin-Token: adm_tok_999 GET /api/devices?token=qry_tok_1&token=qry_tok_2\n\
                      {\"enrollment_token\":\"tok_abc\",\"code\":\"482 910 374\"}\n\
                      invite od://p2p/482910374 and ldf://pair?r=ws://x&d=abc&c=1234\n\
                      candidates=[\"203.0.113.42:55123\", \"192.168.1.50:55123\"]\n\
                      local=127.0.0.1:8080 peer=198.51.100.77 udid=00008101-0000000000000001";
        let out = redact_sensitive(sample);
        for leaked in [
            "supersecret123",
            "secondsecret456",
            "adm_tok_999",
            "qry_tok_1",
            "qry_tok_2",
            "tok_abc",
            "482 910 374",
            "482910374",
            "1234",
            "203.0.113.42",
            "192.168.1.50",
            "198.51.100.77",
            "00008101-0000000000000001",
        ] {
            assert!(!out.contains(leaked), "leaked {leaked:?} in:\n{out}");
        }
        assert!(out.contains("127.0.0.1:8080"), "loopback preserved: {out}");
        assert!(out.contains("<udid>"), "udid marker missing: {out}");
        assert!(out.contains("<ip>"), "ip marker missing: {out}");
        assert!(out.contains("<redacted>"));
    }

    #[test]
    fn validate_browser_url_blocks_non_https_and_control_chars() {
        assert!(validate_browser_url("https://github.com/gitemre/opendevice/issues/new?labels=bug").is_ok());
        assert!(validate_browser_url("http://example.com").is_err());
        assert!(validate_browser_url("file:///etc/passwd").is_err());
        assert!(validate_browser_url("https://example.com/a b").is_err());
        assert!(validate_browser_url("https://example.com/a\ncalc").is_err());
    }

    #[test]
    fn github_issue_url_is_percent_encoded_and_bounded() {
        let big = "error line\n".repeat(600);
        let url = github_issue_url("USB bug on Windows", &big);
        assert!(url.starts_with("https://github.com/gitemre/opendevice/issues/new?labels=bug&title="));
        assert!(url.contains("USB%20bug%20on%20Windows"));
        assert!(url.len() < 10_000);
    }
}
