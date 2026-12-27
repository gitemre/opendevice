//! iOS input injection via DeviceKit's local JSON-RPC server.
//!
//! DeviceKit is an XCUITest runner started by `go-ios ui run devicekit` (see
//! `cargo xtask ios-capture`). `go-ios` forwards its HTTP server to
//! `127.0.0.1:12004`; viewer input is translated into `POST /rpc` calls.

use std::{
    collections::HashSet,
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use device_farm_protocol::{
    frame::{MAX_TEXT_INPUT_BYTES, is_valid_bundle_id},
    types::{AppAction, InputEvent, InputKind, Key},
};
use serde_json::{Value, json};

use crate::input::InputInjector;

pub const DEFAULT_ENDPOINT: &str = "127.0.0.1:12004";

/// Movement below this many screen points is a tap, not a drag.
const TAP_SLOP_PX: u32 = 8;
/// DeviceKit swipe duration (seconds) matching the Android host gesture.
const SWIPE_DURATION_SECS: f64 = 0.12;
/// Back navigation uses an iOS-style left-edge swipe.
const BACK_SWIPE_DURATION_SECS: f64 = 0.25;
/// A stationary press held at least this long becomes a long press.
const LONG_PRESS_THRESHOLD: Duration = Duration::from_millis(500);
/// DeviceKit long-press duration is clamped to a reasonable range (seconds).
const LONG_PRESS_MIN_SECS: f64 = 0.5;
const LONG_PRESS_MAX_SECS: f64 = 5.0;
/// A gesture that never saw Up is abandoned after this long.
const GESTURE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1000);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct RpcCall {
    pub method: &'static str,
    pub params: Value,
}

impl RpcCall {
    fn tap(x: u32, y: u32) -> Self {
        Self {
            method: "device.io.tap",
            params: json!({ "x": x, "y": y }),
        }
    }

    fn swipe(from: (u32, u32), to: (u32, u32), duration_secs: f64) -> Self {
        Self {
            method: "device.io.swipe",
            params: json!({
                "x1": from.0,
                "y1": from.1,
                "x2": to.0,
                "y2": to.1,
                "duration": duration_secs,
            }),
        }
    }

    fn longpress(x: u32, y: u32, duration_secs: f64) -> Self {
        Self {
            method: "device.io.longpress",
            params: json!({
                "x": x,
                "y": y,
                "duration": duration_secs,
            }),
        }
    }

    fn text(text: &str) -> Self {
        Self {
            method: "device.io.text",
            params: json!({ "text": text }),
        }
    }

    fn button(button: &'static str) -> Self {
        Self {
            method: "device.io.button",
            params: json!({ "button": button }),
        }
    }

    fn app_launch(bundle_id: &str) -> Self {
        Self {
            method: "device.apps.launch",
            params: json!({ "bundleId": bundle_id }),
        }
    }

    fn app_terminate(bundle_id: &str) -> Self {
        Self {
            method: "device.apps.terminate",
            params: json!({ "bundleId": bundle_id }),
        }
    }
}

fn press_release_call(
    from: (u32, u32),
    to: (u32, u32),
    elapsed: Duration,
    moved_beyond_slop: bool,
) -> RpcCall {
    if moved_beyond_slop || squared_distance(from, to) >= TAP_SLOP_PX * TAP_SLOP_PX {
        return RpcCall::swipe(from, to, SWIPE_DURATION_SECS);
    }
    if elapsed >= LONG_PRESS_THRESHOLD {
        let duration = elapsed
            .as_secs_f64()
            .clamp(LONG_PRESS_MIN_SECS, LONG_PRESS_MAX_SECS);
        return RpcCall::longpress(to.0, to.1, duration);
    }
    RpcCall::tap(to.0, to.1)
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    pointer_id: i32,
    from: (u32, u32),
    started: Instant,
    moved_beyond_slop: bool,
}

#[derive(Debug, Default)]
struct GestureState {
    active: Option<Drag>,
    ignored: HashSet<i32>,
}

/// iOS implementation backed by DeviceKit's JSON-RPC HTTP endpoint.
#[derive(Debug)]
pub struct IosInputInjector {
    endpoint: String,
    screen_width: u32,
    screen_height: u32,
    gestures: Mutex<GestureState>,
}

