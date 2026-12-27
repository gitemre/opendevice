//! Input injection abstraction. Host prototype shells out to `adb`; the
//! Android path will call Kotlin/JNI instead.

use std::{
    collections::HashSet,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use device_farm_protocol::{
    frame::{MAX_TEXT_INPUT_BYTES, is_valid_bundle_id},
    types::{AppAction, InputEvent, InputKind, Key},
};

/// Movement below this many device pixels is a tap, not a drag.
const TAP_SLOP_PX: u32 = 8;
/// Duration passed to `adb shell input swipe` for a drag.
const SWIPE_DURATION_MS: u32 = 120;
/// A gesture that never saw Up is abandoned after this long.
const GESTURE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct Drag {
    pointer_id: i32,
    from: (u32, u32),
    started: Instant,
}

#[derive(Debug, Default)]
struct GestureState {
    active: Option<Drag>,
    ignored: HashSet<i32>,
}

/// Injects normalized viewer input into the device.
pub trait InputInjector: Send + Sync {
    fn inject(&self, event: &InputEvent) -> Result<()>;
    fn inject_key(&self, key: Key) -> Result<()>;
    /// Type text into the focused field (default backend does not support it).
    fn inject_text(&self, _text: &str) -> Result<()> {
        bail!("text input is not supported by this input backend")
    }
    /// Launch or terminate an app by bundle ID (default backend does not support it).
    fn inject_app(&self, _action: AppAction, _bundle_id: &str) -> Result<()> {
        bail!("app control is not supported by this input backend")
    }
    /// Drop any in-flight gesture (session release / reconnect).
    fn cancel_gesture(&self) {}
}

/// Host implementation: `adb shell input tap|swipe|keyevent`.
#[derive(Debug)]
pub struct AdbInputInjector {
    pub adb: String,
    pub serial: Option<String>,
    pub screen_width: u32,
    pub screen_height: u32,
    gestures: Mutex<GestureState>,
}

impl AdbInputInjector {
    pub fn new(serial: Option<String>, screen_width: u32, screen_height: u32) -> Self {
        Self {
            adb: "adb".to_string(),
            serial,
            screen_width,
            screen_height,
            gestures: Mutex::new(GestureState::default()),
        }
    }

    fn lock_gestures(&self) -> std::sync::MutexGuard<'_, GestureState> {
        self.gestures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Drop any in-flight gesture (session release / reconnect).
    pub fn cancel_gesture(&self) {
        let mut state = self.lock_gestures();
        state.active = None;
        state.ignored.clear();
    }

    /// Map normalized coordinates to device pixels (last valid pixel).
    fn point(&self, event: &InputEvent) -> (u32, u32) {
        let width = self.screen_width.saturating_sub(1) as f32;
        let height = self.screen_height.saturating_sub(1) as f32;
        (
            (event.x.clamp(0.0, 1.0) * width).round() as u32,
            (event.y.clamp(0.0, 1.0) * height).round() as u32,
        )
    }

    fn base_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(serial) = &self.serial {
            args.push("-s".to_string());
            args.push(serial.clone());
        }
        args.push("shell".to_string());
        args
    }

    fn tap_command(&self, x: u32, y: u32) -> Vec<String> {
        let mut args = self.base_args();
        args.extend([
            "input".to_string(),
            "tap".to_string(),
            x.to_string(),
            y.to_string(),
        ]);
        args
    }

    fn swipe_command(&self, from: (u32, u32), to: (u32, u32)) -> Vec<String> {
        let mut args = self.base_args();
        args.extend([
            "input".to_string(),
            "swipe".to_string(),
            from.0.to_string(),
            from.1.to_string(),
            to.0.to_string(),
            to.1.to_string(),
            SWIPE_DURATION_MS.to_string(),
        ]);
        args
    }

    /// Build the `adb` argv for one pointer event.
    ///
    /// Down stores the start; Move is ignored; Up becomes a tap or a swipe
    /// depending on distance. Key events must use [`Self::inject_key`].
    pub fn command_args(&self, event: &InputEvent) -> Result<Option<Vec<String>>> {
        let (x, y) = self.point(event);
        match event.kind {
            InputKind::Down => {
                let mut state = self.lock_gestures();
                if let Some(active) = state.active {
                    let fresh = active.started.elapsed() < GESTURE_TIMEOUT;
                    if active.pointer_id != event.pointer_id && fresh {
                        // A second finger must not steal the primary gesture.
                        state.ignored.insert(event.pointer_id);
                        return Ok(None);
                    }
                }
                state.active = Some(Drag {
                    pointer_id: event.pointer_id,
                    from: (x, y),
                    started: Instant::now(),
                });
                Ok(None)
            }
            InputKind::Move => Ok(None),
            InputKind::Tap => Ok(Some(self.tap_command(x, y))),
            InputKind::Up => {
                let mut state = self.lock_gestures();
                if state.ignored.remove(&event.pointer_id) {
                    return Ok(None);
                }
                let Some(active) = state.active else {
                    return Ok(Some(self.tap_command(x, y)));
                };
                if active.pointer_id != event.pointer_id {
                    return Ok(None);
                }
                state.active = None;
                if squared_distance(active.from, (x, y)) >= TAP_SLOP_PX * TAP_SLOP_PX {
                    Ok(Some(self.swipe_command(active.from, (x, y))))
                } else {
                    Ok(Some(self.tap_command(x, y)))
                }
            }
            InputKind::Key => bail!("use inject_key for hardware keys"),
        }
    }

    /// Build the `adb` argv for a hardware key.
    pub fn key_command_args(&self, key: Key) -> Vec<String> {
        let mut args = self.base_args();
        args.extend([
            "input".to_string(),
            "keyevent".to_string(),
            android_keycode(key).to_string(),
        ]);
        args
    }

    /// Build the `adb` argv for text entry into the focused field.
    ///
    /// `input text` represents spaces as `%s`; the argument is single-quoted
    /// for the device shell so metacharacters are not interpreted.
    pub fn text_command_args(&self, text: &str) -> Result<Vec<String>> {
        if text.is_empty() {
            bail!("text input is empty");
        }
        if text.len() > MAX_TEXT_INPUT_BYTES {
            bail!("text input exceeds {MAX_TEXT_INPUT_BYTES} bytes");
        }
        if text.contains(['\n', '\r', '\0']) {
            bail!("text input cannot contain line breaks or NUL");
        }
        let encoded = text.replace(' ', "%s").replace('\'', "'\\''");
        let mut args = self.base_args();
        args.extend([
            "input".to_string(),
            "text".to_string(),
            format!("'{encoded}'"),
        ]);
        Ok(args)
    }

    /// Build the `adb` argv for launching or terminating an app by bundle ID.
    pub fn app_command_args(&self, action: AppAction, bundle_id: &str) -> Result<Vec<String>> {
        if !is_valid_bundle_id(bundle_id) {
            bail!("invalid bundle id: {bundle_id}");
        }
        let mut args = self.base_args();
        match action {
            AppAction::Launch => args.extend([
                "monkey".to_string(),
                "-p".to_string(),
                bundle_id.to_string(),
                "-c".to_string(),
                "android.intent.category.LAUNCHER".to_string(),
                "1".to_string(),
            ]),
            AppAction::Terminate => args.extend([
                "am".to_string(),
                "force-stop".to_string(),
                bundle_id.to_string(),
            ]),
        }
        Ok(args)
    }

    fn run(&self, args: &[String]) -> Result<()> {
        let status = std::process::Command::new(&self.adb).args(args).status()?;
        if !status.success() {
            bail!("adb input failed with {status}");
        }
        Ok(())
    }
}

