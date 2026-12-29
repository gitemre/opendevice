//! Input translation for the iOS backend: pointer gestures, hardware keys,
//! and text, expressed as [`HidRequest`]s on an [`IosHidSession`].
//!
//! Protocol coordinates are normalized to 0..1; iOS's `mainTouchscreen`
//! takes the same fraction in a 16-bit space, so a point maps by scaling to
//! 0..=65535.
//!
//! Pointer frames are forwarded as a real touch: `Down` sends a contact
//! immediately, `Move` updates the contact while held, and `Up` releases it.
//! This keeps the device's reaction at press time instead of synthesizing the
//! whole gesture when the finger lifts. A gesture that never sees `Up` is
//! released when the next `Down` notices it is older than
//! [`GESTURE_TIMEOUT`]. Secondary pointers arriving while a primary gesture is
//! active are ignored (bounded to [`MAX_IGNORED_POINTERS`]) until it ends.
//!
//! Scope enforcement is not repeated here: the runtime drops every frame but
//! `KeyframeReq` and media stats for view-only sessions before it reaches the
//! backend.

use std::time::Duration;

use device_farm_protocol::{
    Frame,
    frame::MAX_TEXT_INPUT_BYTES,
    types::{InputEvent, InputKind, Key},
};
use tokio::time::Instant;

use crate::ios::transport::{HidRequest, IosButton, IosHidSession};

/// A gesture that never sees `Up` is released after this long.
pub const GESTURE_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on tracked ignored secondary pointers.
pub const MAX_IGNORED_POINTERS: usize = 5;
/// Keep the existing timing for moving gestures.
pub const MIN_CONTACT: Duration = Duration::from_millis(20);
/// Bottom home-indicator band (bottom 6.5% of the screen). Apple's CoreDevice
/// virtual `mainTouchscreen` HID does not trigger SpringBoard's bezel home-bar
/// recognizer, so upward drags starting here are translated to Indigo Home /
/// App Switcher button events instead.
pub const BOTTOM_EDGE_START_Y: f32 = 0.935;
/// Minimum upward travel (fraction of screen height) for a bottom-edge drag to
/// count as a Home / App Switcher gesture.
pub const BOTTOM_EDGE_MIN_SWIPE_DY: f32 = 0.06;
/// Holding the pointer steady for at least this long during a bottom-edge
/// upward drag (at any height) opens the App Switcher immediately while still
/// held, without waiting for pointer release.
pub const APP_SWITCHER_HOLD_PAUSE: Duration = Duration::from_millis(220);
/// Small cursor tremor tolerance while holding steady for App Switcher.
const HOLD_JITTER_RADIUS: f32 = 0.025;
/// Gap between the two Indigo Home button presses used to open App Switcher.
const DOUBLE_HOME_GAP: Duration = Duration::from_millis(90);
/// HID usage of the left shift key.
pub const KEY_LEFT_SHIFT: u8 = 0xE1;

/// Translates inbound protocol frames into HID requests for one session.
pub struct IosInput {
    hid: std::sync::Arc<dyn IosHidSession>,
    gesture: GestureState,
    /// Set once a HID request failed or timed out; the channel is unusable
    /// and the session must close it.
    failed: bool,
    /// Screen geometry shared with the video pipeline; read per event so a
    /// rotation mid-session is reflected in the mapping.
    geometry: Option<crate::h264::ScreenGeometry>,
}

/// Gesture state tracked across pointer frames.
#[derive(Debug, Default)]
struct GestureState {
    active: Option<ActiveGesture>,
    ignored: Vec<i32>,
}

/// The primary pointer gesture in progress.
#[derive(Debug)]
struct ActiveGesture {
    pointer_id: i32,
    moved: bool,
    last: (u16, u16),
    started: Instant,
    start_norm: (f32, f32),
    hold_anchor: (f32, f32),
    hold_since: Instant,
    /// `true` once a press starting in the bottom home-indicator strip moved
    /// far enough upward to be handled as a system Home / App Switcher swipe.
    bottom_edge_swipe: bool,
    /// `true` once Home or App Switcher has already been dispatched for this
    /// gesture (mid-drag or on hold timeout), so later moves/up are ignored.
    edge_fired: bool,
}

fn clamp_norm(x: f32, y: f32) -> (f32, f32) {
    let c = |v: f32| if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    (c(x), c(y))
}

fn is_bottom_edge_upward_swipe(start: (f32, f32), current: (f32, f32)) -> bool {
    if start.1 < BOTTOM_EDGE_START_Y {
        return false;
    }
    let dy = start.1 - current.1;
    let dx = (current.0 - start.0).abs();
    dy >= BOTTOM_EDGE_MIN_SWIPE_DY && dy > dx * 1.25
}