impl IosInputInjector {
    pub fn new(screen_width: u32, screen_height: u32) -> Self {
        Self::with_endpoint(DEFAULT_ENDPOINT, screen_width, screen_height)
    }

    pub fn with_endpoint(
        endpoint: impl Into<String>,
        screen_width: u32,
        screen_height: u32,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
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

    /// Map normalized (top-left) viewer coordinates to logical screen points.
    fn point(&self, event: &InputEvent) -> (u32, u32) {
        let width = self.screen_width.saturating_sub(1) as f32;
        let height = self.screen_height.saturating_sub(1) as f32;
        (
            (event.x.clamp(0.0, 1.0) * width).round() as u32,
            (event.y.clamp(0.0, 1.0) * height).round() as u32,
        )
    }

    /// Translate one pointer event into a DeviceKit RPC call, if any.
    ///
    /// Down stores the start; Move is ignored; Up becomes a tap or a swipe
    /// depending on distance. Key events must use [`Self::rpc_for_key`].
    pub fn rpc_for_event(&self, event: &InputEvent) -> Result<Option<RpcCall>> {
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
                    moved_beyond_slop: false,
                });
                Ok(None)
            }
            InputKind::Move => {
                let mut state = self.lock_gestures();
                if let Some(active) = state.active.as_mut()
                    && active.pointer_id == event.pointer_id
                    && squared_distance(active.from, (x, y)) >= TAP_SLOP_PX * TAP_SLOP_PX
                {
                    active.moved_beyond_slop = true;
                }
                Ok(None)
            }
            InputKind::Tap => Ok(Some(RpcCall::tap(x, y))),
            InputKind::Up => {
                let mut state = self.lock_gestures();
                if state.ignored.remove(&event.pointer_id) {
                    return Ok(None);
                }
                let Some(active) = state.active else {
                    return Ok(Some(RpcCall::tap(x, y)));
                };
                if active.pointer_id != event.pointer_id {
                    return Ok(None);
                }
                state.active = None;
                Ok(Some(press_release_call(
                    active.from,
                    (x, y),
                    active.started.elapsed(),
                    active.moved_beyond_slop,
                )))
            }
            InputKind::Key => bail!("use inject_key for hardware keys"),
        }
    }

    pub fn rpc_for_key(&self, key: Key) -> Result<RpcCall> {
        if key == Key::Back {
            let mid_y = self.screen_height / 2;
            let from = (self.screen_width / 100, mid_y);
            let to = (self.screen_width.saturating_mul(4) / 5, mid_y);
            return Ok(RpcCall::swipe(from, to, BACK_SWIPE_DURATION_SECS));
        }
        let button = match key {
            Key::Back => unreachable!("Back is handled above"),
            Key::Home => "home",
            Key::Power => "lock",
            Key::VolumeUp => "volumeUp",
            Key::VolumeDown => "volumeDown",
            Key::Recents | Key::Menu | Key::Search => {
                bail!("iOS input does not support {key:?}")
            }
        };
        Ok(RpcCall::button(button))
    }

    pub fn rpc_for_text(&self, text: &str) -> Result<RpcCall> {
        if text.is_empty() {
            bail!("text input is empty");
        }
        if text.len() > MAX_TEXT_INPUT_BYTES {
            bail!("text input exceeds {MAX_TEXT_INPUT_BYTES} bytes");
        }
        Ok(RpcCall::text(text))
    }

    pub fn rpc_for_app(&self, action: AppAction, bundle_id: &str) -> Result<RpcCall> {
        if !is_valid_bundle_id(bundle_id) {
            bail!("invalid bundle id: {bundle_id}");
        }
        Ok(match action {
            AppAction::Launch => RpcCall::app_launch(bundle_id),
            AppAction::Terminate => RpcCall::app_terminate(bundle_id),
        })
    }

    fn connect(&self) -> Result<TcpStream> {
        let addrs: Vec<_> = self
            .endpoint
            .to_socket_addrs()
            .with_context(|| format!("resolve DeviceKit endpoint {}", self.endpoint))?
            .collect();
        if addrs.is_empty() {
            bail!("resolve DeviceKit endpoint {}: no addresses", self.endpoint);
        }
        let mut last_error = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                Ok(stream) => {
                    stream.set_read_timeout(Some(IO_TIMEOUT))?;
                    stream.set_write_timeout(Some(IO_TIMEOUT))?;
                    return Ok(stream);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| std::io::Error::other("connection failed"))).with_context(
            || {
                format!(
                    "DeviceKit input runner not reachable at {} (run cargo xtask ios-setup, keep the iPhone unlocked, and check IOS_INPUT/IOS_INPUT_PORT)",
                    self.endpoint
                )
            },
        )
    }

    fn call(&self, call: &RpcCall) -> Result<()> {
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": call.method,
            "params": call.params,
        }))
        .context("serialize DeviceKit RPC request")?;
        let head = format!(
            "POST /rpc HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.endpoint,
            payload.len()
        );
        let mut stream = self.connect()?;
        stream
            .write_all(head.as_bytes())
            .context("write DeviceKit RPC headers")?;
        stream
            .write_all(&payload)
            .context("write DeviceKit RPC body")?;
        stream.flush().context("flush DeviceKit RPC request")?;
        let body = read_http_response(&mut stream)?;
        parse_rpc_response(call.method, &body)
    }
}

