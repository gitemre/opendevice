//! Native monitor wall for the device farm, built with Rune.
//!
//! Live previews of up to four tiles - the native wall that replaced the
//! browser page. Tiles come from two sources: LAN devices
//! listed by `farm-server` (the configured server plus any server the UDP
//! discovery beacon finds on the LAN), and relay sessions paired in the Relay
//! form (one-time code per tile, see `relay.rs`). Each LAN tile can be switched
//! into control mode: it then holds an exclusive `/ws/stream` session and
//! forwards pointer, key and text input to the device. Without control it is a
//! read-only preview.
//!
//! `cargo run -p farm-wall` opens the window; `-- --snap wall.png --scene demo`
//! renders it headless. `FARM_WALL_SERVER` overrides the server base URL and
//! `FARM_WALL_RELAY`/`FARM_WALL_PAIR` still pair one relay tile at startup.
//! The crate is a lib + bin: [`run`] is the whole app, and [`run_with_base`]
//! lets an embedding app (the `farm` binary) point it at its own server.
//!
//! Network I/O runs on worker threads (`devices.rs`, `preview.rs`) started from
//! `App::on_ready`; the UI thread only exchanges snapshots and bounded channels.
//!
//! Rune features in use: the Dev panel's catalog list is `El::virtual_rows`
//! (only the rows near the visible window mount), and one tile can be focused
//! to fill the wall (`Escape` or Back returns to the grid) inside the single
//! window - a multi-window wall (one window per monitor) is a later step.
//! OpenCode supplies the theme, button skins, switches, type and shared icons.

mod app;
mod auth;
mod button;
mod capture;
mod chip;
mod decode;
mod dev_panel;
mod device_actions;
mod devices;
mod discovery;
mod icons;
mod input;
mod keys;
mod metrics;
mod overview;
mod pairing;
mod preview;
mod readiness;
mod relay;
mod remote_share;
mod report;
mod scenes;
mod shell;
mod status;
mod tile;

use std::collections::{BTreeMap, HashMap};

pub use app::{run, run_with_base, run_with_base_and_token};
use button::*;
use chip::*;
use dev_panel::*;
use device_actions::{ActionNotice, DeviceActions};
use device_farm_protocol::{
    DeviceInfo, DeviceStatus, EncoderHint, Frame, Key, Platform,
    dev_settings::{self, DevSettingEntry, DevSettingGroup},
    types::{ControlMsg, DevSettingAction, HintReason},
};
use devices::{DeviceFeed, DevicesSnapshot, ServerInfo, SharingState};
use input::{Gesture, Point};
use keys::*;
use pairing::*;
use preview::{
    ControlState, DevState, PreviewHub, PreviewState, PreviewStatus, RelayPhase, TilePreview,
    TileSession,
};
use readiness::{HostReadiness, ReadinessClient};
use relay::RelayTarget;
use remote_share::{RemoteShareClient, RemoteShareForm, RemoteShareStatus, share_modal};
use report::{ReportForm, report_modal};
use rune::tok;
use rune::{
    App, AppSpec, Color, Cursor, Cx, Drag, El, GrowthSpec, Icon, KeyEvent, MotionIntent, Phase,
    ScrollSpec, SecretInput, SurfaceFit, TextEdit, Tx, col, el, icon, row, secret_input, spacer,
    text, text_input,
};
use rune_kit_core::StateColors;
use scenes::*;
use shell::*;
use status::*;
use tile::*;

/// One immutable OpenCode kit per appearance and window blend mode.
type Palette = &'static rune_kit_core::Kit;

fn wall_kit(dark: bool) -> Palette {
    use std::sync::OnceLock;
    static KITS: [[OnceLock<rune_kit_core::Kit>; 2]; 2] =
        [const { [const { OnceLock::new() }; 2] }; 2];
    KITS[dark as usize][rune::theme::blends_srgb() as usize].get_or_init(|| {
        let mut kit = rune_theme_opencode::kit(dark).clone();
        // OpenCode Desktop 2.6.7 UI_SMALL and compact OpenMono for device data.
        kit.ty.text_xsmall = rune::TextStyle::new(12., 440.).lh(16.);
        kit.ty.mono = rune::TextStyle::new(13., 400.).mono().lh(18.);
        kit.c.success.icon = kit.c.success.icon.mix(kit.c.success.fg, 0.7);
        kit
    })
}

/// The wall shows at most this many tiles in total (LAN + relay).
const MAX_PREVIEWS: usize = 4;
const DEFAULT_SERVER: &str = "http://127.0.0.1:8080";
/// Preferences namespace for the wall's restored pairing fields.
const APP_ID: &str = "dev.landevicefarm.wall";
/// Height of one Dev panel catalog row, fixed so virtual rows estimate exactly.
const DEV_ROW_HEIGHT: f32 = 40.0;
enum ServerState {
    Waiting,
    Live,
    Unreachable(String),
}

