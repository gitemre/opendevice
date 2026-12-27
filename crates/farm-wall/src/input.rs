//! Pure input logic for the wall's control mode.
//!
//! The Rune handlers in `main.rs` feed pointer gestures and key presses into
//! this module; it turns them into `device-farm-protocol` frames and
//! normalizes coordinates into the drawn video rect. The network side lives in
//! `preview.rs`. Everything here is side-effect free so it can be unit tested.

use device_farm_protocol::{Frame, InputKind, Key, frame::MAX_TEXT_INPUT_BYTES};

/// Minimum time between move frames while dragging.
const MOVE_INTERVAL: f64 = 0.016;
/// Minimum normalized travel before another move frame is sent.
const MOVE_STEP: f32 = 0.004;

/// A point in an element's layout points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

/// The rectangle a video is drawn in, in element points (letterboxed like
/// `SurfaceFit::Fit`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Bottom-edge gesture assist band (home indicator strip on edge-to-edge
/// phones): starting a press in the bottom 2.5% snaps the initial `Down` to
/// the true edge `y = 1.0` so dragging upward triggers App Switcher / Home
/// reliably with a desktop mouse.
const BOTTOM_EDGE_SNAP_Y: f32 = 0.975;

/// Computes `(scale_x, scale_y)` to crop right/bottom encoder macroblock
/// padding when a video decoder emits a frame slightly larger than the
/// device's advertised display geometry (for example, iOS CoreDevice HEVC
/// sends 1184×2576 for a 1170×2532 iPhone 12 screen).
///
/// Only crops when `coded >= content` on both axes and the pad is within 5%
/// of `content` so orientation transitions never crop active UI.
pub fn screen_crop_scale(content: Option<(u32, u32)>, coded: Option<(u32, u32)>) -> (f32, f32) {
    let (Some((cw, ch)), Some((fw, fh))) = (content, coded) else {
        return (1.0, 1.0);
    };
    if cw == 0 || ch == 0 || fw < cw || fh < ch || (fw == cw && fh == ch) {
        return (1.0, 1.0);
    }
    let pad_x = u64::from(fw - cw);
    let pad_y = u64::from(fh - ch);
    if pad_x * 20 > u64::from(cw) || pad_y * 20 > u64::from(ch) {
        return (1.0, 1.0);
    }
    (fw as f32 / cw as f32, fh as f32 / ch as f32)
}

/// The drawn video rect inside a `w`×`h` element for a `screen`-pixel device,
/// letterboxed like `SurfaceFit::Fit`. Without a known screen size the whole
/// element is used.
pub fn fit_rect(w: f32, h: f32, screen: Option<(u32, u32)>) -> Rect {
    let full = Rect {
        x: 0.0,
        y: 0.0,
        w: w.max(0.0),
        h: h.max(0.0),
    };
    let Some((sw, sh)) = screen else { return full };
    if sw == 0 || sh == 0 || w <= 0.0 || h <= 0.0 {
        return full;
    }
    let aspect = sw as f32 / sh as f32;
    if w / h > aspect {
        // Pillarboxed: full height, narrower width.
        let vw = h * aspect;
        Rect {
            x: (w - vw) / 2.0,
            y: 0.0,
            w: vw,
            h,
        }
    } else {
        // Letterboxed: full width, shorter height.
        let vh = w / aspect;
        Rect {
            x: 0.0,
            y: (h - vh) / 2.0,
            w,
            h: vh,
        }
    }
}

/// A point in element points -> normalized device coordinates, clamped to
/// `0..1` (points in the letterbox margins land on the nearest edge).
pub fn normalize(p: Point, rect: Rect) -> (f32, f32) {
    let x = if rect.w > 0.0 {
        (p.x - rect.x) / rect.w
    } else {
        0.0
    };
    let y = if rect.h > 0.0 {
        (p.y - rect.y) / rect.h
    } else {
        0.0
    };
    (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))
}

