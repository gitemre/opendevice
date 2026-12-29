//! OpenCode glyphs supplemented by device and hardware controls.

use rune::Icon;
pub use rune_theme_opencode::icons::{
    ARROW_UP as SEND, BULLET_LIST as LIST, CHECK, CHEVRON_DOWN, CHEVRON_RIGHT as NEXT,
    CIRCLE_EXCLAMATION as ALERT, CLOSE, COPY, CUBE as PACKAGE, EYE, GLOBE, INFO,
    LAYOUT_LEFT as SIDEBAR_LEFT, LAYOUT_RIGHT as INSPECTOR, LINK, MAGNIFYING_GLASS as SEARCH,
    MINUS, OUTLINE_DOTS as MORE, PLUS, REFRESH, SLIDERS, STOP, TERMINAL, TRASH,
};

/// Quick text input for the remote device.
pub static KEYBOARD: Icon = Icon {
    name: "device-keyboard",
    view: 16.0,
    body: r#"<rect x="1.25" y="3" width="13.5" height="10" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.25"/><path d="M3.5 5.6h.4m2.5 0h.4m2.5 0h.4m2.5 0h.4M3.5 8h.4m2.5 0h.4m2.5 0h.4m2.5 0h.4M5 10.4h6" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Clean smartphone silhouette.
pub static SMARTPHONE: Icon = Icon {
    name: "smartphone",
    view: 16.0,
    body: r#"<rect x="4" y="1.75" width="8" height="12.5" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.25"/><line x1="6.75" y1="11.75" x2="9.25" y2="11.75" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Hardware Back key (Android).
pub static KEY_BACK: Icon = Icon {
    name: "key-back",
    view: 16.0,
    body: r#"<path d="M10.5 3.5L5 8l5.5 4.5V3.5z" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round"/>"#,
};

/// Hardware Home key (circle).
pub static KEY_HOME: Icon = Icon {
    name: "key-home",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="4.5" fill="none" stroke="currentColor" stroke-width="1.25"/>"#,
};

/// Hardware Recents / App switcher key (square).
pub static KEY_RECENTS: Icon = Icon {
    name: "key-recents",
    view: 16.0,
    body: r#"<rect x="3.75" y="3.75" width="8.5" height="8.5" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.25"/>"#,
};

/// Volume down.
pub static VOL_DOWN: Icon = Icon {
    name: "vol-down",
    view: 16.0,
    body: r#"<path d="M2.5 6.25h2.25L8 3.5v9L4.75 9.75H2.5V6.25z" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round"/><line x1="10.75" y1="8" x2="13.75" y2="8" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Volume up.
pub static VOL_UP: Icon = Icon {
    name: "vol-up",
    view: 16.0,
    body: r#"<path d="M2.5 6.25h2.25L8 3.5v9L4.75 9.75H2.5V6.25z" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round"/><line x1="10.75" y1="8" x2="13.75" y2="8" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><line x1="12.25" y1="6.5" x2="12.25" y2="9.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Power / Lock key.
pub static POWER: Icon = Icon {
    name: "power",
    view: 16.0,
    body: r#"<line x1="8" y1="2.25" x2="8" y2="7.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><path d="M4.75 4.5a4.75 4.75 0 1 0 6.5 0" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Disconnect / plug off icon.
pub static DISCONNECT: Icon = Icon {
    name: "disconnect",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.25"/><path d="M5.75 5.75l4.5 4.5M10.25 5.75l-4.5 4.5" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Filter lines icon (Device Hub style).
pub static FILTER: Icon = Icon {
    name: "filter",
    view: 16.0,
    body: r#"<line x1="2.5" y1="4.5" x2="13.5" y2="4.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><line x1="4.5" y1="8" x2="11.5" y2="8" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><line x1="6.5" y1="11.5" x2="9.5" y2="11.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Broadcast / LAN sharing waves icon.
pub static WIFI_SHARE: Icon = Icon {
    name: "wifi-share",
    view: 16.0,
    body: r#"<path d="M2.5 6.25a8 8 0 0 1 11 0M4.75 8.75a4.75 4.75 0 0 1 6.5 0" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><circle cx="8" cy="11.75" r="1.15" fill="currentColor"/>"#,
};

/// Camera icon for one-click PNG screenshot capture.
pub static CAMERA: Icon = Icon {
    name: "camera",
    view: 16.0,
    body: r#"<path d="M2.25 5.25h2.1l1-1.75h5.3l1 1.75h2.1a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1H2.25a1 1 0 0 1-1-1v-6a1 1 0 0 1 1-1z" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round"/><circle cx="8" cy="8.75" r="2.25" fill="none" stroke="currentColor" stroke-width="1.25"/>"#,
};

/// Video recording dot icon.
pub static RECORD: Icon = Icon {
    name: "record",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.5" fill="none" stroke="currentColor" stroke-width="1.25"/><circle cx="8" cy="8" r="2.75" fill="currentColor"/>"#,
};

/// Clipboard paste icon for sending host clipboard text to the phone.
pub static PASTE: Icon = Icon {
    name: "paste",
    view: 16.0,
    body: r#"<rect x="3.25" y="3.5" width="9.5" height="10.5" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.25"/><path d="M6 3.5V2.75A.75.75 0 0 1 6.75 2h2.5a.75.75 0 0 1 .75.75v.75" fill="none" stroke="currentColor" stroke-width="1.25"/><line x1="5.75" y1="7.5" x2="10.25" y2="7.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><line x1="5.75" y1="10.25" x2="8.75" y2="10.25" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

/// Bug / report a problem icon.
pub static BUG: Icon = Icon {
    name: "bug",
    view: 16.0,
    body: r#"<ellipse cx="8" cy="9.25" rx="3.25" ry="4" fill="none" stroke="currentColor" stroke-width="1.25"/><path d="M6.25 5.25a1.75 1.75 0 0 1 3.5 0M4.75 7.5H2.5M13.5 7.5h-2.25M4.75 10.5H2.5M13.5 10.5h-2.25M5.5 4.25L4 2.75M10.5 4.25L12 2.75" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};

pub static GRID: Icon = Icon {
    name: "grid",
    view: 16.0,
    body: r#"<path d="M2 2h4.5v4.5H2zM9.5 2H14v4.5H9.5zM2 9.5h4.5V14H2zM9.5 9.5H14V14H9.5z" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

pub static STAR: Icon = Icon {
    name: "star",
    view: 16.0,
    body: r#"<path d="M8 1.3l2.1 4.3 4.7.7-3.4 3.3.8 4.7L8 12.1l-4.2 2.2.8-4.7L1.2 6.3l4.7-.7Z" fill="none" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