struct State {
    feed: DeviceFeed,
    previews: PreviewHub,
    base_url: String,
    server: ServerState,
    devices: Vec<DeviceInfo>,
    /// Every farm server currently polled (configured first, then discovered).
    servers: Vec<ServerInfo>,
    /// Device id -> base URL of the server that listed it.
    server_of: HashMap<String, String>,
    /// Device ids listed by more than one server (the first one kept).
    duplicates: Vec<String>,
    preview_states: HashMap<String, TilePreview>,
    /// Per-tile control UI state (text field draft and the pointer gesture).
    controls: HashMap<String, TileControl>,
    /// The last release frame a full queue refused, retried while the tile
    /// still controls so a touch is never left down on the device.
    pending_release: HashMap<String, Frame>,
    /// Terminal state already announced per tile, so a redraw is silent.
    announced: HashMap<String, String>,
    /// Relay-backed tiles by device id. `BTreeMap` keeps the wall order stable
    /// across frames (a `HashMap` would reshuffle the tiles every commit).
    relays: BTreeMap<String, RelayTile>,
    /// The Relay section's pairing form.
    pairing: PairingForm,
    /// Whether the Relay form is expanded (the wall starts with one line).
    pairing_open: bool,
    /// Host-side E2EE global remote-share client & modal state.
    remote_share: RemoteShareClient,
    remote_share_states: HashMap<String, RemoteShareStatus>,
    share_form: RemoteShareForm,
    share_open: bool,
    share_poll_elapsed: f64,
    /// Non-blocking workers for app install (.apk/.ipa) & recording finalization.
    actions: DeviceActions,
    /// Non-blocking host USB / P2P readiness checks shown in the empty state.
    readiness_client: ReadinessClient,
    readiness: HostReadiness,
    /// "Report a Problem" diagnostics & GitHub Issue modal state.
    report_form: ReportForm,
    report_open: bool,
    /// Active transient status toast (Screenshot / Record / Paste / Install).
    toast: Option<ActionNotice>,
    /// Remaining display duration in seconds for non-sticky toasts.
    toast_ttl: f64,
    /// Elapsed timer accumulator for updating the live recording clock (`00:05`).
    record_tick_elapsed: f64,
    /// True while dragging a `.apk` / `.ipa` file over the center device stage.
    drop_hover: bool,
    /// Which pane the right inspector shows.
    use_tab: UseTab,
    /// Whether the left device sidebar is visible.
    sidebar_open: bool,
    /// Whether the right inspector drawer is visible.
    inspector_open: bool,
    sidebar_width: Option<f32>,
    inspector_width: Option<f32>,
    /// Whether the floating text-input bar above the dock is expanded.
    keyboard_bar_open: bool,
    advanced_details: bool,
    rounded_screen: bool,
    commands: Commands,
    /// Instant search query in the left sidebar.
    search: TextEdit,
    /// Active platform/availability filter in the left sidebar.
    filter: DeviceFilter,
    available_only: bool,
    filter_open: bool,
    list_view: bool,
    preview_zoom: i8,
    favorites: Vec<String>,
    recent: Vec<String>,
    // Explicit navigation back to the overview must survive discovery polls.
    overview_open: bool,
    /// Quick filter in the Logs inspector tab.
    logs_search: TextEdit,
    /// Current LAN sharing status reported by the local server.
    sharing: Option<SharingState>,
    /// True while a sharing toggle request is in flight.
    sharing_busy: bool,
    /// Current 0-indexed page of LAN devices when more than `lan_slots` exist.
    page: usize,
    /// The currently selected device displayed on the center stage.
    focused: Option<String>,
    /// True once the user explicitly clicked a device in the sidebar.
    manual_selection: bool,
    /// Persistent preferences (relay URL, last device id, lan_shared).
    prefs: Option<rune::prefs::Prefs>,
    /// Whether poll results are applied; scenes turn it off for stable snapshots.
    live: bool,
}

/// Left-sidebar device filter pill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DeviceFilter {
    #[default]
    All,
    Ios,
    Android,
}

impl DeviceFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Ios => "iOS",
            Self::Android => "Android",
        }
    }

    fn matches(self, d: &DeviceInfo) -> bool {
        match self {
            Self::All => true,
            Self::Ios => matches!(d.platform, Platform::Ios | Platform::EmulatorIos),
            Self::Android => matches!(d.platform, Platform::Android | Platform::EmulatorAndroid),
        }
    }
}

/// Which pane the right inspector shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UseTab {
    /// Device details and stream metrics.
    #[default]
    Info,
    /// OS-aware developer / stream settings.
    Dev,
    /// Live device logs (logcat / iOS syslog).
    Logs,
}

/// A relay-backed tile: its synthetic device entry. The pairing code is
/// deliberately not kept here - it lives only inside the session task.
#[derive(Clone)]
struct RelayTile {
    device: DeviceInfo,
}

impl RelayTile {
    fn from_target(target: &RelayTarget) -> Self {
        Self {
            device: relay_device(&target.relay_url, &target.device_id),
        }
    }
}

/// The Relay section's form. The code field is a [`SecretInput`]: masked in
/// the tree, zeroized when cleared, and never copied into view state.
/// The one confirmation a tile can have open at a time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ControlPrompt {
    /// Nothing is pending.
    #[default]
    None,
    /// Control on another server: Yes connects, anything else cancels.
    Control(String),
    /// A relay disconnect is destructive: its single-use code cannot return.
    Disconnect,
}

/// The Dev panel of one tile: closed, or open with its draft picks.
#[derive(Default)]
enum DevPanel {
    #[default]
    Closed,
    Open {
        /// Values picked but not applied yet.
        pending: BTreeMap<String, String>,
        /// The last request id sent to the agent.
        seq: u64,
    },
}

impl DevPanel {
    fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }

    /// Opens the panel, keeping an existing draft.
    fn open(&mut self) {
        if matches!(self, Self::Closed) {
            *self = Self::Open {
                pending: BTreeMap::new(),
                seq: 0,
            };
        }
    }

    fn close(&mut self) {
        *self = Self::Closed;
    }

    fn pending(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            Self::Open { pending, .. } => Some(pending),
            Self::Closed => None,
        }
    }

    fn pending_mut(&mut self) -> &mut BTreeMap<String, String> {
        self.open();
        match self {
            Self::Open { pending, .. } => pending,
            Self::Closed => unreachable!("open just made it Open"),
        }
    }

    fn clear_pending(&mut self) {
        if let Self::Open { pending, .. } = self {
            pending.clear();
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.open();
        match self {
            Self::Open { seq, .. } => {
                *seq += 1;
                *seq
            }
            Self::Closed => unreachable!("open just made it Open"),
        }
    }
}

#[derive(Default)]
struct TileControl {
    text: TextEdit,
    gesture: Gesture,
    /// The Dev panel: closed, or open with its draft.
    dev: DevPanel,
    /// The one confirmation open on this tile, if any.
    prompt: ControlPrompt,
    /// Input frames the device queue refused (surfaced in the tile footer).
    dropped: u64,
}

/// Relay tiles are explicit operator actions, so they get the tile budget
/// first; LAN devices fill whatever remains of [`MAX_PREVIEWS`].
fn lan_slots(relay_count: usize) -> usize {
    MAX_PREVIEWS.saturating_sub(relay_count)
}