/// Classifies one pointer gesture into protocol frames.
///
/// Frames are emitted in real time: `Down` on press, throttled `Move`s while
/// held, and `Up` on release. The device reacts when the finger lands, not
/// when it lifts; a tap is just a Down/Up pair and a hold is a Down that stays
/// down, so no gesture has to be buffered until release.
#[derive(Debug, Default)]
pub struct Gesture {
    press: Option<Press>,
}

#[derive(Debug)]
struct Press {
    rect: Rect,
    last: Point,
    last_move_at: f64,
    last_sent: (f32, f32),
}

impl Gesture {
    /// The pointer went down at `p`: the touch starts immediately. A second
    /// down without an up first releases the old contact, so the device never
    /// sees two downs in a row.
    pub fn down(&mut self, p: Point, now: f64, rect: Rect) -> Vec<Frame> {
        let mut frames = self.cancel();
        let (x, raw_y) = normalize(p, rect);
        let y = if raw_y >= BOTTOM_EDGE_SNAP_Y {
            1.0
        } else {
            raw_y
        };
        self.press = Some(Press {
            rect,
            last: p,
            last_move_at: now,
            last_sent: (x, y),
        });
        frames.push(Frame::input(x, y, InputKind::Down));
        frames
    }

    /// The pointer moved while held. The drawn rect is refreshed every phase:
    /// the tile can resize (a Dev panel opens) while the finger is down.
    pub fn moved(&mut self, p: Point, now: f64, rect: Rect) -> Vec<Frame> {
        let Some(press) = self.press.as_mut() else {
            return Vec::new();
        };
        press.rect = rect;
        press.last = p;
        move_frame(press, p, now).into_iter().collect()
    }

    /// The pointer was released.
    pub fn up(&mut self, p: Point, _now: f64, rect: Rect) -> Vec<Frame> {
        let Some(mut press) = self.press.take() else {
            return Vec::new();
        };
        press.rect = rect;
        let (x, y) = normalize(p, press.rect);
        vec![Frame::input(x, y, InputKind::Up)]
    }

    /// The gesture was cancelled (Escape, focus loss, unmount): release the
    /// touch at its last position.
    pub fn cancel(&mut self) -> Vec<Frame> {
        let Some(press) = self.press.take() else {
            return Vec::new();
        };
        let (x, y) = normalize(press.last, press.rect);
        vec![Frame::input(x, y, InputKind::Up)]
    }

    /// Current normalized `(x, y)` contact position while pressed (used to
    /// draw the live touch indicator dot when Android `Show taps` is enabled).
    pub fn active_norm(&self) -> Option<(f32, f32)> {
        self.press
            .as_ref()
            .map(|press| normalize(press.last, press.rect))
    }
}

fn move_frame(press: &mut Press, p: Point, now: f64) -> Option<Frame> {
    let (x, y) = normalize(p, press.rect);
    let dx = x - press.last_sent.0;
    let dy = y - press.last_sent.1;
    let far = dx * dx + dy * dy >= MOVE_STEP * MOVE_STEP;
    if !far || now - press.last_move_at < MOVE_INTERVAL {
        return None;
    }
    press.last_move_at = now;
    press.last_sent = (x, y);
    Some(Frame::input(x, y, InputKind::Move))
}

/// The key row's buttons, in display order: label and the key it sends.
#[cfg(test)]
pub const KEYS: [(&str, Key); 6] = [
    ("Back", Key::Back),
    ("Home", Key::Home),
    ("Recents", Key::Recents),
    ("Vol-", Key::VolumeDown),
    ("Vol+", Key::VolumeUp),
    ("Power", Key::Power),
];

/// The frame for a key-row button.
pub fn key_frame(key: Key) -> Frame {
    Frame::key(key)
}