impl InputInjector for AdbInputInjector {
    fn inject(&self, event: &InputEvent) -> Result<()> {
        if let Some(args) = self.command_args(event)? {
            self.run(&args)?;
        }
        Ok(())
    }

    fn inject_key(&self, key: Key) -> Result<()> {
        self.run(&self.key_command_args(key))
    }

    fn inject_text(&self, text: &str) -> Result<()> {
        self.run(&self.text_command_args(text)?)
    }

    fn inject_app(&self, action: AppAction, bundle_id: &str) -> Result<()> {
        self.run(&self.app_command_args(action, bundle_id)?)
    }

    fn cancel_gesture(&self) {
        AdbInputInjector::cancel_gesture(self);
    }
}

fn squared_distance(from: (u32, u32), to: (u32, u32)) -> u32 {
    let dx = from.0.abs_diff(to.0);
    let dy = from.1.abs_diff(to.1);
    dx * dx + dy * dy
}

fn android_keycode(key: Key) -> u32 {
    match key {
        Key::Back => 4,
        Key::Home => 3,
        Key::Recents => 187,
        Key::VolumeUp => 24,
        Key::VolumeDown => 25,
        Key::Power => 26,
        Key::Menu => 82,
        Key::Search => 84,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_id(kind: InputKind, x: f32, y: f32, pointer_id: i32) -> InputEvent {
        InputEvent {
            kind,
            x,
            y,
            pointer_id,
        }
    }

    fn event(kind: InputKind, x: f32, y: f32) -> InputEvent {
        event_id(kind, x, y, -1)
    }

    #[test]
    fn tap_maps_normalized_coordinates() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        let args = injector
            .command_args(&event(InputKind::Tap, 0.5, 0.25))
            .unwrap()
            .unwrap();
        assert_eq!(args, vec!["shell", "input", "tap", "500", "500"]);
    }

    #[test]
    fn bottom_right_edge_stays_on_screen() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        let args = injector
            .command_args(&event(InputKind::Tap, 1.0, 1.0))
            .unwrap()
            .unwrap();
        assert_eq!(args, vec!["shell", "input", "tap", "999", "1999"]);
    }

    #[test]
    fn serial_is_forwarded_to_adb() {
        let injector = AdbInputInjector::new(Some("ABC123".to_string()), 1080, 2400);
        let args = injector
            .command_args(&event(InputKind::Tap, 0.0, 0.0))
            .unwrap()
            .unwrap();
        assert_eq!(&args[0..2], &["-s", "ABC123"]);
    }

    #[test]
    fn drag_becomes_swipe() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        assert!(
            injector
                .command_args(&event(InputKind::Down, 0.2, 0.2))
                .unwrap()
                .is_none()
        );
        let args = injector
            .command_args(&event(InputKind::Up, 0.8, 0.8))
            .unwrap()
            .unwrap();
        assert_eq!(
            args,
            vec![
                "shell", "input", "swipe", "200", "400", "799", "1599", "120"
            ]
        );
    }

    #[test]
    fn short_press_is_a_single_tap() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        assert!(
            injector
                .command_args(&event(InputKind::Down, 0.5, 0.5))
                .unwrap()
                .is_none()
        );
        let args = injector
            .command_args(&event(InputKind::Up, 0.5, 0.5))
            .unwrap()
            .unwrap();
        assert_eq!(args, vec!["shell", "input", "tap", "500", "1000"]);
    }

    #[test]
    fn up_without_down_is_a_tap() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        let args = injector
            .command_args(&event(InputKind::Up, 0.4, 0.6))
            .unwrap()
            .unwrap();
        assert_eq!(args, vec!["shell", "input", "tap", "400", "1199"]);
    }

    #[test]
    fn move_does_not_emit_adb_commands() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        assert!(
            injector
                .command_args(&event(InputKind::Down, 0.2, 0.2))
                .unwrap()
                .is_none()
        );
        for i in 1..5 {
            assert!(
                injector
                    .command_args(&event(InputKind::Move, 0.2 + i as f32 * 0.1, 0.2))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            injector
                .command_args(&event(InputKind::Up, 0.8, 0.2))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn second_pointer_cannot_steal_or_duplicate_the_gesture() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        assert!(
            injector
                .command_args(&event_id(InputKind::Down, 0.2, 0.2, 1))
                .unwrap()
                .is_none()
        );
        assert!(
            injector
                .command_args(&event_id(InputKind::Down, 0.8, 0.8, 2))
                .unwrap()
                .is_none()
        );

        // Primary finger completes the only gesture.
        assert_eq!(
            injector
                .command_args(&event_id(InputKind::Up, 0.6, 0.6, 1))
                .unwrap()
                .unwrap(),
            vec![
                "shell", "input", "swipe", "200", "400", "599", "1199", "120"
            ]
        );

        // The ignored second finger must not emit a phantom tap.
        assert!(
            injector
                .command_args(&event_id(InputKind::Up, 0.8, 0.8, 2))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn cancel_gesture_drops_stale_state() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        assert!(
            injector
                .command_args(&event(InputKind::Down, 0.2, 0.2))
                .unwrap()
                .is_none()
        );
        injector.cancel_gesture();
        assert!(
            injector
                .command_args(&event(InputKind::Up, 0.8, 0.8))
                .unwrap()
                .unwrap()
                .contains(&"tap".to_string())
        );
    }

    #[test]
    fn hardware_keys_map_to_android_keycodes() {
        let injector = AdbInputInjector::new(None, 1000, 2000);
        for (key, code) in [
            (Key::Back, "4"),
            (Key::Home, "3"),
            (Key::Recents, "187"),
            (Key::VolumeUp, "24"),
            (Key::VolumeDown, "25"),
            (Key::Power, "26"),
            (Key::Menu, "82"),
            (Key::Search, "84"),
        ] {
            let args = injector.key_command_args(key);
            assert_eq!(
                &args[args.len() - 3..],
                &[
                    "input".to_string(),
                    "keyevent".to_string(),
                    code.to_string()
                ]
            );
        }
    }

    #[test]
    fn key_serial_is_forwarded() {
        let injector = AdbInputInjector::new(Some("ABC123".to_string()), 1000, 2000);
        let args = injector.key_command_args(Key::Home);
        assert_eq!(&args[0..2], &["-s", "ABC123"]);
        assert_eq!(&args[args.len() - 3..], &["input", "keyevent", "3"]);
    }

    #[test]
    fn key_kind_requires_inject_key() {
        let injector = AdbInputInjector::new(None, 1080, 2400);
        assert!(
            injector
                .command_args(&event(InputKind::Key, 0.0, 0.0))
                .is_err()
        );
    }

    #[test]
    fn text_command_encodes_spaces_and_quotes() {
        let injector = AdbInputInjector::new(Some("ABC123".to_string()), 1080, 2400);
        let args = injector.text_command_args("hello world's & <tag>").unwrap();
        assert_eq!(
            args,
            vec![
                "-s",
                "ABC123",
                "shell",
                "input",
                "text",
                "'hello%sworld'\\''s%s&%s<tag>'"
            ]
        );
    }

    #[test]
    fn app_command_builds_launch_and_terminate_args() {
        let injector = AdbInputInjector::new(Some("ABC123".to_string()), 1080, 2400);
        assert_eq!(
            injector
                .app_command_args(AppAction::Launch, "com.example.app")
                .unwrap(),
            vec![
                "-s",
                "ABC123",
                "shell",
                "monkey",
                "-p",
                "com.example.app",
                "-c",
                "android.intent.category.LAUNCHER",
                "1"
            ]
        );
        assert_eq!(
            injector
                .app_command_args(AppAction::Terminate, "com.example.app")
                .unwrap(),
            vec![
                "-s",
                "ABC123",
                "shell",
                "am",
                "force-stop",
                "com.example.app"
            ]
        );
        assert!(
            injector
                .app_command_args(AppAction::Launch, "bad id")
                .is_err()
        );
        assert!(injector.app_command_args(AppAction::Launch, "").is_err());
    }

    #[test]
    fn text_command_rejects_empty_long_and_multiline() {
        let injector = AdbInputInjector::new(None, 1080, 2400);
        assert!(injector.text_command_args("").is_err());
        assert!(injector.text_command_args("line1\nline2").is_err());
        assert!(
            injector
                .text_command_args(&"a".repeat(MAX_TEXT_INPUT_BYTES + 1))
                .is_err()
        );
        assert!(injector.text_command_args("ok").is_ok());
    }
}
