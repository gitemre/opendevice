//! Shortcuts, searchable commands and the focused device's overflow menu.
use super::*;
use rune::Key as K;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommandMode {
    Palette,
    More,
}

#[derive(Default)]
pub(super) struct Commands {
    pub(super) mode: Option<CommandMode>,
    pub(super) query: TextEdit,
    pub(super) index: usize,
    indexed_query: String,
}
impl Commands {
    fn selection(&self) -> usize {
        if self.query.text == self.indexed_query {
            self.index
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Command {
    Connect,
    Search(bool),
    Sidebar(bool, bool),
    Inspector(bool),
    Overview,
    List,
    Grid,
    Zoom(i8),
    Screenshot,
    Record,
    Type,
    Install,
    Paste,
    CopyId,
    ScreenCorners,
    Share,
    Palette,
    Report,
}

fn chord(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    if cfg!(target_os = "macos") {
        format!(
            "{}⌘{}",
            if key.starts_with('⇧') { "⇧" } else { "" },
            key.trim_start_matches('⇧')
        )
    } else {
        format!("Ctrl+{}", key.replace('⇧', "Shift+"))
    }
}

pub(super) fn shortcut(label: &str, key: &str) -> String {
    format!("{label}   {}", chord(key))
}

pub(super) fn command_button(p: Palette) -> El {
    Button::new(ButtonKind::Ghost, chord("K"), ButtonStyle::ICON)
        .icon(&icons::TERMINAL, 15.)
        .build(p)
        .px(6.)
        .key("commands")
        .label("Command palette")
        .help(shortcut("Command palette", "K"))
        .on_press(|s: &mut State, tx: &mut Tx| open_commands(s, CommandMode::Palette, tx))
}

pub(super) fn open_commands(s: &mut State, mode: CommandMode, tx: &mut Tx) {
    s.commands = Commands {
        mode: Some(mode),
        ..Default::default()
    };
    tx.save_menu_return_focus();
    tx.focus(
        if mode == CommandMode::Palette {
            "command-search"
        } else {
            "device-menu"
        },
        false,
    );
    tx.instant();
}

fn dismiss(s: &mut State, tx: &mut Tx) {
    s.commands = Commands::default();
    tx.restore_menu_return_focus();
    tx.instant();
}

fn install(d: &DeviceInfo, tx: &mut Tx) {
    let (id, name, platform) = (d.id.clone(), d.name.clone(), d.platform);
    let (kind, ext) = if matches!(platform, Platform::Ios | Platform::EmulatorIos) {
        ("iOS App", "ipa")
    } else {
        ("Android App", "apk")
    };
    let opts = rune::FileDialogOptions {
        title: format!("Install {kind} (.{ext})"),
        ..Default::default()
    }
    .filter(kind, &[ext]);
    tx.open_file(opts, move |s: &mut State, result, tx| {
        if let Ok(Some(path)) = result {
            s.install_package_file(&id, &name, platform, path);
            tx.instant();
        }
    });
}

pub(super) fn run_command(s: &mut State, cmd: Command, tx: &mut Tx) {
    use Command::*;
    if s.commands.mode.is_some() {
        dismiss(s, tx);
    }
    match cmd {
        Palette => open_commands(s, CommandMode::Palette, tx),
        Connect => {
            s.pairing_open = true;
            tx.focus("pair-invite", true);
        }
        Report => {
            s.report_open = true;
            s.report_form.status_msg = None;
            s.readiness_client.probe();
            tx.focus("report-title", true);
        }
        Search(compact) => {
            s.reveal_sidebar(compact);
            tx.focus("sidebar-search", true);
        }
        Sidebar(compact, visible) => {
            if visible {
                s.sidebar_open = false;
            } else {
                s.reveal_sidebar(compact);
            }
        }
        Inspector(compact) => {
            if s.inspector_open && (!compact || !s.sidebar_open) {
                s.inspector_open = false;
            } else {
                s.reveal_inspector(compact);
            }
        }
        Overview => {
            if let Some(id) = s.close_device() {
                tx.focus(format!("overview-{id}"), true);
            }
        }
        List | Grid => s.set_list(cmd == List),
        Zoom(delta) => s.change_zoom(delta),
        _ => {
            let Some(d) = s
                .focused
                .as_deref()
                .and_then(|id| s.displayed_device(id))
                .cloned()
            else {
                return;
            };
            let local = !s.relays.contains_key(&d.id);
            match cmd {
                Screenshot => s.take_screenshot(&d.id, &d.name, tx),
                Record => s.toggle_recording(&d.id, &d.name),
                CopyId => {
                    tx.copy(d.id);
                    s.show_toast(true, "Device ID copied");
                }
                ScreenCorners => {
                    s.rounded_screen = !s.rounded_screen;
                    if let Some(prefs) = s.prefs.as_mut() {
                        let _ = prefs.set("rounded_screen", &s.rounded_screen);
                    }
                }
                Type => {
                    s.keyboard_bar_open = !s.keyboard_bar_open;
                    if s.keyboard_bar_open {
                        s.control(&d.id);
                        tx.focus(format!("text-{}", d.id), true);
                    } else {
                        tx.focus("toggle-keyboard-bar", true);
                    }
                    // Only the text bar changes the preview fit. Other commands stay instant.
                    tx.motion(rune_theme_opencode::kit(false).motion.control);
                    tx.animated();
                    return;
                }
                Install if local && !s.actions.is_installing(&d.id) => install(&d, tx),
                Paste if s.input_active(&d.id) => {
                    tx.read_clipboard(move |s: &mut State, content, tx| {
                        if s.focused.as_ref() == Some(&d.id) && s.input_active(&d.id) {
                            s.paste_clipboard_text(&d.id, content.text());
                            tx.instant();
                        }
                    });
                }
                Share if local && s.is_default_server(&s.device_server(&d.id)) => {
                    s.share_open = true;
                    s.share_form.copied = None;
                    s.remote_share.refresh(s.base_url.clone(), d.id);
                    tx.focus("share-create", true);
                }
                _ => {}
            }
        }
    }
    tx.instant();
}

struct Entry {
    cmd: Command,
    key: &'static str,
    label: &'static str,
    icon: &'static Icon,
    shortcut: &'static str,
    enabled: bool,
}

fn entries(s: &State, compact: bool, show_left: bool, more: bool) -> Vec<Entry> {
    use Command::*;
    let mut items = Vec::new();
    let mut add = |cmd, key, label, icon, shortcut, enabled| {
        items.push(Entry {
            cmd,
            key,
            label,
            icon,
            shortcut,
            enabled,
        })
    };
    if let Some(d) = s.focused.as_deref().and_then(|id| s.displayed_device(id)) {
        let local = !s.relays.contains_key(&d.id);
        if !more {
            add(
                Overview,
                "go-overview",
                "Device Overview",
                &icons::GRID,
                "",
                true,
            );
            add(
                Type,
                "type",
                "Toggle quick text bar",
                &icons::KEYBOARD,
                "⇧T",
                true,
            );
            add(
                Screenshot,
                "capture",
                "Take screenshot",
                &icons::CAMERA,
                "⇧S",
                true,
            );
            add(
                Record,
                "record",
                if s.previews.recording_started_at(&d.id).is_some() {
                    "Stop recording"
                } else {
                    "Record screen"
                },
                &icons::RECORD,
                "⇧R",
                true,
            );
            if local && s.is_default_server(&s.device_server(&d.id)) {
                add(Share, "share", "Share device…", &icons::GLOBE, "", true);
            }
        }
        if local {
            let busy = s.actions.is_installing(&d.id);
            let label = if busy {
                "Installing…"
            } else if matches!(d.platform, Platform::Ios | Platform::EmulatorIos) {
                "Install IPA…"
            } else {
                "Install APK…"
            };
            add(
                Install,
                "device-install-app",
                label,
                &icons::PACKAGE,
                "",
                !busy,
            );
        }
        add(
            Paste,
            "device-paste-clipboard",
            "Paste clipboard to device",
            &icons::PASTE,
            "",
            s.input_active(&d.id),
        );
        add(
            CopyId,
            "copy-device-id",
            "Copy device ID",
            &icons::COPY,
            "",
            true,
        );
        add(
            ScreenCorners,
            "screen-corners",
            if s.rounded_screen {
                "Show full screen corners"
            } else {
                "Round screen corners"
            },
            &icons::SMARTPHONE,
            "",
            true,
        );
        add(
            Inspector(compact),
            "inspect",
            "Toggle inspector",
            &icons::INSPECTOR,
            "⇧B",
            true,
        );
    } else if !s.devices.is_empty() || !s.relays.is_empty() {
        add(Grid, "grid", "Grid view", &icons::GRID, "", s.list_view);
        add(List, "list", "List view", &icons::LIST, "", !s.list_view);
        if !s.list_view {
            add(
                Zoom(1),
                "larger",
                "Larger previews",
                &icons::PLUS,
                "",
                s.preview_zoom < 2,
            );
            add(
                Zoom(-1),
                "smaller",
                "Smaller previews",
                &icons::MINUS,
                "",
                s.preview_zoom > -2,
            );
        }
    }
    if more {
        add(
            Palette,
            "open-palette",
            "Command palette…",
            &icons::TERMINAL,
            "K",
            true,
        );
    } else {
        add(
            Search(compact),
            "find",
            "Search devices",
            &icons::SEARCH,
            "F",
            true,
        );
        add(
            Connect,
            "connect",
            "Connect remote device…",
            &icons::PLUS,
            "J",
            true,
        );
        add(
            Sidebar(compact, show_left),
            "sidebar",
            "Toggle sidebar",
            &icons::SIDEBAR_LEFT,
            "B",
            true,
        );
        add(Report, "report", "Report a problem…", &icons::BUG, "", true);
    }
    let query = s.commands.query.text.trim().to_lowercase();
    if !query.is_empty() {
        items.retain(|e| e.label.to_lowercase().contains(&query));
    }
    items
}

pub(super) fn shortcut_event(
    s: &mut State,
    ev: &KeyEvent,
    compact: bool,
    show_left: bool,
    tx: &mut Tx,
) -> bool {
    if s.report_open || s.share_open || s.pairing_open || s.commands.mode.is_some() || ev.mods.alt {
        return false;
    }
    let K::Command(k) = ev.key else {
        return false;
    };
    let cmd = match (ev.mods.shift, k.to_ascii_lowercase()) {
        (false, 'k') => Command::Palette,
        (false, 'f') => Command::Search(compact),
        (false, 'j') => Command::Connect,
        (false, 'b') => Command::Sidebar(compact, show_left),
        (true, 'b') if s.focused.is_some() => Command::Inspector(compact),
        (true, 't') if s.focused.is_some() => Command::Type,
        (true, 's') if s.focused.is_some() => Command::Screenshot,
        (true, 'r') if s.focused.is_some() => Command::Record,
        _ => return false,
    };
    if !tx.key_repeat() {
        run_command(s, cmd, tx);
    }
    true
}

fn menu_key(s: &mut State, ev: &KeyEvent, compact: bool, show_left: bool, tx: &mut Tx) -> bool {
    if ev.key == K::Escape || ev.is_command('k') {
        if !tx.key_repeat() {
            if ev.is_command('k') && s.commands.mode == Some(CommandMode::More) {
                run_command(s, Command::Palette, tx);
            } else {
                dismiss(s, tx);
            }
        }
        return true;
    }
    if !matches!(ev.key, K::Down | K::Up | K::Enter) {
        return false;
    }
    let more = s.commands.mode == Some(CommandMode::More);
    let options: Vec<_> = entries(s, compact, show_left, more)
        .into_iter()
        .filter(|e| e.enabled)
        .collect();
    let n = options.len();
    if n == 0 {
        return true;
    }
    let i = s.commands.selection().min(n - 1);
    if ev.key == K::Enter {
        if !tx.key_repeat() {
            run_command(s, options[i].cmd, tx);
        }
    } else {
        s.commands.indexed_query = s.commands.query.text.clone();
        s.commands.index = if ev.key == K::Down {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        };
        tx.scroll_into_view(options[s.commands.index].key);
        tx.instant();
    }
    true
}

pub(super) fn command_layer(
    s: &State,
    columns: El,
    selected: Option<&DeviceInfo>,
    height: f32,
    compact: bool,
    show_left: bool,
    p: Palette,
) -> El {
    let Some(mode) = s.commands.mode else {
        return columns;
    };
    let more = mode == CommandMode::More && selected.is_some();
    let items = entries(s, compact, show_left, more);
    let active = items
        .iter()
        .filter(|e| e.enabled)
        .nth(s.commands.selection())
        .map(|e| e.cmd);
    let mut rows = col().w_full().gap(2.).padding(6.);
    if items.is_empty() {
        rows = rows.child(
            el().w_full().h(64.).center().child(
                text("No matching commands")
                    .font(p.ty.ui)
                    .color(p.c.text_muted),
            ),
        );
    }
    for entry in items {
        let cmd = entry.cmd;
        let mut item = row()
            .w_full()
            .h(34.)
            .px(10.)
            .gap(10.)
            .items_center()
            .radius(p.radius.md)
            .role("button")
            .key(entry.key)
            .label(entry.label)
            .focusable(false)
            .child(icon(entry.icon, 16.).color(p.c.icon_base))
            .child(text(entry.label).font(p.ty.ui).color(p.c.text_base))
            .child(spacer())
            .child(
                text(chord(entry.shortcut))
                    .font(p.ty.text_xsmall)
                    .color(p.c.text_muted),
            );
        if entry.enabled {
            if Some(cmd) == active {
                item = item.fill(p.c.layer_03);
            }
            item = item
                .hover(p.c.hover)
                .press(p.c.pressed)
                .on_press(move |s: &mut State, tx: &mut Tx| run_command(s, cmd, tx));
        } else {
            item = item.disabled(true).layer_opacity(0.45);
        }
        rows = rows.child(item);
    }
    let mut panel = col()
        .radius(p.radius.xl)
        .fill(p.c.layer_01)
        .border(1., p.c.border_base)
        .modal_tx(true, dismiss)
        .on_key_preview(move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
            menu_key(s, ev, compact, show_left, tx)
        });
    if more {
        panel = panel
            .w(274.)
            .key("device-menu")
            .focusable(true)
            .role("menu")
            .label("Device actions")
            .anchored("device-more", rune::Side::Bottom, rune::Align::End, 6.)
            .child(rows);
    } else {
        let search = row()
            .w_full()
            .h(48.)
            .px(16.)
            .gap(10.)
            .items_center()
            .border_sides([0., 0., 1., 0.], p.c.border_muted)
            .child(icon(&icons::SEARCH, 16.).color(p.c.icon_muted))
            .child(
                text_input(&s.commands.query, p.ty.body)
                    .single_line()
                    .key("command-search")
                    .label("Search commands")
                    .placeholder("Search commands…", p.c.text_faint)
                    .color(p.c.text_base)
                    .grow(1.)
                    .min_w(0.)
                    .on_edit(|s: &mut State| &mut s.commands.query),
            )
            .child(text("Esc").font(p.ty.text_xsmall).color(p.c.text_muted));
        panel = panel
            .w(460.)
            .key("command-palette")
            .label("Command palette")
            .child(search)
            .child(
                col()
                    .w_full()
                    .max_h((height - 190.).min(400.))
                    .scroll(ScrollSpec::default())
                    .child(rows),
            )
            .child(
                row()
                    .w_full()
                    .px(16.)
                    .h(34.)
                    .items_center()
                    .border_sides([1., 0., 0., 0.], p.c.border_muted)
                    .child(
                        text("↑ ↓   Navigate       ↵   Run command")
                            .font(p.ty.text_xsmall)
                            .color(p.c.text_muted),
                    ),
            );
    }
    let panel = p.elevate(panel, &p.elevation.overlay);
    if more {
        columns.child(panel)
    } else {
        el().w_full().h_full().child(columns).child(
            col()
                .absolute(0., 0.)
                .w_full()
                .h_full()
                .items_center()
                .pt((height * 0.14).min(120.))
                .fill(p.c.scrim)
                .child(panel),
        )
    }
}

pub(super) fn handle_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != K::Escape {
        return false;
    }
    if s.commands.mode.is_some() {
        dismiss(s, tx);
        return true;
    }
    if s.report_open {
        s.report_open = false;
        tx.focus("report-open", true);
    } else if s.share_open {
        s.share_open = false;
        s.share_form.copied = None;
        tx.focus("share-remote", true);
    } else if s.pairing_open {
        s.pairing_open = false;
        tx.focus("pair-open", true);
    } else if s.keyboard_bar_open && s.focused.is_some() {
        run_command(s, Command::Type, tx);
        return true;
    } else if let Some(id) = s.close_device() {
        tx.focus(format!("overview-{id}"), true);
    } else {
        return false;
    }
    tx.instant();
    true
}