impl IosInput {
    /// Wraps a live HID session.
    pub fn new(hid: std::sync::Arc<dyn IosHidSession>) -> Self {
        Self {
            hid,
            gesture: GestureState::default(),
            failed: false,
            geometry: None,
        }
    }

    /// True once a HID request failed or timed out. The caller should close
    /// the session and stop forwarding input.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Maps coordinates against the session's current screen geometry.
    pub fn with_geometry(mut self, geometry: crate::h264::ScreenGeometry) -> Self {
        self.geometry = Some(geometry);
        self
    }

    /// The point in HID space for one normalized protocol coordinate.
    fn point(&self, x: f32, y: f32) -> (u16, u16) {
        match &self.geometry {
            Some(geometry) => normalized_to_hid_in(x, y, geometry.get()),
            None => normalized_to_hid(x, y),
        }
    }

    /// Translates one inbound frame.
    ///
    /// Returns a warning line when the frame was rejected or partially
    /// applied; the session keeps running either way.
    pub async fn handle(&mut self, frame: &Frame) -> Option<String> {
        match frame {
            Frame::InputEvent(event) => self.pointer(event).await,
            Frame::KeyEvent(key) => self.key(*key).await,
            Frame::TextInput(text) => self.text(text).await,
            _ => None,
        }
    }

    /// Deadline at which a held bottom-edge upward drag should fire App
    /// Switcher immediately while the pointer is still down.
    pub fn edge_hold_deadline(&self) -> Option<Instant> {
        let active = self.gesture.active.as_ref()?;
        if active.bottom_edge_swipe && !active.edge_fired {
            Some(active.hold_since + APP_SWITCHER_HOLD_PAUSE)
        } else {
            None
        }
    }

    /// Fires App Switcher if an in-progress bottom-edge upward drag has been
    /// held steady past [`APP_SWITCHER_HOLD_PAUSE`]. Safe to call spuriously.
    pub async fn poll_edge_hold(&mut self) -> Option<String> {
        let should_fire = self.gesture.active.as_ref().is_some_and(|active| {
            active.bottom_edge_swipe
                && !active.edge_fired
                && active.hold_since.elapsed() >= APP_SWITCHER_HOLD_PAUSE
        });
        if !should_fire {
            return None;
        }
        if let Some(active) = self.gesture.active.as_mut() {
            active.edge_fired = true;
        }
        self.app_switcher().await
    }

    /// Closes the HID session, stopping the display stream that backs it.
    pub async fn close(&self) {
        if let Err(error) = self.hid.close().await {
            tracing::warn!(error = %error, "failed to close the iOS HID session");
        }
    }

    async fn send(&mut self, request: HidRequest) -> Option<String> {
        if self.failed {
            return None;
        }
        let result = tokio::time::timeout(
            crate::ios::transport::IOS_OPERATION_TIMEOUT,
            self.hid.send(request),
        )
        .await;
        let error = match result {
            Ok(Ok(())) => return None,
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!(
                "HID request {request:?} timed out after {:?}",
                crate::ios::transport::IOS_OPERATION_TIMEOUT
            ),
        };
        self.failed = true;
        self.gesture = GestureState::default();
        Some(format!("HID input failed: {error}"))
    }

    async fn pointer(&mut self, event: &InputEvent) -> Option<String> {
        let point = self.point(event.x, event.y);
        let norm = clamp_norm(event.x, event.y);
        match event.kind {
            InputKind::Tap => {
                self.send(HidRequest::Tap {
                    x: point.0,
                    y: point.1,
                })
                .await
            }
            InputKind::Down => self.down(event.pointer_id, point, norm).await,
            InputKind::Move => self.movement(event.pointer_id, point, norm).await,
            InputKind::Up => self.up(event.pointer_id, point, norm).await,
            InputKind::Key => {
                Some("pointer input kind Key is unsupported; send a KeyEvent instead".to_string())
            }
        }
    }