impl InputInjector for IosInputInjector {
    fn inject(&self, event: &InputEvent) -> Result<()> {
        if let Some(call) = self.rpc_for_event(event)? {
            self.call(&call)?;
        }
        Ok(())
    }

    fn inject_key(&self, key: Key) -> Result<()> {
        let call = self.rpc_for_key(key)?;
        self.call(&call)
    }

    fn inject_text(&self, text: &str) -> Result<()> {
        let call = self.rpc_for_text(text)?;
        self.call(&call)
    }

    fn inject_app(&self, action: AppAction, bundle_id: &str) -> Result<()> {
        let call = self.rpc_for_app(action, bundle_id)?;
        self.call(&call)
    }

    fn cancel_gesture(&self) {
        IosInputInjector::cancel_gesture(self);
    }
}

fn squared_distance(from: (u32, u32), to: (u32, u32)) -> u32 {
    let dx = from.0.abs_diff(to.0);
    let dy = from.1.abs_diff(to.1);
    dx * dx + dy * dy
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_crlf(data: &[u8], from: usize) -> Option<usize> {
    if from >= data.len() {
        return None;
    }
    data[from..]
        .windows(2)
        .position(|w| w == b"\r\n")
        .map(|i| from + i)
}

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

fn decode_chunked(data: &[u8]) -> Result<Option<(Vec<u8>, usize)>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(line_end) = find_crlf(data, pos) else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&data[pos..line_end]).context("invalid chunk header")?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() {
            bail!("empty chunk size in DeviceKit response");
        }
        let size = usize::from_str_radix(size_text, 16).context("invalid chunk size")?;
        pos = line_end + 2;
        if size == 0 {
            loop {
                let Some(trailer_end) = find_crlf(data, pos) else {
                    return Ok(None);
                };
                if trailer_end == pos {
                    return Ok(Some((out, trailer_end + 2)));
                }
                pos = trailer_end + 2;
            }
        }
        let needed = pos
            .checked_add(size)
            .and_then(|p| p.checked_add(2))
            .context("chunk size overflow")?;
        if data.len() < needed {
            return Ok(None);
        }
        out.extend_from_slice(&data[pos..pos + size]);
        if &data[pos + size..pos + size + 2] != b"\r\n" {
            bail!("malformed chunked response from DeviceKit");
        }
        pos += size + 2;
    }
}