/// Whether another relay tile fits under the wall's overall tile limit.
fn can_add_relay(relay_count: usize) -> bool {
    relay_count < MAX_PREVIEWS
}

impl State {
    fn new(
        feed: DeviceFeed,
        previews: PreviewHub,
        base_url: String,
        relays: BTreeMap<String, RelayTile>,
        pairing: PairingForm,
    ) -> State {
        // Relay tiles get their control UI state up front: their pairing may
        // finish before the first device-list sync.
        let controls = relays
            .keys()
            .map(|id| (id.clone(), TileControl::default()))
            .collect();
        let initial_focus = relays.keys().next().cloned();
        State {
            feed,
            previews,
            base_url,
            server: ServerState::Waiting,
            devices: Vec::new(),
            servers: Vec::new(),
            server_of: HashMap::new(),
            duplicates: Vec::new(),
            preview_states: HashMap::new(),
            controls,
            pending_release: HashMap::new(),
            announced: HashMap::new(),
            relays,
            pairing,
            pairing_open: false,
            remote_share: RemoteShareClient::default(),
            remote_share_states: HashMap::new(),
            share_form: RemoteShareForm::default(),
            share_open: false,
            share_poll_elapsed: 0.0,
            actions: DeviceActions::default(),
            readiness_client: ReadinessClient::default(),
            readiness: HostReadiness::default(),
            report_form: ReportForm::default(),
            report_open: false,
            toast: None,
            toast_ttl: 0.0,
            record_tick_elapsed: 0.0,
            drop_hover: false,
            use_tab: UseTab::Info,
            sidebar_open: true,
            inspector_open: true,
            sidebar_width: None,
            inspector_width: None,
            keyboard_bar_open: false,
            advanced_details: false,
            rounded_screen: false,
            commands: Commands::default(),
            search: TextEdit::default(),
            filter: DeviceFilter::All,
            available_only: false,
            filter_open: false,
            list_view: false,
            preview_zoom: 0,
            favorites: Vec::new(),
            recent: Vec::new(),
            overview_open: false,
            logs_search: TextEdit::default(),
            sharing: None,
            sharing_busy: false,
            page: 0,
            focused: initial_focus,
            manual_selection: false,
            prefs: None,
            live: true,
        }
    }

    /// Focuses one tile (it then fills the stage) or clears selection.
    #[cfg(test)]
    fn set_focused(&mut self, id: Option<&str>) {
        self.focused = id.map(str::to_string);
    }

    /// Selects a device for the center stage, releasing any previous exclusive
    /// LAN control session and streaming only the active device when live.
    fn select_device(&mut self, id: &str) {
        if let Some(prev) = self.focused.clone()
            && prev != id
            && !self.relays.contains_key(&prev)
            && self.controlling(&prev)
        {
            self.apply_control(&prev, false);
        }
        self.overview_open = false;
        self.recent.retain(|prev| prev != id);
        self.recent.insert(0, id.to_string());
        self.recent.truncate(8);
        self.focused = Some(id.to_string());
        self.manual_selection = true;
        if self.live {
            self.sync_lan_previews();
            self.ensure_focused_control();
        }
        if self.relays.contains_key(id) {
            return;
        }
        if self.use_tab == UseTab::Dev
            && let Some(dev) = self.devices.iter().find(|d| d.id == id)
            && matches!(dev.platform, Platform::Android | Platform::EmulatorAndroid)
            && self.input_active(id)
        {
            self.control(id).dev.open();
            self.request_dev(id, DevSettingAction::Read);
        }
    }

    /// Ensures the currently selected online LAN device automatically holds
    /// an active control session unless another teammate already holds it
    /// (`ControlState::Rejected`) or a control connection is already opening.
    fn ensure_focused_control(&mut self) {
        if !self.live {
            return;
        }
        let Some(id) = self.focused.clone() else {
            return;
        };
        if self.relays.contains_key(&id) {
            return;
        }
        let online = self
            .devices
            .iter()
            .find(|d| d.id == id)
            .is_some_and(|d| d.status != DeviceStatus::Offline);
        if !online {
            return;
        }
        let should_enable = match self.preview_states.get(&id).map(TilePreview::control) {
            None | Some(ControlState::Off) => true,
            Some(ControlState::Connecting | ControlState::Active | ControlState::Rejected(_)) => {
                false
            }
        };
        if should_enable {
            self.apply_control(&id, true);
        }
    }

    /// Leaves the active device and releases any active LAN exclusive control.
    fn close_device(&mut self) -> Option<String> {
        let id = self.focused.take()?;
        self.keyboard_bar_open = false;
        self.overview_open = true;
        if !self.relays.contains_key(&id) && self.controlling(&id) {
            self.apply_control(&id, false);
        }
        if self.live {
            self.sync_lan_previews();
        }
        Some(id)
    }

    /// Toggles LAN sharing on the local host for this session only (resets to
    /// off on next launch so devices are never silently exposed on untrusted
    /// public Wi-Fi networks).
    fn toggle_lan_sharing(&mut self) {
        let next = !self.sharing.as_ref().is_some_and(|s| s.shared);
        self.sharing_busy = true;
        if let Some(sharing) = self.sharing.as_mut() {
            sharing.shared = next;
        }
        self.feed.set_lan_sharing(self.base_url.clone(), next);
    }