    /// Starts a touch immediately so the device reacts at press time.
    async fn down(
        &mut self,
        pointer_id: i32,
        point: (u16, u16),
        norm: (f32, f32),
    ) -> Option<String> {
        let stale = self
            .gesture
            .active
            .as_ref()
            .filter(|active| active.started.elapsed() >= GESTURE_TIMEOUT)
            .map(|active| (active.last, active.bottom_edge_swipe));
        if let Some((last, was_hijacked)) = stale {
            // A gesture that never ended must not leave a contact stuck or
            // block new input.
            self.gesture.active = None;
            self.gesture.ignored.clear();
            if !was_hijacked
                && let Some(warning) = self
                    .send(HidRequest::Release {
                        x: last.0,
                        y: last.1,
                    })
                    .await
            {
                return Some(warning);
            }
        }
        if let Some(active) = &self.gesture.active {
            if active.pointer_id != pointer_id {
                // A second finger must not steal the primary gesture.
                self.push_ignored(pointer_id);
            }
            // A duplicate Down for the active pointer is a no-op.
            return None;
        }
        // Service checks and the first USB write can take longer than an entire
        // mouse click. Count contact time only after the write has completed.
        if let Some(warning) = self
            .send(HidRequest::Contact {
                x: point.0,
                y: point.1,
            })
            .await
        {
            return Some(warning);
        }
        let now = Instant::now();
        self.gesture.active = Some(ActiveGesture {
            pointer_id,
            moved: false,
            last: point,
            started: now,
            start_norm: norm,
            hold_anchor: norm,
            hold_since: now,
            bottom_edge_swipe: false,
            edge_fired: false,
        });
        None
    }

    fn push_ignored(&mut self, pointer_id: i32) {
        if self.gesture.ignored.contains(&pointer_id) {
            return;
        }
        if self.gesture.ignored.len() >= MAX_IGNORED_POINTERS {
            self.gesture.ignored.remove(0);
        }
        self.gesture.ignored.push(pointer_id);
    }

    /// Updates the held contact; the wall already throttles move frames.
    async fn movement(
        &mut self,
        pointer_id: i32,
        point: (u16, u16),
        norm: (f32, f32),
    ) -> Option<String> {
        let Some(active) = self.gesture.active.as_mut() else {
            return None;
        };
        if active.pointer_id != pointer_id {
            return None;
        }

        if active.edge_fired {
            active.last = point;
            return None;
        }

        // Update the steadiness anchor used to tell quick Home flicks apart
        // from drag-up-and-hold App Switcher gestures.
        let move_dx = norm.0 - active.hold_anchor.0;
        let move_dy = norm.1 - active.hold_anchor.1;
        if move_dx * move_dx + move_dy * move_dy >= HOLD_JITTER_RADIUS * HOLD_JITTER_RADIUS {
            active.hold_anchor = norm;
            active.hold_since = Instant::now();
        }

        let mut need_release = None;
        if !active.bottom_edge_swipe && is_bottom_edge_upward_swipe(active.start_norm, norm) {
            active.bottom_edge_swipe = true;
            need_release = Some(active.last);
        }

        if active.bottom_edge_swipe {
            // System home-bar gesture took over; never send Home while the
            // pointer is still held down — holding steady at any height will
            // trigger App Switcher via `poll_edge_hold`, while releasing
            // without holding sends Home.
            active.last = point;
            if let Some(release_at) = need_release {
                return self
                    .send(HidRequest::Release {
                        x: release_at.0,
                        y: release_at.1,
                    })
                    .await;
            }
            return None;
        }

        if active.last == point {
            return None;
        }
        active.moved = true;
        active.last = point;
        self.send(HidRequest::Contact {
            x: point.0,
            y: point.1,
        })
        .await
    }

    async fn up(&mut self, pointer_id: i32, point: (u16, u16), norm: (f32, f32)) -> Option<String> {
        if let Some(index) = self
            .gesture
            .ignored
            .iter()
            .position(|ignored| *ignored == pointer_id)
        {
            // A secondary pointer ends here; it must never produce input.
            self.gesture.ignored.remove(index);
            return None;
        }
        let Some(active) = self.gesture.active.take() else {
            // A stray Up (no matching Down) is dropped.
            return None;
        };
        if active.pointer_id != pointer_id {
            // Not the primary pointer: leave the gesture and the ignored
            // set untouched so the primary can still finish normally.
            self.gesture.active = Some(active);
            return None;
        }
        // The primary gesture is over; ignored secondary pointers are stale.
        self.gesture.ignored.clear();

        // Already dispatched mid-drag (instant Home) or on hold timeout (App
        // Switcher): nothing left to send on release.
        if active.edge_fired {
            return None;
        }

        // Bottom-edge upward swipe → Indigo Home (quick flick) or App Switcher
        // (drag up and hold steady). Also catches ultra-fast flicks that skip
        // intermediate Move frames.
        let fast_flick =
            !active.bottom_edge_swipe && is_bottom_edge_upward_swipe(active.start_norm, norm);
        if active.bottom_edge_swipe || fast_flick {
            if fast_flick
                && let Some(warning) = self
                    .send(HidRequest::Release {
                        x: point.0,
                        y: point.1,
                    })
                    .await
            {
                return Some(warning);
            }
            if active.bottom_edge_swipe && active.hold_since.elapsed() >= APP_SWITCHER_HOLD_PAUSE {
                return self.app_switcher().await;
            }
            return self
                .send(HidRequest::Button {
                    button: IosButton::Home,
                })
                .await;
        }

        // Match explicit taps for clicks, without slowing down swipes or holds.
        let minimum = if active.moved {
            MIN_CONTACT
        } else {
            super::transport::TAP_HOLD
        };
        if active.started.elapsed() < minimum {
            tokio::time::sleep_until(active.started + minimum).await;
        }
        self.send(HidRequest::Release {
            x: point.0,
            y: point.1,
        })
        .await
    }