fn read_http_response(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buffer[..pos]).to_string();
            let status_line = headers.lines().next().unwrap_or("");
            let mut status_parts = status_line.split_whitespace();
            let version = status_parts.next().unwrap_or("");
            let status = status_parts.next().unwrap_or("");
            if !version.starts_with("HTTP/") || status != "200" {
                let description = if status_line.is_empty() {
                    "an invalid HTTP response"
                } else {
                    status_line
                };
                bail!("DeviceKit returned {description}");
            }
            let body_start = pos + 4;
            if let Some(length_text) = header_value(&headers, "content-length") {
                let length: usize = length_text
                    .parse()
                    .context("invalid Content-Length from DeviceKit")?;
                let target = body_start + length;
                if buffer.len() >= target {
                    return Ok(buffer[body_start..target].to_vec());
                }
            } else if header_value(&headers, "transfer-encoding").is_some_and(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
            }) {
                if let Some((decoded, _)) = decode_chunked(&buffer[body_start..])? {
                    return Ok(decoded);
                }
            } else {
                loop {
                    let read = stream
                        .read(&mut chunk)
                        .context("read DeviceKit RPC response")?;
                    if read == 0 {
                        return Ok(buffer[body_start..].to_vec());
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
            }
        } else if buffer.len() > MAX_HEADER_BYTES {
            bail!("DeviceKit response headers were too large");
        }
        let read = stream
            .read(&mut chunk)
            .context("read DeviceKit RPC response")?;
        if read == 0 {
            bail!("DeviceKit closed the connection before sending a complete response");
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn parse_rpc_response(method: &str, body: &[u8]) -> Result<()> {
    let value: Value = serde_json::from_slice(body).with_context(|| {
        let preview: String = String::from_utf8_lossy(body).chars().take(200).collect();
        format!("invalid JSON-RPC response from DeviceKit for `{method}`: {preview}")
    })?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("DeviceKit RPC `{method}` failed: {message}");
    }
    if value.get("result").is_none() {
        bail!("DeviceKit RPC `{method}` returned no result");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        sync::mpsc,
        thread::{self, JoinHandle},
        time::Duration,
    };

    fn event(kind: InputKind, x: f32, y: f32) -> InputEvent {
        event_id(kind, x, y, -1)
    }

    fn event_id(kind: InputKind, x: f32, y: f32, pointer_id: i32) -> InputEvent {
        InputEvent {
            kind,
            x,
            y,
            pointer_id,
        }
    }

    fn start_mock(response: Vec<u8>) -> (String, mpsc::Receiver<Value>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            let body = loop {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "client closed before sending request body");
                raw.extend_from_slice(&chunk[..read]);
                if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&raw[..pos]).to_string();
                    let length: usize = header_value(&headers, "content-length")
                        .unwrap()
                        .parse()
                        .unwrap();
                    if raw.len() >= pos + 4 + length {
                        break raw[pos + 4..pos + 4 + length].to_vec();
                    }
                }
            };
            tx.send(serde_json::from_slice(&body).unwrap()).unwrap();
            stream.write_all(&response).unwrap();
            stream.flush().unwrap();
        });
        (format!("127.0.0.1:{}", addr.port()), rx, handle)
    }

    fn json_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    #[test]
    fn tap_maps_normalized_coordinates_top_left() {
        let injector = IosInputInjector::new(390, 844);
        let call = injector
            .rpc_for_event(&event(InputKind::Tap, 0.5, 0.25))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.tap");
        assert_eq!(call.params, json!({ "x": 195, "y": 211 }));
    }

    #[test]
    fn bottom_right_edge_stays_on_screen() {
        let injector = IosInputInjector::new(390, 844);
        let call = injector
            .rpc_for_event(&event(InputKind::Tap, 1.0, 1.0))
            .unwrap()
            .unwrap();
        assert_eq!(call.params, json!({ "x": 389, "y": 843 }));
    }

    #[test]
    fn drag_becomes_swipe() {
        let injector = IosInputInjector::new(1000, 2000);
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Down, 0.2, 0.2))
                .unwrap()
                .is_none()
        );
        let call = injector
            .rpc_for_event(&event(InputKind::Up, 0.8, 0.8))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.swipe");
        assert_eq!(
            call.params,
            json!({
                "x1": 200,
                "y1": 400,
                "x2": 799,
                "y2": 1599,
                "duration": SWIPE_DURATION_SECS,
            })
        );
    }

    #[test]
    fn short_press_is_a_single_tap() {
        let injector = IosInputInjector::new(1000, 2000);
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Down, 0.5, 0.5))
                .unwrap()
                .is_none()
        );
        let call = injector
            .rpc_for_event(&event(InputKind::Up, 0.5, 0.5))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.tap");
        assert_eq!(call.params, json!({ "x": 500, "y": 1000 }));
    }

    #[test]
    fn up_without_down_is_a_tap() {
        let injector = IosInputInjector::new(1000, 2000);
        let call = injector
            .rpc_for_event(&event(InputKind::Up, 0.4, 0.6))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.tap");
        assert_eq!(call.params, json!({ "x": 400, "y": 1199 }));
    }

    #[test]
    fn move_does_not_emit_commands() {
        let injector = IosInputInjector::new(1000, 2000);
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Down, 0.2, 0.2))
                .unwrap()
                .is_none()
        );
        for i in 1..5 {
            assert!(
                injector
                    .rpc_for_event(&event(InputKind::Move, 0.2 + i as f32 * 0.1, 0.2))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Up, 0.8, 0.2))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn second_pointer_cannot_steal_or_duplicate_the_gesture() {
        let injector = IosInputInjector::new(1000, 2000);
        assert!(
            injector
                .rpc_for_event(&event_id(InputKind::Down, 0.2, 0.2, 1))
                .unwrap()
                .is_none()
        );
        assert!(
            injector
                .rpc_for_event(&event_id(InputKind::Down, 0.8, 0.8, 2))
                .unwrap()
                .is_none()
        );
        let call = injector
            .rpc_for_event(&event_id(InputKind::Up, 0.6, 0.6, 1))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.swipe");
        assert_eq!(call.params["x1"], 200);
        assert_eq!(call.params["y1"], 400);
        assert_eq!(call.params["x2"], 599);
        assert_eq!(call.params["y2"], 1199);
        assert!(
            injector
                .rpc_for_event(&event_id(InputKind::Up, 0.8, 0.8, 2))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn cancel_gesture_drops_stale_state() {
        let injector = IosInputInjector::new(1000, 2000);
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Down, 0.2, 0.2))
                .unwrap()
                .is_none()
        );
        injector.cancel_gesture();
        let call = injector
            .rpc_for_event(&event(InputKind::Up, 0.8, 0.8))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.tap");
    }

    #[test]
    fn hardware_keys_map_to_devicekit_buttons() {
        let injector = IosInputInjector::new(390, 844);
        for (key, button) in [
            (Key::Home, "home"),
            (Key::Power, "lock"),
            (Key::VolumeUp, "volumeUp"),
            (Key::VolumeDown, "volumeDown"),
        ] {
            let call = injector.rpc_for_key(key).unwrap();
            assert_eq!(call.method, "device.io.button");
            assert_eq!(call.params, json!({ "button": button }));
        }
        let back = injector.rpc_for_key(Key::Back).unwrap();
        assert_eq!(back.method, "device.io.swipe");
        assert_eq!(
            back.params,
            json!({
                "x1": 3,
                "y1": 422,
                "x2": 312,
                "y2": 422,
                "duration": BACK_SWIPE_DURATION_SECS,
            })
        );
        for key in [Key::Recents, Key::Menu, Key::Search] {
            assert!(injector.rpc_for_key(key).is_err());
        }
    }

    #[test]
    fn hold_becomes_longpress_and_short_press_stays_tap() {
        let long = press_release_call((100, 200), (102, 201), Duration::from_millis(650), false);
        assert_eq!(long.method, "device.io.longpress");
        assert_eq!(long.params["x"], 102);
        assert_eq!(long.params["y"], 201);
        let duration = long.params["duration"].as_f64().expect("duration");
        assert!((duration - 0.65).abs() < 1e-6, "duration={duration}");

        let clamped = press_release_call((100, 200), (100, 200), Duration::from_secs(30), false);
        assert_eq!(clamped.method, "device.io.longpress");
        assert_eq!(clamped.params["duration"], LONG_PRESS_MAX_SECS);

        let tap = press_release_call((100, 200), (100, 200), Duration::from_millis(100), false);
        assert_eq!(tap.method, "device.io.tap");
        let drag = press_release_call((100, 200), (300, 200), Duration::from_millis(800), false);
        assert_eq!(drag.method, "device.io.swipe");
        let moved_back =
            press_release_call((100, 200), (100, 200), Duration::from_millis(800), true);
        assert_eq!(moved_back.method, "device.io.swipe");
    }

    #[test]
    fn move_beyond_slop_then_return_is_swipe_not_longpress() {
        let injector = IosInputInjector::new(1000, 2000);
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Down, 0.5, 0.5))
                .unwrap()
                .is_none()
        );
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Move, 0.8, 0.5))
                .unwrap()
                .is_none()
        );
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Move, 0.5, 0.5))
                .unwrap()
                .is_none()
        );
        let call = injector
            .rpc_for_event(&event(InputKind::Up, 0.5, 0.5))
            .unwrap()
            .unwrap();
        assert_eq!(call.method, "device.io.swipe");
    }

    #[test]
    fn text_maps_to_devicekit_rpc() {
        let injector = IosInputInjector::new(390, 844);
        let call = injector.rpc_for_text("Merhaba 👋 | test").unwrap();
        assert_eq!(call.method, "device.io.text");
        assert_eq!(call.params, json!({ "text": "Merhaba 👋 | test" }));
        assert!(injector.rpc_for_text("").is_err());
        assert!(
            injector
                .rpc_for_text(&"x".repeat(MAX_TEXT_INPUT_BYTES + 1))
                .is_err()
        );
    }

    #[test]
    fn app_commands_map_to_devicekit_rpc() {
        let injector = IosInputInjector::new(390, 844);
        let launch = injector
            .rpc_for_app(AppAction::Launch, "com.apple.mobilesafari")
            .unwrap();
        assert_eq!(launch.method, "device.apps.launch");
        assert_eq!(
            launch.params,
            json!({ "bundleId": "com.apple.mobilesafari" })
        );
        let terminate = injector
            .rpc_for_app(AppAction::Terminate, "com.apple.Preferences")
            .unwrap();
        assert_eq!(terminate.method, "device.apps.terminate");
        assert_eq!(
            terminate.params,
            json!({ "bundleId": "com.apple.Preferences" })
        );
        assert!(
            injector
                .rpc_for_app(AppAction::Launch, "bad bundle")
                .is_err()
        );
        assert!(injector.rpc_for_app(AppAction::Terminate, "").is_err());
    }

    #[test]
    fn key_kind_requires_inject_key() {
        let injector = IosInputInjector::new(390, 844);
        assert!(
            injector
                .rpc_for_event(&event(InputKind::Key, 0.0, 0.0))
                .is_err()
        );
    }

    #[test]
    fn rpc_call_uses_content_length_response() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"success":true}}"#;
        let (endpoint, rx, handle) = start_mock(json_response(body));
        let injector = IosInputInjector::with_endpoint(endpoint, 390, 844);
        injector.inject(&event(InputKind::Tap, 0.5, 0.25)).unwrap();
        let request = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        handle.join().unwrap();
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["method"], "device.io.tap");
        assert_eq!(request["params"], json!({ "x": 195, "y": 211 }));
    }

    #[test]
    fn rpc_key_uses_chunked_response() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"success":true}}"#;
        let (head, tail) = body.split_at(20);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            head.len(),
            head,
            tail.len(),
            tail
        )
        .into_bytes();
        let (endpoint, rx, handle) = start_mock(response);
        let injector = IosInputInjector::with_endpoint(endpoint, 390, 844);
        injector.inject_key(Key::Home).unwrap();
        let request = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        handle.join().unwrap();
        assert_eq!(request["method"], "device.io.button");
        assert_eq!(request["params"], json!({ "button": "home" }));
    }

    #[test]
    fn rpc_jsonrpc_error_is_reported() {
        let body =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid parameters"}}"#;
        let (endpoint, _rx, handle) = start_mock(json_response(body));
        let injector = IosInputInjector::with_endpoint(endpoint, 390, 844);
        let error = injector
            .inject(&event(InputKind::Tap, 0.5, 0.5))
            .unwrap_err()
            .to_string();
        handle.join().unwrap();
        assert!(error.contains("Invalid parameters"), "{error}");
    }

    #[test]
    fn rpc_null_error_is_not_a_failure() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":null,"result":{"success":true}}"#;
        let (endpoint, _rx, handle) = start_mock(json_response(body));
        let injector = IosInputInjector::with_endpoint(endpoint, 390, 844);
        injector.inject(&event(InputKind::Tap, 0.5, 0.5)).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn rpc_http_error_is_reported() {
        let response = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec();
        let (endpoint, _rx, handle) = start_mock(response);
        let injector = IosInputInjector::with_endpoint(endpoint, 390, 844);
        let error = injector
            .inject(&event(InputKind::Tap, 0.5, 0.5))
            .unwrap_err()
            .to_string();
        handle.join().unwrap();
        assert!(error.contains("503"), "{error}");
    }

    #[test]
    fn rpc_connection_refused_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let injector =
            IosInputInjector::with_endpoint(format!("127.0.0.1:{}", addr.port()), 390, 844);
        let error = injector
            .inject(&event(InputKind::Tap, 0.5, 0.5))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not reachable"), "{error}");
    }
}
