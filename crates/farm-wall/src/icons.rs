//! Crisp 16×16 stroke icons for the Device Hub UI.

use rune::Icon;

/// Clean smartphone silhouette.
pub static SMARTPHONE: Icon = Icon {
    name: "smartphone",
    view: 16.0,
    body: r#"<rect x="4" y="1.75" width="8" height="12.5" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="6.75" y1="11.75" x2="9.25" y2="11.75" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// Link / remote relay session icon.
pub static LINK: Icon = Icon {
    name: "link",
    view: 16.0,
    body: r#"<path d="M6.5 9.5l3-3M5.75 7.25L4.5 8.5a2.47 2.47 0 0 0 3.5 3.5l1.25-1.25M10.25 8.75L11.5 7.5A2.47 2.47 0 0 0 8 4L6.75 5.25" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Right inspector drawer toggle.
pub static INSPECTOR: Icon = Icon {
    name: "inspector",
    view: 16.0,
    body: r#"<rect x="2" y="2.5" width="12" height="11" rx="2" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="10" y1="2.5" x2="10" y2="13.5" stroke="currentColor" stroke-width="1.4"/>"#,
};

/// Hardware Back key (Android).
pub static KEY_BACK: Icon = Icon {
    name: "key-back",
    view: 16.0,
    body: r#"<path d="M10.5 3.5L5 8l5.5 4.5V3.5z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>"#,
};

/// Hardware Home key (circle).
pub static KEY_HOME: Icon = Icon {
    name: "key-home",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="4.5" fill="none" stroke="currentColor" stroke-width="1.4"/>"#,
};

/// Hardware Recents / App switcher key (square).
pub static KEY_RECENTS: Icon = Icon {
    name: "key-recents",
    view: 16.0,
    body: r#"<rect x="3.75" y="3.75" width="8.5" height="8.5" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4"/>"#,
};

/// Volume down.
pub static VOL_DOWN: Icon = Icon {
    name: "vol-down",
    view: 16.0,
    body: r#"<path d="M2.5 6.25h2.25L8 3.5v9L4.75 9.75H2.5V6.25z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><line x1="10.75" y1="8" x2="13.75" y2="8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// Volume up.
pub static VOL_UP: Icon = Icon {
    name: "vol-up",
    view: 16.0,
    body: r#"<path d="M2.5 6.25h2.25L8 3.5v9L4.75 9.75H2.5V6.25z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><line x1="10.75" y1="8" x2="13.75" y2="8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><line x1="12.25" y1="6.5" x2="12.25" y2="9.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// Power / Lock key.
pub static POWER: Icon = Icon {
    name: "power",
    view: 16.0,
    body: r#"<line x1="8" y1="2.25" x2="8" y2="7.5" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/><path d="M4.75 4.5a4.75 4.75 0 1 0 6.5 0" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/>"#,
};

/// Send arrow (for text input).
pub static SEND: Icon = Icon {
    name: "send",
    view: 16.0,
    body: r#"<path d="M8 12.5V3.5M4.5 7L8 3.5 11.5 7" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Terminal / Live logs icon.
pub static TERMINAL: Icon = Icon {
    name: "terminal",
    view: 16.0,
    body: r#"<rect x="2" y="2.75" width="12" height="10.5" rx="2" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M5 6.5l2 1.75-2 1.75M8.5 10h2.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Sliders / Dev settings icon.
pub static SLIDERS: Icon = Icon {
    name: "sliders",
    view: 16.0,
    body: r#"<line x1="2.5" y1="4.75" x2="13.5" y2="4.75" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><circle cx="6" cy="4.75" r="1.5" fill="currentColor"/><line x1="2.5" y1="11.25" x2="13.5" y2="11.25" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><circle cx="10" cy="11.25" r="1.5" fill="currentColor"/>"#,
};

/// Keyboard / Controls icon.
pub static KEYBOARD: Icon = Icon {
    name: "keyboard",
    view: 16.0,
    body: r#"<rect x="2" y="3.75" width="12" height="8.5" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="4.75" y1="6.75" x2="5.25" y2="6.75" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><line x1="7.75" y1="6.75" x2="8.25" y2="6.75" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><line x1="10.75" y1="6.75" x2="11.25" y2="6.75" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><line x1="5.25" y1="9.75" x2="10.75" y2="9.75" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// Search magnifying glass.
pub static SEARCH: Icon = Icon {
    name: "search",
    view: 16.0,
    body: r#"<circle cx="7.25" cy="7.25" r="4.25" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="10.5" y1="10.5" x2="13.75" y2="13.75" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
};

/// Close / dismiss cross.
pub static CLOSE: Icon = Icon {
    name: "close",
    view: 16.0,
    body: r#"<path d="M4.25 4.25l7.5 7.5M11.75 4.25l-7.5 7.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
};

/// Eye icon for secret visibility toggle.
pub static EYE: Icon = Icon {
    name: "eye",
    view: 16.0,
    body: r#"<path d="M1.75 8s2.25-4 6.25-4 6.25 4 6.25 4-2.25 4-6.25 4-6.25-4-6.25-4z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><circle cx="8" cy="8" r="1.75" fill="none" stroke="currentColor" stroke-width="1.4"/>"#,
};

/// Refresh / reload circular arrow.
pub static REFRESH: Icon = Icon {
    name: "refresh",
    view: 16.0,
    body: r#"<path d="M13 8a5 5 0 1 1-1.35-3.42L13 6M13 2.75V6H9.75" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Trash / clear logs icon.
pub static TRASH: Icon = Icon {
    name: "trash",
    view: 16.0,
    body: r#"<path d="M3 4.5h10M6 4.5V3.25A1 1 0 0 1 7 2.25h2a1 1 0 0 1 1 1V4.5M4.5 4.5l.6 8.25A1.25 1.25 0 0 0 6.35 14h3.3a1.25 1.25 0 0 0 1.25-1.25l.6-8.25" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Disconnect / plug off icon.
pub static DISCONNECT: Icon = Icon {
    name: "disconnect",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M5.75 5.75l4.5 4.5M10.25 5.75l-4.5 4.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// Alert / error circle exclamation.
pub static ALERT: Icon = Icon {
    name: "alert",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="8" y1="5" x2="8" y2="8.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><circle cx="8" cy="11" r="0.75" fill="currentColor"/>"#,
};

/// Left sidebar drawer toggle.
pub static SIDEBAR_LEFT: Icon = Icon {
    name: "sidebar-left",
    view: 16.0,
    body: r#"<rect x="2" y="2.5" width="12" height="11" rx="2" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="6" y1="2.5" x2="6" y2="13.5" stroke="currentColor" stroke-width="1.4"/>"#,
};

/// Plus icon for pairing a new remote device.
pub static PLUS: Icon = Icon {
    name: "plus",
    view: 16.0,
    body: r#"<line x1="8" y1="3" x2="8" y2="13" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><line x1="3" y1="8" x2="13" y2="8" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
};

/// Filter lines icon (Device Hub style).
pub static FILTER: Icon = Icon {
    name: "filter",
    view: 16.0,
    body: r#"<line x1="2.5" y1="4.5" x2="13.5" y2="4.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><line x1="4.5" y1="8" x2="11.5" y2="8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><line x1="6.5" y1="11.5" x2="9.5" y2="11.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// Info circle ("i") icon for device details tab.
pub static INFO: Icon = Icon {
    name: "info",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="8" y1="7.25" x2="8" y2="11" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><circle cx="8" cy="5" r="0.8" fill="currentColor"/>"#,
};

/// Broadcast / LAN sharing waves icon.
pub static WIFI_SHARE: Icon = Icon {
    name: "wifi-share",
    view: 16.0,
    body: r#"<path d="M2.5 6.25a8 8 0 0 1 11 0M4.75 8.75a4.75 4.75 0 0 1 6.5 0" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><circle cx="8" cy="11.75" r="1.15" fill="currentColor"/>"#,
};

/// Globe icon for global E2EE remote sharing.
pub static GLOBE: Icon = Icon {
    name: "globe",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.4"/><ellipse cx="8" cy="8" rx="2.6" ry="5.75" fill="none" stroke="currentColor" stroke-width="1.3"/><line x1="2.4" y1="8" x2="13.6" y2="8" stroke="currentColor" stroke-width="1.3"/>"#,
};

/// Clipboard copy icon for one-click invite link copy.
pub static COPY: Icon = Icon {
    name: "copy",
    view: 16.0,
    body: r#"<rect x="5.25" y="5.25" width="7.75" height="8.25" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M10.75 5.25V3.75a1.25 1.25 0 0 0-1.25-1.25H4.25A1.25 1.25 0 0 0 3 3.75v6.5a1.25 1.25 0 0 0 1.25 1.25h1" fill="none" stroke="currentColor" stroke-width="1.4"/>"#,
};

/// Camera icon for one-click PNG screenshot capture.
pub static CAMERA: Icon = Icon {
    name: "camera",
    view: 16.0,
    body: r#"<path d="M2.25 5.25h2.1l1-1.75h5.3l1 1.75h2.1a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1H2.25a1 1 0 0 1-1-1v-6a1 1 0 0 1 1-1z" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/><circle cx="8" cy="8.75" r="2.25" fill="none" stroke="currentColor" stroke-width="1.35"/>"#,
};

/// Video recording dot icon.
pub static RECORD: Icon = Icon {
    name: "record",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.5" fill="none" stroke="currentColor" stroke-width="1.4"/><circle cx="8" cy="8" r="2.75" fill="currentColor"/>"#,
};

/// Stop recording square icon.
pub static STOP: Icon = Icon {
    name: "stop",
    view: 16.0,
    body: r#"<rect x="4" y="4" width="8" height="8" rx="1.5" fill="currentColor"/>"#,
};

/// Clipboard paste icon for sending host clipboard text to the phone.
pub static PASTE: Icon = Icon {
    name: "paste",
    view: 16.0,
    body: r#"<rect x="3.25" y="3.5" width="9.5" height="10.5" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M6 3.5V2.75A.75.75 0 0 1 6.75 2h2.5a.75.75 0 0 1 .75.75v.75" fill="none" stroke="currentColor" stroke-width="1.4"/><line x1="5.75" y1="7.5" x2="10.25" y2="7.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/><line x1="5.75" y1="10.25" x2="8.75" y2="10.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

/// Package / install app (.apk / .ipa) icon.
pub static PACKAGE: Icon = Icon {
    name: "package",
    view: 16.0,
    body: r#"<path d="M8 2.25L13.25 5v6L8 13.75 2.75 11V5L8 2.25z" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/><path d="M2.75 5L8 7.75 13.25 5M8 7.75v6" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/>"#,
};

/// Checkmark icon for accepting incoming remote connections.
pub static CHECK: Icon = Icon {
    name: "check",
    view: 16.0,
    body: r#"<path d="M3.25 8.5l3.1 3.1 6.4-6.95" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Bug / report a problem icon.
pub static BUG: Icon = Icon {
    name: "bug",
    view: 16.0,
    body: r#"<ellipse cx="8" cy="9.25" rx="3.25" ry="4" fill="none" stroke="currentColor" stroke-width="1.35"/><path d="M6.25 5.25a1.75 1.75 0 0 1 3.5 0M4.75 7.5H2.5M13.5 7.5h-2.25M4.75 10.5H2.5M13.5 10.5h-2.25M5.5 4.25L4 2.75M10.5 4.25L12 2.75" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#,
};