    async fn key(&mut self, key: Key) -> Option<String> {
        match key {
            Key::Home => {
                self.send(HidRequest::Button {
                    button: IosButton::Home,
                })
                .await
            }
            Key::Power => {
                self.send(HidRequest::Button {
                    button: IosButton::Lock,
                })
                .await
            }
            Key::VolumeUp => {
                self.send(HidRequest::Button {
                    button: IosButton::VolumeUp,
                })
                .await
            }
            Key::VolumeDown => {
                self.send(HidRequest::Button {
                    button: IosButton::VolumeDown,
                })
                .await
            }
            Key::Back => self.back_swipe().await,
            Key::Recents => self.app_switcher().await,
            Key::Menu | Key::Search => Some(format!("iOS has no {key:?} key; ignored")),
        }
    }

    /// Swipes in from the left edge like a finger: a short hold at the edge,
    /// stepped movement, then a short hold before release. The recognizer
    /// cares about the edge origin and the ease-out more than the distance.
    async fn back_swipe(&mut self) -> Option<String> {
        const STEPS: u16 = 10;
        let y = u16::MAX / 2;
        let target = (u32::from(u16::MAX) * 3 / 5) as u16;
        if let Some(warning) = self.send(HidRequest::Contact { x: 0, y }).await {
            return Some(warning);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        for step in 1..=STEPS {
            let x = (u32::from(target) * u32::from(step) / u32::from(STEPS)) as u16;
            if let Some(warning) = self.send(HidRequest::Contact { x, y }).await {
                return Some(warning);
            }
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.send(HidRequest::Release { x: target, y }).await
    }

    /// Opens the iOS multitasking App Switcher via two Indigo Home button
    /// presses (Consumer Page `0x0C / 0x40`). Virtual `mainTouchscreen` HID
    /// swipes from the bottom bezel are ignored by SpringBoard on modern iOS,
    /// whereas double-Home works reliably across apps and Game Mode.
    async fn app_switcher(&mut self) -> Option<String> {
        if let Some(warning) = self
            .send(HidRequest::Button {
                button: IosButton::Home,
            })
            .await
        {
            return Some(warning);
        }
        tokio::time::sleep(DOUBLE_HOME_GAP).await;
        self.send(HidRequest::Button {
            button: IosButton::Home,
        })
        .await
    }

    async fn text(&mut self, text: &str) -> Option<String> {
        if text.is_empty() {
            return Some("text input is empty; ignored".to_string());
        }
        if text.len() > MAX_TEXT_INPUT_BYTES {
            return Some(format!(
                "text input exceeds {MAX_TEXT_INPUT_BYTES} bytes; ignored"
            ));
        }
        let (requests, skipped) = text_key_events(text);
        for request in requests {
            if let Some(warning) = self.send(request).await {
                return Some(warning);
            }
        }
        (skipped > 0).then(|| {
            format!("{skipped} character(s) of the text input are not typeable over HID and were skipped")
        })
    }
}

/// Maps a normalized 0..1 protocol point into iOS's 16-bit touch space.
///
/// Values are clamped; non-finite input maps to the origin.
pub fn normalized_to_hid(x: f32, y: f32) -> (u16, u16) {
    let clamp = |value: f32| {
        if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        }
    };
    (
        (clamp(x) * f32::from(u16::MAX)).round() as u16,
        (clamp(y) * f32::from(u16::MAX)).round() as u16,
    )
}

/// Maps a normalized 0..1 point into iOS's 16-bit touch space for a screen of
/// `geometry` pixels.
///
/// The touchscreen takes fractions of the screen, so the geometry bounds the
/// fraction to the last real pixel (`(extent - 1) / extent`): after a rotation
/// the bound follows the new orientation, and a point at the edge of the
/// viewer's canvas can never target a coordinate past the current screen.
/// Points inside the screen are unchanged. Unknown geometry (`0`/`1` pixels)
/// falls back to the plain normalized mapping.
pub fn normalized_to_hid_in(x: f32, y: f32, geometry: (u32, u32)) -> (u16, u16) {
    let (width, height) = geometry;
    if width < 2 || height < 2 {
        return normalized_to_hid(x, y);
    }
    let axis = |value: f32, extent: u32| {
        let value = if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        };
        let last_pixel = (extent - 1) as f32 / extent as f32;
        (value.min(last_pixel) * f32::from(u16::MAX)).round() as u16
    };
    (axis(x, width), axis(y, height))
}