/// A text-input frame, or `None` when the protocol would reject the text
/// (empty, over the byte cap, or containing a NUL). Line breaks become spaces:
/// the field is single-line and the Android injector rejects them.
pub fn text_frame(text: &str) -> Option<Frame> {
    let text = text.replace(['\r', '\n'], " ");
    if text.is_empty() || text.len() > MAX_TEXT_INPUT_BYTES || text.contains('\0') {
        return None;
    }
    Some(Frame::text_input(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 100.0,
        }
    }

    fn encoded(frames: Vec<Frame>) -> Vec<Vec<u8>> {
        frames.iter().map(Frame::encode).collect()
    }

    #[test]
    fn fit_rect_letterboxes_and_pillarboxes() {
        // Portrait device in a wide element: pillarboxed, full height.
        assert_eq!(
            fit_rect(400.0, 400.0, Some((720, 1280))),
            Rect {
                x: 87.5,
                y: 0.0,
                w: 225.0,
                h: 400.0
            }
        );
        // Landscape device in a tall element: letterboxed, full width.
        assert_eq!(
            fit_rect(200.0, 200.0, Some((1280, 720))),
            Rect {
                x: 0.0,
                y: 43.75,
                w: 200.0,
                h: 112.5
            }
        );
        // A matching aspect ratio fills the element.
        assert_eq!(
            fit_rect(100.0, 50.0, Some((720, 360))),
            rect_of(100.0, 50.0)
        );
        // Without a screen size (no StreamInfo yet) the whole element is used.
        assert_eq!(fit_rect(100.0, 50.0, None), rect_of(100.0, 50.0));
        // Degenerate inputs fall back to the element.
        assert_eq!(fit_rect(100.0, 50.0, Some((0, 0))), rect_of(100.0, 50.0));
        assert_eq!(fit_rect(0.0, 50.0, Some((720, 1280))), rect_of(0.0, 50.0));
    }

    fn rect_of(w: f32, h: f32) -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        }
    }

    #[test]
    fn normalize_maps_into_the_rect_and_clamps() {
        let r = Rect {
            x: 10.0,
            y: 20.0,
            w: 100.0,
            h: 50.0,
        };
        assert_eq!(normalize(Point { x: 10.0, y: 20.0 }, r), (0.0, 0.0));
        assert_eq!(normalize(Point { x: 110.0, y: 70.0 }, r), (1.0, 1.0));
        assert_eq!(normalize(Point { x: 60.0, y: 45.0 }, r), (0.5, 0.5));
        // Outside the video (letterbox margin) clamps to the edge.
        assert_eq!(normalize(Point { x: 5.0, y: 0.0 }, r), (0.0, 0.0));
        assert_eq!(normalize(Point { x: 500.0, y: 500.0 }, r), (1.0, 1.0));
        // A zero-sized rect is the origin.
        assert_eq!(
            normalize(Point { x: 5.0, y: 5.0 }, rect_of(0.0, 0.0)),
            (0.0, 0.0)
        );
    }

    #[test]
    fn a_short_press_sends_down_then_up() {
        let mut g = Gesture::default();
        assert_eq!(
            encoded(g.down(Point { x: 20.0, y: 40.0 }, 1.0, rect())),
            vec![Frame::input(0.1, 0.4, InputKind::Down).encode()]
        );
        assert_eq!(
            encoded(g.up(Point { x: 21.0, y: 41.0 }, 1.2, rect())),
            vec![Frame::input(0.105, 0.41, InputKind::Up).encode()]
        );
        assert!(g.press.is_none());
    }

    #[test]
    fn moves_are_throttled_by_time_and_distance() {
        let mut g = Gesture::default();
        g.down(Point { x: 20.0, y: 20.0 }, 1.0, rect());
        // Far enough, but too soon after the press.
        assert!(
            g.moved(Point { x: 40.0, y: 20.0 }, 1.005, rect())
                .is_empty()
        );
        // Far enough and late enough.
        assert_eq!(
            encoded(g.moved(Point { x: 40.0, y: 20.0 }, 1.03, rect())),
            vec![Frame::input(0.2, 0.2, InputKind::Move).encode()]
        );
        // Late enough, but the same position.
        assert!(g.moved(Point { x: 40.0, y: 20.0 }, 1.05, rect()).is_empty());
        // Tiny travel is dropped even when late.
        assert!(g.moved(Point { x: 40.5, y: 20.0 }, 1.1, rect()).is_empty());
        assert_eq!(
            encoded(g.up(Point { x: 60.0, y: 30.0 }, 1.2, rect())),
            vec![Frame::input(0.3, 0.3, InputKind::Up).encode()]
        );
    }

    #[test]
    fn a_second_down_releases_the_first_contact() {
        let mut g = Gesture::default();
        g.down(Point { x: 20.0, y: 20.0 }, 1.0, rect());
        let frames = g.down(Point { x: 80.0, y: 50.0 }, 1.1, rect());
        assert_eq!(
            encoded(frames),
            vec![
                Frame::input(0.1, 0.2, InputKind::Up).encode(),
                Frame::input(0.4, 0.5, InputKind::Down).encode(),
            ]
        );
    }

    #[test]
    fn cancel_releases_the_touch_at_its_last_position() {
        let mut g = Gesture::default();
        assert!(g.cancel().is_empty());
        g.down(Point { x: 10.0, y: 10.0 }, 1.0, rect());
        g.moved(Point { x: 40.0, y: 10.0 }, 1.05, rect());
        assert_eq!(
            encoded(g.cancel()),
            vec![Frame::input(0.2, 0.1, InputKind::Up).encode()]
        );
        assert!(g.press.is_none());
    }

    #[test]
    fn keys_map_to_their_wire_codes() {
        for (label, key) in KEYS {
            assert!(!label.is_empty());
            assert_eq!(Frame::key(key).encode(), vec![0x82, key.as_u8()], "{label}");
        }
        let labels: Vec<&str> = KEYS.iter().map(|(label, _)| *label).collect();
        assert_eq!(labels, ["Back", "Home", "Recents", "Vol-", "Vol+", "Power"]);
    }

    #[test]
    fn text_frames_reject_what_the_protocol_rejects() {
        assert!(text_frame("").is_none());
        assert!(text_frame("a\0b").is_none());
        let long = "x".repeat(MAX_TEXT_INPUT_BYTES + 1);
        assert!(text_frame(&long).is_none());
        assert_eq!(
            text_frame("hello wörld").map(|f| f.encode()),
            Some(Frame::text_input("hello wörld").encode())
        );
        // Line breaks become spaces for the single-line injector.
        assert_eq!(
            text_frame("a\nb\r\nc").map(|f| f.encode()),
            Some(Frame::text_input("a b  c").encode())
        );
    }

    #[test]
    fn screen_crop_scale_crops_small_right_bottom_encoder_padding() {
        let (sx, sy) = screen_crop_scale(Some((1170, 2532)), Some((1184, 2576)));
        assert!((sx - 1184.0 / 1170.0).abs() < 1e-6);
        assert!((sy - 2576.0 / 2532.0).abs() < 1e-6);
        // Exact match or mismatched orientation returns identity.
        assert_eq!(
            screen_crop_scale(Some((1170, 2532)), Some((1170, 2532))),
            (1.0, 1.0)
        );
        assert_eq!(
            screen_crop_scale(Some((1170, 2532)), Some((2576, 1184))),
            (1.0, 1.0)
        );
        assert_eq!(
            screen_crop_scale(Some((1170, 2532)), Some((1400, 2576))),
            (1.0, 1.0)
        );
    }

    #[test]
    fn bottom_edge_press_snaps_to_true_edge_for_home_bar_swipe() {
        let mut g = Gesture::default();
        // Press near the bottom home indicator snaps to y = 1.0.
        assert_eq!(
            encoded(g.down(Point { x: 100.0, y: 98.5 }, 1.0, rect())),
            vec![Frame::input(0.5, 1.0, InputKind::Down).encode()]
        );
        // Press on dock icons above the home indicator stays exact.
        let mut g2 = Gesture::default();
        assert_eq!(
            encoded(g2.down(Point { x: 100.0, y: 92.0 }, 1.0, rect())),
            vec![Frame::input(0.5, 0.92, InputKind::Down).encode()]
        );
    }
}