    /// Starts global sharing for a local USB device via the local server.
    ///
    /// By default uses zero-server Direct P2P (Mainline DHT + UPnP + pinned
    /// QUIC) with no URL or token required. If the user expanded
    /// `Custom Relay Server` and entered a custom URL, validates its token and
    /// routes through that operator relay instead.
    fn start_remote_share(&mut self, device_id: &str) {
        let custom_url = if self.share_form.show_advanced {
            self.share_form.relay_url.text.trim().to_string()
        } else {
            String::new()
        };
        let (relay_url, token) = if custom_url.is_empty()
            || device_farm_p2p::is_serverless_p2p_url(&custom_url)
        {
            (String::new(), String::new())
        } else {
            let tok = self
                .share_form
                .enrollment_token
                .expose_secret(|s| s.trim().to_string());
            if tok.is_empty() {
                self.remote_share_states.insert(
                    device_id.to_string(),
                    RemoteShareStatus::Error {
                        message: "Enter the Enrollment Token for your Custom Relay Server, or clear the URL to use zero-server Direct P2P.".to_string(),
                    },
                );
                return;
            }
            (custom_url, tok)
        };
        let scope = if self.share_form.allow_control {
            "control"
        } else {
            "view"
        };
        self.share_form.copied = None;
        if !relay_url.is_empty() {
            let saved_url = relay_url.clone();
            std::thread::spawn(move || {
                let mut prefs = rune::prefs::Prefs::open(APP_ID);
                let _ = prefs.set("share_relay_url", &saved_url);
            });
        }
        self.remote_share.start(
            self.base_url.clone(),
            device_id.to_string(),
            relay_url,
            token,
            scope,
        );
    }

    /// Stops any active global remote-share offer or guest session for `device_id`.
    fn stop_remote_share(&mut self, device_id: &str) {
        self.share_form.copied = None;
        self.remote_share
            .stop(self.base_url.clone(), device_id.to_string());
    }

    /// Accepts or rejects an incoming remote guest waiting for Host approval.
    fn decide_remote_share(&mut self, device_id: &str, approve: bool) {
        let Some(status @ RemoteShareStatus::PendingApproval { .. }) =
            self.remote_share_states.get_mut(device_id)
        else {
            return;
        };
        *status = if approve {
            RemoteShareStatus::ConnectingPeer
        } else {
            RemoteShareStatus::Idle
        };
        self.remote_share
            .decide(self.base_url.clone(), device_id.to_string(), approve);
    }

    /// Sidebar, overview and stage must resolve the same entry if a relay shadows a LAN id.
    fn displayed_device(&self, id: &str) -> Option<&DeviceInfo> {
        self.relays
            .get(id)
            .map(|r| &r.device)
            .or_else(|| self.devices.iter().find(|d| d.id == id))
    }

    /// Matches a device against the sidebar search query and filter pill.
    fn matches_sidebar(&self, d: &DeviceInfo) -> bool {
        if !self.filter.matches(d) || (self.available_only && d.status != DeviceStatus::Idle) {
            return false;
        }
        let query = self.search.text.trim().to_ascii_lowercase();
        if query.is_empty() {
            return true;
        }
        let host = self
            .server_label(&d.id)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let model = display_model(d.model.as_deref())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let raw_model = d.model.as_deref().unwrap_or_default().to_ascii_lowercase();
        let os = d
            .os_version
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        d.name.to_ascii_lowercase().contains(&query)
            || d.id.to_ascii_lowercase().contains(&query)
            || platform_label(d.platform)
                .to_ascii_lowercase()
                .contains(&query)
            || host.contains(&query)
            || model.contains(&query)
            || raw_model.contains(&query)
            || os.contains(&query)
    }

    /// Leaves focus mode; true when a tile was focused.
    #[cfg(test)]
    fn escape_focus(&mut self) -> bool {
        self.close_device().is_some()
    }

    /// LAN devices not shadowed by a relay tile, with offline devices last.
    fn sorted_lan_devices(&self) -> Vec<&DeviceInfo> {
        let mut lan: Vec<&DeviceInfo> = self
            .devices
            .iter()
            .filter(|d| !self.relays.contains_key(&d.id))
            .collect();
        lan.sort_by_key(|d| d.status == DeviceStatus::Offline);
        lan
    }

    /// Number of LAN pages given the remaining wall slots after relay tiles.
    fn lan_page_count(&self) -> usize {
        let slots = lan_slots(self.relays.len());
        let total = self
            .devices
            .iter()
            .filter(|d| !self.relays.contains_key(&d.id))
            .count();
        if slots == 0 || total == 0 {
            1
        } else {
            total.div_ceil(slots)
        }
    }

    /// Current page index clamped to the available LAN pages.
    fn clamped_page(&self) -> usize {
        self.page.min(self.lan_page_count().saturating_sub(1))
    }

    pub(crate) fn reveal_sidebar(&mut self, compact: bool) {
        self.sidebar_open = true;
        if compact {
            self.inspector_open = false;
        }
    }

    pub(crate) fn reveal_inspector(&mut self, compact: bool) {
        self.inspector_open = true;
        if compact {
            self.sidebar_open = false;
        }
    }

    pub(crate) fn show_toast(&mut self, ok: bool, message: impl Into<String>) {
        self.toast = Some(ActionNotice {
            ok,
            message: message.into(),
            sticky: false,
        });
        self.toast_ttl = 4.5;
    }