/// Expands text into the exact keyboard requests to type it, plus a count of
/// characters that have no HID keyboard usage (non-ASCII).
pub fn text_key_events(text: &str) -> (Vec<HidRequest>, usize) {
    let mut requests = Vec::new();
    let mut skipped = 0;
    for ch in text.chars() {
        let Some((usage, shifted)) = ascii_to_hid(ch) else {
            skipped += 1;
            continue;
        };
        if shifted {
            requests.push(HidRequest::Key {
                usage: KEY_LEFT_SHIFT,
                down: true,
            });
        }
        requests.push(HidRequest::Key { usage, down: true });
        requests.push(HidRequest::Key { usage, down: false });
        if shifted {
            requests.push(HidRequest::Key {
                usage: KEY_LEFT_SHIFT,
                down: false,
            });
        }
    }
    (requests, skipped)
}

/// US-layout HID keyboard usage for one character, and whether Shift is
/// required to produce it.
pub fn ascii_to_hid(ch: char) -> Option<(u8, bool)> {
    let (usage, shifted) = match ch {
        'a'..='z' => (0x04 + (ch as u8 - b'a'), false),
        'A'..='Z' => (0x04 + (ch as u8 - b'A'), true),
        '1'..='9' => (0x1E + (ch as u8 - b'1'), false),
        '0' => (0x27, false),
        '\n' | '\r' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        _ => return None,
    };
    Some((usage, shifted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ios::transport::{IosCall, IosTransport, MockTransport};
    use device_farm_protocol::types::InputEvent;

    fn pointer(kind: InputKind, x: f32, y: f32, pointer_id: i32) -> Frame {
        Frame::InputEvent(InputEvent {
            kind,
            x,
            y,
            pointer_id,
        })
    }

    async fn input() -> (IosInput, MockTransport) {
        let mock = MockTransport::new();
        let display = mock.open_display().await.expect("mock display");
        let hid = display.open_hid().await.expect("mock HID session");
        (IosInput::new(hid), mock)
    }

    fn hid_calls(mock: &MockTransport) -> Vec<HidRequest> {
        mock.calls()
            .into_iter()
            .filter_map(|call| match call {
                IosCall::Hid(request) => Some(request),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn short_press_sends_contact_then_release() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.5, -1)).await;
        input.handle(&pointer(InputKind::Up, 0.5, 0.5, -1)).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Contact { x: 32768, y: 32768 },
                HidRequest::Release { x: 32768, y: 32768 },
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_write_latency_does_not_count_toward_the_tap() {
        struct SlowContact;
        impl IosHidSession for SlowContact {
            fn send(&self, request: HidRequest) -> crate::ios::TransportFuture<'_, ()> {
                Box::pin(async move {
                    if matches!(request, HidRequest::Contact { .. }) {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                    Ok(())
                })
            }
            fn close(&self) -> crate::ios::TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        let mut input = IosInput::new(std::sync::Arc::new(SlowContact));
        for wait in [0, 30] {
            tokio::time::advance(Duration::from_secs(wait)).await;
            input.handle(&pointer(InputKind::Down, 0.5, 0.5, -1)).await;
            let sent = Instant::now();
            input.handle(&pointer(InputKind::Up, 0.5, 0.5, -1)).await;
            assert_eq!(sent.elapsed(), Duration::from_millis(50));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quick_drag_keeps_its_existing_release_timing() {
        let (mut input, _) = input().await;
        let start = Instant::now();
        for (kind, x) in [
            (InputKind::Down, 0.2),
            (InputKind::Move, 0.4),
            (InputKind::Up, 0.5),
        ] {
            input.handle(&pointer(kind, x, 0.5, -1)).await;
        }
        assert_eq!(start.elapsed(), MIN_CONTACT);
    }

    #[tokio::test]
    async fn move_updates_the_held_contact() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.5, -1)).await;
        input
            .handle(&pointer(InputKind::Move, 0.501, 0.5, -1))
            .await;
        input.handle(&pointer(InputKind::Up, 0.501, 0.5, -1)).await;
        let calls = hid_calls(&mock);
        assert_eq!(calls.len(), 3);
        assert!(matches!(
            calls[0],
            HidRequest::Contact { x: 32768, y: 32768 }
        ));
        assert!(matches!(calls[1], HidRequest::Contact { .. }));
        assert!(matches!(calls[2], HidRequest::Release { .. }));
    }

    #[tokio::test]
    async fn moved_press_sends_contact_updates_and_release() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.2, 0.5, -1)).await;
        input.handle(&pointer(InputKind::Move, 0.6, 0.5, -1)).await;
        input.handle(&pointer(InputKind::Up, 0.6, 0.5, -1)).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Contact { x: 13107, y: 32768 },
                HidRequest::Contact { x: 39321, y: 32768 },
                HidRequest::Release { x: 39321, y: 32768 },
            ]
        );
    }

    #[tokio::test]
    async fn held_press_stays_contacted_until_release() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.5, -1)).await;
        input.gesture.active.as_mut().unwrap().started =
            Instant::now() - Duration::from_millis(600);
        input.handle(&pointer(InputKind::Up, 0.5, 0.5, -1)).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Contact { x: 32768, y: 32768 },
                HidRequest::Release { x: 32768, y: 32768 },
            ]
        );
    }

    #[tokio::test]
    async fn stale_gesture_is_released_before_the_next_press() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.2, 0.2, 1)).await;
        input.gesture.active.as_mut().unwrap().started =
            Instant::now() - GESTURE_TIMEOUT - Duration::from_millis(100);
        input.handle(&pointer(InputKind::Down, 0.8, 0.8, 2)).await;
        assert_eq!(
            input.gesture.active.as_ref().unwrap().pointer_id,
            2,
            "the stale gesture must be replaced"
        );
        assert!(input.gesture.ignored.is_empty());
        input.handle(&pointer(InputKind::Up, 0.8, 0.8, 2)).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Contact { x: 13107, y: 13107 },
                HidRequest::Release { x: 13107, y: 13107 },
                HidRequest::Contact { x: 52428, y: 52428 },
                HidRequest::Release { x: 52428, y: 52428 },
            ]
        );
    }

    #[tokio::test]
    async fn secondary_pointer_never_produces_input() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.2, 0.2, 1)).await;
        input.handle(&pointer(InputKind::Down, 0.8, 0.8, 2)).await;
        input.handle(&pointer(InputKind::Up, 0.2, 0.2, 1)).await;
        input.handle(&pointer(InputKind::Up, 0.8, 0.8, 2)).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Contact { x: 13107, y: 13107 },
                HidRequest::Release { x: 13107, y: 13107 },
            ],
            "only the primary pointer may produce input"
        );
    }

    #[tokio::test]
    async fn ignored_pointer_set_is_bounded_and_cleared_on_gesture_end() {
        let (mut input, _mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.5, 0)).await;
        for pointer_id in 1..=10 {
            input
                .handle(&pointer(InputKind::Down, 0.5, 0.5, pointer_id))
                .await;
        }
        assert_eq!(input.gesture.ignored.len(), MAX_IGNORED_POINTERS);
        input.handle(&pointer(InputKind::Up, 0.5, 0.5, 0)).await;
        assert!(input.gesture.ignored.is_empty());
    }

    #[tokio::test]
    async fn stray_up_without_down_is_dropped() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Up, 0.5, 0.5, 7)).await;
        assert!(hid_calls(&mock).is_empty());
    }

    #[tokio::test]
    async fn failed_hid_request_marks_input_failed() {
        let mock = MockTransport::new().fail_hid_send("HID channel wedged");
        let display = mock.open_display().await.expect("mock display");
        let hid = display.open_hid().await.expect("mock HID session");
        let mut input = IosInput::new(hid);
        let warning = input
            .handle(&pointer(InputKind::Tap, 0.5, 0.5, -1))
            .await
            .expect("a failure warning");
        assert!(warning.contains("HID channel wedged"), "{warning}");
        assert!(input.failed());
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_hid_request_times_out_and_marks_input_failed() {
        let mock = MockTransport::new().hang_hid();
        let display = mock.open_display().await.expect("mock display");
        let hid = display.open_hid().await.expect("mock HID session");
        let mut input = IosInput::new(hid);

        let warning = input
            .handle(&pointer(InputKind::Tap, 0.5, 0.5, -1))
            .await
            .expect("a timeout warning");
        assert!(warning.contains("timed out"), "{warning}");
        assert!(input.failed());

        // The session stays responsive: later frames are dropped without
        // touching the wedged HID channel again.
        assert_eq!(
            input.handle(&pointer(InputKind::Tap, 0.5, 0.5, -1)).await,
            None
        );

        // Closing releases the HID session (and, on the real transport, the
        // display stream and virtual keyboard).
        input.close().await;
        assert!(mock.calls().contains(&IosCall::CloseHid));
        assert!(hid_calls(&mock).is_empty());
    }

    #[tokio::test]
    async fn text_expands_to_exact_key_events() {
        let (mut input, mock) = input().await;
        input.handle(&Frame::text_input("aB1")).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Key {
                    usage: 0x04,
                    down: true
                },
                HidRequest::Key {
                    usage: 0x04,
                    down: false
                },
                HidRequest::Key {
                    usage: KEY_LEFT_SHIFT,
                    down: true
                },
                HidRequest::Key {
                    usage: 0x05,
                    down: true
                },
                HidRequest::Key {
                    usage: 0x05,
                    down: false
                },
                HidRequest::Key {
                    usage: KEY_LEFT_SHIFT,
                    down: false
                },
                HidRequest::Key {
                    usage: 0x1E,
                    down: true
                },
                HidRequest::Key {
                    usage: 0x1E,
                    down: false
                },
            ]
        );
    }

    #[tokio::test]
    async fn text_skips_untypeable_characters_with_a_warning() {
        let (mut input, mock) = input().await;
        let warning = input.handle(&Frame::text_input("héllo")).await;
        assert!(
            warning
                .as_deref()
                .is_some_and(|line| line.contains("1 character")),
            "{warning:?}"
        );
        // h, l, l, o: two key events each, é skipped.
        assert_eq!(hid_calls(&mock).len(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn back_key_is_a_stepped_left_edge_swipe() {
        let (mut input, mock) = input().await;
        input.handle(&Frame::key(Key::Back)).await;
        let calls = hid_calls(&mock);
        // Contact at the edge + ten steps + release.
        assert_eq!(calls.len(), 12, "{calls:?}");
        assert_eq!(calls.first(), Some(&HidRequest::Contact { x: 0, y: 32767 }));
        assert_eq!(
            calls.last(),
            Some(&HidRequest::Release { x: 39321, y: 32767 })
        );
        assert!(
            calls[1..calls.len() - 1]
                .iter()
                .all(|call| matches!(call, HidRequest::Contact { .. })),
            "{calls:?}"
        );
        let xs: Vec<u16> = calls
            .iter()
            .filter_map(|call| match call {
                HidRequest::Contact { x, .. } | HidRequest::Release { x, .. } => Some(*x),
                _ => None,
            })
            .collect();
        assert!(
            xs.windows(2).all(|pair| pair[0] <= pair[1]),
            "x must move monotonically right: {xs:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn recents_key_sends_double_home_for_app_switcher() {
        let (mut input, mock) = input().await;
        assert_eq!(input.handle(&Frame::key(Key::Recents)).await, None);
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Button {
                    button: IosButton::Home
                },
                HidRequest::Button {
                    button: IosButton::Home
                },
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bottom_edge_high_drag_and_hold_opens_app_switcher_not_home() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.98, 0)).await;
        tokio::time::advance(Duration::from_millis(20)).await;
        // Drag far up (35% of screen) and keep holding without releasing:
        // must NOT fire Home prematurely; holding steady opens App Switcher.
        input.handle(&pointer(InputKind::Move, 0.5, 0.63, 0)).await;
        assert!(
            hid_calls(&mock)
                .iter()
                .all(|c| !matches!(c, HidRequest::Button { .. })),
            "must not send Home while pointer is still held down"
        );
        assert!(input.edge_hold_deadline().is_some());

        tokio::time::advance(Duration::from_millis(230)).await;
        assert_eq!(input.poll_edge_hold().await, None);
        assert!(input.edge_hold_deadline().is_none());

        let buttons: Vec<_> = hid_calls(&mock)
            .into_iter()
            .filter(|c| matches!(c, HidRequest::Button { .. }))
            .collect();
        assert_eq!(
            buttons,
            vec![
                HidRequest::Button {
                    button: IosButton::Home
                },
                HidRequest::Button {
                    button: IosButton::Home
                },
            ],
            "holding steady at any height after dragging up should open App Switcher"
        );
        // Releasing afterwards must not send a third Home press.
        let count_before_up = hid_calls(&mock).len();
        input.handle(&pointer(InputKind::Up, 0.5, 0.63, 0)).await;
        assert_eq!(hid_calls(&mock).len(), count_before_up);
    }

    #[tokio::test(start_paused = true)]
    async fn bottom_edge_short_quick_swipe_up_triggers_home_on_release() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.98, 0)).await;
        tokio::time::advance(Duration::from_millis(20)).await;
        // Above 6% swipe threshold, below 20% instant threshold.
        input.handle(&pointer(InputKind::Move, 0.5, 0.86, 0)).await;
        assert!(
            hid_calls(&mock)
                .iter()
                .all(|c| !matches!(c, HidRequest::Button { .. }))
        );
        tokio::time::advance(Duration::from_millis(20)).await;
        input.handle(&pointer(InputKind::Up, 0.5, 0.85, 0)).await;

        let calls = hid_calls(&mock);
        assert_eq!(
            calls.last(),
            Some(&HidRequest::Button {
                button: IosButton::Home
            }),
            "quick upward swipe from bottom edge should go Home: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| matches!(c, HidRequest::Button { .. }))
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bottom_edge_swipe_up_and_hold_fires_app_switcher_before_release() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.98, 0)).await;
        tokio::time::advance(Duration::from_millis(30)).await;
        // Drag up 12% (between 6% and 20%) and pause while still holding.
        input.handle(&pointer(InputKind::Move, 0.5, 0.86, 0)).await;
        assert!(input.edge_hold_deadline().is_some());

        tokio::time::advance(Duration::from_millis(230)).await;
        assert_eq!(input.poll_edge_hold().await, None);
        assert!(input.edge_hold_deadline().is_none());

        let buttons: Vec<_> = hid_calls(&mock)
            .into_iter()
            .filter(|c| matches!(c, HidRequest::Button { .. }))
            .collect();
        assert_eq!(
            buttons,
            vec![
                HidRequest::Button {
                    button: IosButton::Home
                },
                HidRequest::Button {
                    button: IosButton::Home
                },
            ],
            "holding steady mid-drag should open App Switcher before Up"
        );
        // Releasing afterwards must not send a third Home press.
        let total = hid_calls(&mock).len();
        input.handle(&pointer(InputKind::Up, 0.5, 0.86, 0)).await;
        assert_eq!(hid_calls(&mock).len(), total);
    }

    #[tokio::test(start_paused = true)]
    async fn normal_mid_screen_scroll_does_not_trigger_home() {
        let (mut input, mock) = input().await;
        input.handle(&pointer(InputKind::Down, 0.5, 0.80, 0)).await;
        tokio::time::advance(Duration::from_millis(20)).await;
        input.handle(&pointer(InputKind::Move, 0.5, 0.40, 0)).await;
        tokio::time::advance(Duration::from_millis(20)).await;
        input.handle(&pointer(InputKind::Up, 0.5, 0.30, 0)).await;

        assert!(
            hid_calls(&mock)
                .iter()
                .all(|c| !matches!(c, HidRequest::Button { .. })),
            "normal upward scroll starting above the home bar must stay a touchscreen drag"
        );
    }

    #[tokio::test]
    async fn tap_mapping_follows_a_geometry_change() {
        let mock = MockTransport::new();
        let display = mock.open_display().await.expect("mock display");
        let hid = display.open_hid().await.expect("mock HID session");
        let geometry = crate::h264::ScreenGeometry::new(390, 844);
        let mut input = IosInput::new(hid).with_geometry(geometry.clone());
        input.handle(&pointer(InputKind::Tap, 1.0, 1.0, -1)).await;
        geometry.set(844, 390);
        input.handle(&pointer(InputKind::Tap, 1.0, 1.0, -1)).await;
        assert_eq!(
            hid_calls(&mock),
            vec![
                HidRequest::Tap { x: 65367, y: 65457 },
                HidRequest::Tap { x: 65457, y: 65367 },
            ],
            "the second tap must use the rotated screen bounds"
        );
    }

    #[test]
    fn normalized_coordinates_clamp_and_handle_nan() {
        assert_eq!(normalized_to_hid(-1.0, 2.0), (0, 65535));
        assert_eq!(normalized_to_hid(f32::NAN, f32::INFINITY), (0, 65535));
        assert_eq!(normalized_to_hid(0.0, 0.0), (0, 0));
        assert_eq!(normalized_to_hid(1.0, 1.0), (65535, 65535));
    }

    #[test]
    fn normalized_to_hid_in_keeps_points_inside_the_geometry() {
        // Interior points are unchanged by the geometry.
        assert_eq!(
            normalized_to_hid_in(0.5, 0.5, (390, 844)),
            normalized_to_hid(0.5, 0.5)
        );
        // 1.0 is clamped to the start of the last pixel, whose fraction
        // depends on the screen size (and so on the orientation).
        assert_eq!(normalized_to_hid_in(1.0, 1.0, (390, 844)), (65367, 65457));
        assert_eq!(normalized_to_hid_in(1.0, 1.0, (844, 390)), (65457, 65367));
        // Unknown geometry keeps the plain normalized mapping.
        for unknown in [(0, 0), (1, 1)] {
            assert_eq!(
                normalized_to_hid_in(1.0, 1.0, unknown),
                normalized_to_hid(1.0, 1.0)
            );
        }
    }
}