    /// Captures the live decoded frame for `device_id`, copies the cropped PNG
    /// image to the OS clipboard, and saves it to Desktop.
    pub(crate) fn take_screenshot(&mut self, device_id: &str, device_name: &str, tx: &mut Tx) {
        let crop = self
            .preview_states
            .get(device_id)
            .and_then(|p| p.state.screen);
        let Some((w, h, rgba)) = self.previews.snapshot_rgba(device_id, crop) else {
            self.show_toast(false, "No decoded frame yet for screenshot");
            return;
        };
        let png = match capture::encode_png_rgba8(w, h, &rgba) {
            Ok(png) => png,
            Err(err) => {
                self.show_toast(false, err);
                return;
            }
        };
        // Copy PNG directly to the OS clipboard AND save to Desktop.
        let offer = rune::ClipboardOffer::new().mime("image/png", png.clone());
        tx.copy_formats(offer);
        match capture::save_png(device_name, &png) {
            Ok(path) => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("screenshot.png");
                self.show_toast(true, format!("Copied & saved {name} ({w}×{h})"));
            }
            Err(err) => self.show_toast(false, err),
        }
    }

    /// Starts or stops client-side video recording for `device_id`.
    pub(crate) fn toggle_recording(&mut self, device_id: &str, device_name: &str) {
        if let Some(recorder) = self.previews.take_recorder(device_id) {
            self.actions.finish_recording(recorder);
        } else {
            match self.previews.start_recording(device_id, device_name) {
                Ok(()) => self.show_toast(true, format!("Recording {device_name}…")),
                Err(err) => self.show_toast(false, err),
            }
        }
    }

    /// Sends OS clipboard plain text directly to `device_id` as chunked
    /// `Frame::TextInput` events.
    pub(crate) fn paste_clipboard_text(&mut self, device_id: &str, text: &str) {
        let chunks = capture::sanitize_clipboard_chunks(text);
        if chunks.is_empty() {
            self.show_toast(false, "Clipboard has no text to paste");
            return;
        }
        let mut sent = 0usize;
        for chunk in chunks {
            let len = chunk.chars().count();
            if self
                .previews
                .send_input(device_id, Frame::text_input(chunk))
            {
                sent += len;
            }
        }
        if sent > 0 {
            self.show_toast(true, format!("Pasted {sent} chars to device"));
        } else {
            self.show_toast(false, "Device is not accepting input");
        }
    }

    /// Validates and installs a `.apk` or `.ipa` package onto a LAN device.
    pub(crate) fn install_package_file(
        &mut self,
        device_id: &str,
        device_name: &str,
        platform: Platform,
        path: std::path::PathBuf,
    ) {
        if self.relays.contains_key(device_id) {
            self.show_toast(false, "App install is available on local/LAN devices");
            return;
        }
        let is_ios = matches!(platform, Platform::Ios | Platform::EmulatorIos);
        let expected = if is_ios { "ipa" } else { "apk" };
        let ext_ok = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(expected));
        if !ext_ok {
            self.show_toast(
                false,
                format!("Expected a .{expected} file for {device_name}"),
            );
            return;
        }
        let server_url = self.device_server(device_id);
        self.actions.install_app(
            server_url,
            device_id.to_string(),
            device_name.to_string(),
            path,
        );
    }

    /// LAN devices visible on the current page.
    fn visible_lan_devices(&self) -> Vec<&DeviceInfo> {
        let slots = lan_slots(self.relays.len());
        if slots == 0 {
            return Vec::new();
        }
        let page = self.clamped_page();
        self.sorted_lan_devices()
            .into_iter()
            .skip(page * slots)
            .take(slots)
            .collect()
    }

    /// Switches the active wall page and immediately syncs preview streams
    /// when live.
    #[cfg(test)]
    fn set_page(&mut self, page: usize) {
        let clamped = page.min(self.lan_page_count().saturating_sub(1));
        if clamped == self.page {
            return;
        }
        self.page = clamped;
        if self.live {
            self.sync_lan_previews();
        }
    }

    /// Syncs `PreviewHub` and per-tile controls:
    /// - Once the user explicitly picks a device on the stage, stream only
    ///   that online LAN device (plus active relays) so dozens of idle
    ///   company phones consume zero video/CPU bandwidth.
    /// - Before an explicit pick, keep up to `MAX_PREVIEWS` online LAN
    ///   previews warm (preserving multi-server discovery behavior).
    fn sync_lan_previews(&mut self) {
        self.page = self.clamped_page();
        let mut targets: Vec<(String, String)> = Vec::new();
        if self.manual_selection
            && let Some(selected_id) = self.focused.as_deref()
            && !self.relays.contains_key(selected_id)
            && let Some(d) = self
                .devices
                .iter()
                .find(|d| d.id == selected_id && d.status != DeviceStatus::Offline)
        {
            let server = self
                .server_of
                .get(&d.id)
                .cloned()
                .unwrap_or_else(|| self.base_url.clone());
            targets.push((d.id.clone(), server));
        } else {
            targets = self
                .visible_lan_devices()
                .into_iter()
                .filter(|d| d.status != DeviceStatus::Offline)
                .map(|d| {
                    let server = self
                        .server_of
                        .get(&d.id)
                        .cloned()
                        .unwrap_or_else(|| self.base_url.clone());
                    (d.id.clone(), server)
                })
                .collect();
        }
        let ids: Vec<String> = targets.iter().map(|(id, _)| id.clone()).collect();
        self.previews.sync(&targets);
        let relay_ids: Vec<String> = self.relays.keys().cloned().collect();
        let all_lan_ids: Vec<String> = self.devices.iter().map(|d| d.id.clone()).collect();
        self.controls
            .retain(|id, _| all_lan_ids.contains(id) || relay_ids.contains(id));
        for id in ids.iter().chain(relay_ids.iter()) {
            self.controls.entry(id.clone()).or_default();
        }
        self.prune_focus(&all_lan_ids);
    }

    /// Drops the focus when its tile is no longer on the wall (a relay
    /// disconnected, a device went offline or fell outside the tile budget).
    fn prune_focus(&mut self, lan_ids: &[String]) {
        if let Some(id) = self.focused.as_deref()
            && !lan_ids.iter().any(|shown| shown == id)
            && !self.relays.contains_key(id)
        {
            self.focused = None;
            self.keyboard_bar_open = false;
            if self.commands.mode == Some(CommandMode::More) {
                self.commands = Commands::default();
            }
        }
    }

    fn control(&mut self, id: &str) -> &mut TileControl {
        self.controls.entry(id.to_string()).or_default()
    }

    /// The drawn video rect of a tile's surface element (letterboxed `Fit`).
    fn video_rect(&self, id: &str, drag: &Drag) -> input::Rect {
        let screen = self.preview_states.get(id).and_then(|p| p.state.screen);
        input::fit_rect(drag.w, drag.h, screen)
    }

    fn pointer_down(&mut self, id: &str, drag: &Drag) {
        let rect = self.video_rect(id, drag);
        let frames = self.control(id).gesture.down(point(drag), drag.time, rect);
        self.send_frames(id, frames);
    }

    fn pointer_move(&mut self, id: &str, drag: &Drag) {
        let rect = self.video_rect(id, drag);
        let frames = self.control(id).gesture.moved(point(drag), drag.time, rect);
        self.send_frames(id, frames);
    }

    fn pointer_up(&mut self, id: &str, drag: &Drag) {
        let rect = self.video_rect(id, drag);
        let frames = self.control(id).gesture.up(point(drag), drag.time, rect);
        self.send_release(id, frames);
    }

    fn pointer_cancel(&mut self, id: &str) {
        let frames = self.control(id).gesture.cancel();
        self.send_release(id, frames);
    }

    fn send_frames(&mut self, id: &str, frames: Vec<Frame>) {
        for frame in frames {
            if !self.previews.send_input(id, frame)
                && let Some(control) = self.controls.get_mut(id)
            {
                control.dropped += 1;
            }
        }
    }

    /// Sends a release frame; a refused one is kept and retried by `poll`
    /// rather than lost (the device would keep the touch down).
    fn send_release(&mut self, id: &str, frames: Vec<Frame>) {
        for frame in frames {
            if self.previews.send_input(id, frame.clone()) {
                self.pending_release.remove(id);
            } else {
                self.pending_release.insert(id.to_string(), frame);
            }
        }
    }

    /// Releases a held touch (control turned off, relay disconnected).
    fn release_input(&mut self, id: &str) {
        let frames = self
            .controls
            .get_mut(id)
            .map(|control| control.gesture.cancel())
            .unwrap_or_default();
        self.send_release(id, frames);
    }

    fn send_key(&self, id: &str, key: Key) {
        self.previews.send_input(id, input::key_frame(key));
    }

    /// Sends the text field's content and clears it once it is queued.
    fn send_text(&mut self, id: &str) {
        let Some(control) = self.controls.get_mut(id) else {
            return;
        };
        let Some(frame) = input::text_frame(&control.text.text) else {
            return;
        };
        if self.previews.send_input(id, frame) {
            control.text.clear();
        }
    }

    /// Whether the tile currently holds (or is opening) a control session.
    fn controlling(&self, id: &str) -> bool {
        self.preview_states
            .get(id)
            .is_some_and(|p| p.control().is_on())
    }

    /// Whether the control stream is open: only then is input delivered.
    fn input_active(&self, id: &str) -> bool {
        self.preview_states
            .get(id)
            .is_some_and(|p| matches!(p.control(), ControlState::Active))
    }

    /// Whether `server` is the wall's configured server (the one that needs no
    /// confirmation to control).
    fn is_default_server(&self, server: &str) -> bool {
        server.trim_end_matches('/') == self.base_url.trim_end_matches('/')
    }

    /// The server that owns `id`: the poll's mapping, else the configured one.
    fn device_server(&self, id: &str) -> String {
        self.server_of
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.base_url.clone())
    }

    /// The tile's server chip label: only when more than one server is known,
    /// so a single-server wall stays uncluttered.
    fn server_label(&self, id: &str) -> Option<String> {
        if self.servers.len() < 2 {
            return None;
        }
        let base = self.device_server(id);
        Some(
            self.servers
                .iter()
                .find(|server| server.base_url == base)
                .map(ServerInfo::label)
                .unwrap_or(base),
        )
    }

    /// Handles a Control toggle press. `Some(enabling)` means switch the
    /// connection now; `None` means a confirmation is pending (control on
    /// another server) or was just cancelled - nothing connects.
    fn press_control(&mut self, id: &str) -> Option<bool> {
        // A pending prompt: the toggle cancels it.
        if let Some(control) = self.controls.get_mut(id)
            && !matches!(control.prompt, ControlPrompt::None)
        {
            control.prompt = ControlPrompt::None;
            return None;
        }
        let enabling = !self.controlling(id);
        if enabling {
            let server = self.device_server(id);
            if !self.is_default_server(&server) {
                self.control(id).prompt = ControlPrompt::Control(server);
                return None;
            }
        } else {
            self.clear_control_panel(id);
        }
        Some(enabling)
    }

    /// Resolves the pending confirmation: `Some(true)` when the operator
    /// accepted and the control connection may open.
    fn confirm_control(&mut self, id: &str, accept: bool) -> Option<bool> {
        let control = self.controls.get_mut(id)?;
        if !matches!(control.prompt, ControlPrompt::Control(_)) {
            return None;
        }
        control.prompt = ControlPrompt::None;
        accept.then_some(true)
    }

    /// Applies a control decision to the preview hub.
    fn apply_control(&mut self, id: &str, enabling: bool) {
        if !enabling {
            self.release_input(id);
            self.clear_control_panel(id);
        }
        self.previews.set_control(id, enabling);
    }

    /// Closes the control-only UI (Dev panel and its unapplied picks).
    fn clear_control_panel(&mut self, id: &str) {
        if let Some(control) = self.controls.get_mut(id) {
            control.dev.close();
        }
    }

    /// Sends one developer-setting request with a fresh request id.
    fn request_dev(&mut self, id: &str, action: DevSettingAction) {
        let request_id = self.control(id).dev.next_seq();
        self.previews
            .send_control(id, ControlMsg::DevSettingRequest { request_id, action });
    }

    /// The shown value for one row: the unapplied pick wins over the device's.
    fn dev_current(&self, id: &str, key: &str) -> Option<String> {
        let pending = self
            .controls
            .get(id)
            .and_then(|control| control.dev.pending())
            .and_then(|pending| pending.get(key))
            .cloned();
        pending.or_else(|| {
            self.preview_states
                .get(id)
                .and_then(|preview| preview.state.dev.values.get(key))
                .cloned()
                .flatten()
        })
    }

    /// Cycles or toggles one row and applies it to the device immediately
    /// (with an optimistic UI update so switches respond on the first click).
    fn cycle_dev(&mut self, id: &str, key: &str) {
        let Some(entry) = dev_settings::entry(key) else {
            return;
        };
        if !entry.writable() {
            return;
        }
        let current = self.dev_current(id, key);
        let is_bool = entry.choices.len() == 2
            && entry.choices[0].value == "0"
            && entry.choices[1].value == "1";
        let next = if is_bool {
            if current.as_deref() == Some("1") {
                "0".to_string()
            } else {
                "1".to_string()
            }
        } else {
            next_choice(entry, current.as_deref()).to_string()
        };
        if let Some(preview) = self.preview_states.get_mut(id) {
            preview
                .state
                .dev
                .values
                .insert(key.to_string(), Some(next.clone()));
        }
        self.clear_dev_pending(id);
        self.request_dev(
            id,
            DevSettingAction::Set {
                key: key.to_string(),
                value: next,
            },
        );
    }

    /// Whether Android `Show taps` (`show_touches`) is currently toggled on
    /// for `id`, used to render a live 60 fps touch dot under the mouse cursor
    /// (Android's `InputFlinger` only draws native dots for hardware touches).
    fn show_taps_enabled(&self, id: &str) -> bool {
        self.dev_current(id, "show_touches").as_deref() == Some("1")
    }

    fn reset_dev(&mut self, id: &str) {
        self.clear_dev_pending(id);
        self.request_dev(id, DevSettingAction::Reset);
    }

    fn clear_dev_pending(&mut self, id: &str) {
        if let Some(control) = self.controls.get_mut(id) {
            control.dev.clear_pending();
        }
    }

    /// Whether the pairing form can start a session right now: every field
    /// parses, the wall has room, and the device has no relay tile yet.
    fn pairing_ready(&self) -> bool {
        can_add_relay(self.relays.len())
            && self
                .pairing
                .parse_target()
                .is_ok_and(|target| !self.relays.contains_key(&target.device_id))
    }

    /// Starts a relay session from the pairing form and adds its tile.
    fn connect_relay(&mut self, tx: &mut Tx) {
        let target = match self.pairing.parse_target() {
            Ok(target) => target,
            Err(err) => {
                self.pairing.error = Some(err);
                tx.instant();
                return;
            }
        };
        // An ended tile is replaced by the new pairing instead of asking the
        // operator to press disconnect first.
        let ended = self
            .preview_states
            .get(&target.device_id)
            .is_some_and(|tile| matches!(tile.relay(), Some(RelayPhase::Ended(_))));
        if ended {
            self.disconnect_relay(&target.device_id);
        }
        self.pairing.error = if self.relays.contains_key(&target.device_id) {
            Some(format!("{} already has a relay tile", target.device_id))
        } else if !can_add_relay(self.relays.len()) {
            Some(format!(
                "wall full ({MAX_PREVIEWS} tiles) - disconnect a relay first"
            ))
        } else if !self.previews.start_relay(target.clone()) {
            Some("relay session already running for this device".to_string())
        } else {
            self.relays
                .insert(target.device_id.clone(), RelayTile::from_target(&target));
            self.controls.entry(target.device_id.clone()).or_default();
            self.focused = Some(target.device_id.clone());
            self.pairing_open = false;
            // Remember where we paired so the next launch needs no URL.
            // `Prefs::set` rewrites the file, so it runs off the UI thread.
            let relay_url = target.relay_url.clone();
            let device_id = target.device_id.clone();
            std::thread::spawn(move || {
                let mut prefs = rune::prefs::Prefs::open(APP_ID);
                let _ = prefs.set("relay_url", &relay_url);
                if !device_id.starts_with("remote-") {
                    let _ = prefs.set("relay_device", &device_id);
                }
            });
            self.pairing.pending = Some(target.device_id.clone());
            None
        };
        tx.instant();
    }

    /// Stops one relay session and removes its tile and UI state.
    fn disconnect_relay(&mut self, device_id: &str) {
        self.release_input(device_id);
        if self.pairing.pending.as_deref() == Some(device_id) {
            self.pairing.pending = None;
        }
        self.previews.stop_relay(device_id);
        self.relays.remove(device_id);
        self.controls.remove(device_id);
        self.preview_states.remove(device_id);
        if self.focused.as_deref() == Some(device_id) {
            self.focused = None;
        }
    }
}

fn point(drag: &Drag) -> Point {
    Point {
        x: drag.x,
        y: drag.y,
    }
}

/// Next accepted value when cycling a catalog row; starts at the first choice
/// when the current value is unknown or outside the catalog.
fn next_choice(entry: &DevSettingEntry, current: Option<&str>) -> &'static str {
    let index = entry
        .choices
        .iter()
        .position(|choice| Some(choice.value) == current);
    let next = index.map_or(0, |index| (index + 1) % entry.choices.len());
    entry.choices.get(next).map_or("", |choice| choice.value)
}

/// Colours for one appearance: the semantic theme tokens plus accents resolved
/// for light or dark, so every widget follows the system setting.
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// One tone per relay phase, shared by the status pill and the scope chip so
/// the same session never shows two different colours.
fn poll(s: &mut State, dt: f64, tx: &mut Tx) -> bool {
    if !s.live {
        return false;
    }
    let mut changed = false;
    for recorder in s.previews.take_stopped_recorders() {
        s.actions.finish_recording(recorder);
    }
    if let Some(notice) = s.actions.take_notice() {
        let sticky = notice.sticky;
        s.toast = Some(notice);
        s.toast_ttl = if sticky { 0.0 } else { 4.5 };
        changed = true;
    }
    if let Some(toast) = &s.toast
        && !toast.sticky
    {
        s.toast_ttl -= dt;
        if s.toast_ttl <= 0.0 {
            s.toast = None;
            changed = true;
        }
    }
    if let Some(focused_id) = s.focused.as_deref()
        && s.previews.recording_started_at(focused_id).is_some()
    {
        s.record_tick_elapsed += dt;
        if s.record_tick_elapsed >= 0.5 {
            s.record_tick_elapsed = 0.0;
            changed = true;
        }
    } else {
        s.record_tick_elapsed = 0.0;
    }
    if let Some(readiness) = s.readiness_client.take_update() {
        s.readiness = readiness;
        changed = true;
    }
    if let Some(updates) = s.remote_share.take_updates() {
        // Automatically bring up the Accept/Reject confirmation dialog as soon
        // as any device transitions into PendingApproval so the Host never
        // misses an incoming connection request even if the Share modal was closed.
        let newly_pending = updates.iter().find_map(|(id, status)| {
            let is_pending = matches!(status, RemoteShareStatus::PendingApproval { .. });
            let was_pending = matches!(
                s.remote_share_states.get(id),
                Some(RemoteShareStatus::PendingApproval { .. })
            );
            (is_pending && !was_pending).then(|| id.clone())
        });
        s.remote_share_states = updates;
        if let Some(pending_id) = newly_pending {
            s.focused = Some(pending_id);
            s.share_open = true;
            tx.announce(
                "Incoming remote connection request waiting for approval".to_string(),
                rune::LiveRegion::Assertive,
            );
        }
        changed = true;
    }
    let has_live_share = s
        .remote_share_states
        .values()
        .any(RemoteShareStatus::is_live);
    let fast_poll = s.remote_share_states.values().any(|st| {
        matches!(
            st,
            RemoteShareStatus::Waiting { .. }
                | RemoteShareStatus::PendingApproval { .. }
                | RemoteShareStatus::ConnectingPeer
        )
    });
    if s.share_open || has_live_share {
        let interval = if fast_poll { 1.0 } else { 2.0 };
        s.share_poll_elapsed += dt;
        if s.share_poll_elapsed >= interval {
            s.share_poll_elapsed = 0.0;
            let mut polled = false;
            let live_ids: Vec<String> = s
                .remote_share_states
                .iter()
                .filter(|(_, st)| st.is_live())
                .map(|(id, _)| id.clone())
                .collect();
            for id in live_ids {
                if !s.relays.contains_key(&id) && s.is_default_server(&s.device_server(&id)) {
                    s.remote_share.refresh(s.base_url.clone(), id);
                    polled = true;
                }
            }
            if !polled
                && let Some(id) = s.focused.clone()
                && !s.relays.contains_key(&id)
                && s.is_default_server(&s.device_server(&id))
            {
                s.remote_share.refresh(s.base_url.clone(), id);
            }
            if s.share_open {
                // Keep countdown label fresh while the share modal is open.
                changed = true;
            }
        }
    } else {
        s.share_poll_elapsed = 0.0;
    }
    if let Some(snapshot) = s.feed.take() {
        match snapshot {
            Ok(DevicesSnapshot {
                devices,
                servers,
                server_of,
                duplicates,
                errors,
                sharing,
            }) => {
                s.server = if devices.is_empty() && !errors.is_empty() {
                    ServerState::Unreachable(errors.join("; "))
                } else {
                    ServerState::Live
                };
                if devices.is_empty() && s.relays.is_empty() {
                    s.overview_open = false;
                }
                s.devices = devices;
                s.servers = servers;
                s.server_of = server_of;
                s.duplicates = duplicates;
                s.sharing = sharing;
                s.sharing_busy = false;
                s.sync_lan_previews();
                if s.focused.is_none()
                    && !s.overview_open
                    && s.relays.is_empty()
                    && s.devices.len() == 1
                    && s.devices[0].status != DeviceStatus::Offline
                {
                    let only_id = s.devices[0].id.clone();
                    s.select_device(&only_id);
                    s.manual_selection = false;
                }
            }
            Err(err) => s.server = ServerState::Unreachable(err),
        }
        changed = true;
    }
    if let Some((states, removed)) = s.previews.take_updates() {
        for (id, tile) in states {
            if let Some(name) = tile.state.remote_name.as_deref()
                && !name.is_empty()
                && let Some(relay_tile) = s.relays.get_mut(&id)
                && relay_tile.device.name != name
            {
                relay_tile.device.name = name.to_string();
            }
            s.preview_states.insert(id, tile);
        }
        for id in removed {
            s.preview_states.remove(&id);
        }
        s.ensure_focused_control();
        if s.use_tab == UseTab::Dev
            && let Some(id) = s.focused.clone()
            && s.input_active(&id)
            && s.devices.iter().any(|d| {
                d.id == id && matches!(d.platform, Platform::Android | Platform::EmulatorAndroid)
            })
            && !s.controls.get(&id).is_some_and(|c| c.dev.is_open())
        {
            s.control(&id).dev.open();
            s.request_dev(&id, DevSettingAction::Read);
        }
        changed = true;
    }
    // Speak terminal states once: a silent redraw must not repeat them.
    let terminals: Vec<(String, String)> = s
        .preview_states
        .iter()
        .filter_map(|(id, tile)| {
            let message = match (tile.relay(), tile.control()) {
                (Some(RelayPhase::Ended(reason)), _) => format!("Relay {id} ended: {reason}"),
                (_, ControlState::Rejected(reason)) => {
                    format!("Control on {id} was rejected: {reason}")
                }
                _ => return None,
            };
            Some((id.clone(), message))
        })
        .collect();
    s.announced
        .retain(|id, _| s.preview_states.contains_key(id));
    for (id, message) in terminals {
        if s.announced.get(&id) != Some(&message) {
            s.announced.insert(id, message.clone());
            tx.announce(message, rune::LiveRegion::Polite);
        }
    }
    // The submitted code is spent once its session is claimed; if the session
    // ended instead, keep the code and say why under the form.
    if let Some(id) = s.pairing.pending.clone()
        && let Some(phase) = s
            .preview_states
            .get(&id)
            .and_then(|tile| tile.relay().cloned())
    {
        match phase {
            RelayPhase::Claimed | RelayPhase::Handshaking | RelayPhase::Active => {
                s.pairing.clear_code();
                s.pairing.pending = None;
            }
            RelayPhase::Ended(reason) => {
                s.pairing.error = Some(reason);
                s.pairing.pending = None;
            }
            _ => {}
        }
    }
    // Retry a release the queue refused while the tile still controls.
    let pending: Vec<(String, Frame)> = s
        .pending_release
        .iter()
        .map(|(id, frame)| (id.clone(), frame.clone()))
        .collect();
    for (id, frame) in pending {
        if !s.input_active(&id) {
            s.pending_release.remove(&id);
        } else if s.previews.send_input(&id, frame) {
            s.pending_release.remove(&id);
            changed = true;
        }
    }
    if changed {
        tx.instant();
    }
    changed
}

/// Runs the wall, configured from the environment: `FARM_WALL_SERVER` for the
/// server base URL and `FARM_WALL_RELAY`/`FARM_WALL_PAIR` for startup relays.
/// The Rune runtime parses the process arguments itself (`--snap`, `--tree`,
/// `--scene`, `--size`, ...).
#[cfg(test)]
mod tests;
