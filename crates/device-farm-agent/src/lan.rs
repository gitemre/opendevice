//! LAN `farm-server` transport runtime for `device-farm-agent`.
//!
//! Connects any [`DeviceBackend`] (Android, iOS, or Fake) directly to a
//! `farm-server` `/ws/devices` endpoint with `TCP_NODELAY` enabled, supporting
//! live USB hot-plug attach/detach alongside the WAN relay runtime.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use device_farm_protocol::{
    Frame, Platform,
    types::{ControlMsg, InputKind},
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
    },
};

use crate::{AgentError, DeviceBackend};

const DEFAULT_RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const DEFAULT_RECONNECT_MAX: Duration = Duration::from_secs(5);
const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for connecting host devices directly to a LAN `farm-server`.
#[derive(Debug, Clone)]
pub struct LanConfig {
    /// Full WebSocket endpoint (e.g. `ws://127.0.0.1:8080/ws/devices`).
    pub server_ws_url: String,
    /// Optional bearer token sent on the WebSocket upgrade request.
    pub auth_token: Option<String>,
    pub reconnect_initial: Duration,
    pub reconnect_max: Duration,
    pub send_timeout: Duration,
    pub ping_interval: Duration,
}

impl LanConfig {
    /// Builds a [`LanConfig`] from a base HTTP/WS URL (e.g.
    /// `http://127.0.0.1:8080` or `ws://192.168.1.10:8080/ws/devices`).
    pub fn from_server_url(raw: &str, auth_token: Option<String>) -> Result<Self, AgentError> {
        Ok(Self {
            server_ws_url: normalize_lan_server_url(raw)?,
            auth_token: auth_token.filter(|token| !token.is_empty()),
            reconnect_initial: DEFAULT_RECONNECT_INITIAL,
            reconnect_max: DEFAULT_RECONNECT_MAX,
            send_timeout: DEFAULT_SEND_TIMEOUT,
            ping_interval: DEFAULT_PING_INTERVAL,
        })
    }
}

/// Normalizes an HTTP(S) or WS(S) `farm-server` URL to its `/ws/devices` endpoint.
pub fn normalize_lan_server_url(raw: &str) -> Result<String, AgentError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgentError::Internal(
            "LAN server URL must not be empty".to_string(),
        ));
    }
    let lowered = trimmed.to_ascii_lowercase();
    let ws = if lowered.starts_with("http://") {
        format!("ws://{}", &trimmed[7..])
    } else if lowered.starts_with("https://") {
        format!("wss://{}", &trimmed[8..])
    } else if lowered.starts_with("ws://") || lowered.starts_with("wss://") {
        trimmed.to_string()
    } else {
        return Err(AgentError::Internal(format!(
            "unsupported LAN server URL scheme in {trimmed:?} (expected http://, https://, ws://, or wss://)"
        )));
    };
    let trimmed_slash = ws.trim_end_matches('/');
    if trimmed_slash.ends_with("/ws/devices") {
        Ok(trimmed_slash.to_string())
    } else {
        Ok(format!("{trimmed_slash}/ws/devices"))
    }
}

/// Deterministic, URL-safe device ID for LAN registration derived from the
/// backend's platform and `stable_key`.
pub fn lan_device_id(platform: Platform, stable_key: &str) -> String {
    let sanitized: String = stable_key
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('-');
    let body = if sanitized.is_empty() {
        "device"
    } else {
        sanitized
    };
    match platform {
        Platform::Ios | Platform::EmulatorIos => {
            if body.starts_with("ios-") {
                body.to_string()
            } else {
                format!("ios-{body}")
            }
        }
        Platform::Android | Platform::EmulatorAndroid => {
            if body.starts_with("android-") || body.starts_with("fake") {
                body.to_string()
            } else {
                format!("android-{body}")
            }
        }
    }
}

struct LanDeviceHandle {
    stable_key: String,
    device_id: String,
    platform: Platform,
    shutdown: Option<oneshot::Sender<()>>,
    abort: tokio::task::AbortHandle,
}

/// Live LAN agent runtime managing one reconnecting `farm-server` WebSocket
/// session per attached device.
pub struct LanRuntime {
    config: LanConfig,
    devices: RwLock<Vec<LanDeviceHandle>>,
}

impl LanRuntime {
    /// Starts the LAN runtime and attaches the initial batch of devices.
    pub fn start(
        config: LanConfig,
        backends: Vec<Arc<dyn DeviceBackend>>,
    ) -> Result<Self, AgentError> {
        crate::tls::ensure_crypto_provider();
        let runtime = Self {
            config,
            devices: RwLock::new(Vec::with_capacity(backends.len())),
        };
        for backend in backends {
            runtime.attach_device(backend)?;
        }
        Ok(runtime)
    }

    /// Returns the normalized `/ws/devices` WebSocket endpoint.
    pub fn server_ws_url(&self) -> &str {
        &self.config.server_ws_url
    }

    /// Attaches a device to `farm-server` (idempotent by `stable_key`).
    pub fn attach_device(&self, backend: Arc<dyn DeviceBackend>) -> Result<String, AgentError> {
        let descriptor = backend.descriptor();
        let mut guard = self
            .devices
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard
            .iter()
            .find(|device| device.stable_key == descriptor.stable_key)
        {
            return Ok(existing.device_id.clone());
        }
        let device_id = lan_device_id(descriptor.platform, &descriptor.stable_key);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(run_lan_device_loop(
            self.config.clone(),
            device_id.clone(),
            backend,
            shutdown_rx,
        ));
        guard.push(LanDeviceHandle {
            stable_key: descriptor.stable_key,
            device_id: device_id.clone(),
            platform: descriptor.platform,
            shutdown: Some(shutdown_tx),
            abort: task.abort_handle(),
        });
        Ok(device_id)
    }

    /// Detaches an unplugged device by `stable_key`, closing its session and
    /// WebSocket cleanly.
    pub fn detach_device_by_stable_key(&self, stable_key: &str) -> bool {
        let removed = {
            let mut guard = self
                .devices
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .iter()
                .position(|d| d.stable_key == stable_key)
                .map(|idx| guard.swap_remove(idx))
        };
        let Some(mut handle) = removed else {
            return false;
        };
        if let Some(tx) = handle.shutdown.take()
            && tx.send(()).is_err()
        {
            handle.abort.abort();
        }
        true
    }

    /// Lists `(stable_key, platform)` for all currently attached devices.
    pub fn attached_devices(&self) -> Vec<(String, Platform)> {
        let guard = self
            .devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .map(|device| (device.stable_key.clone(), device.platform))
            .collect()
    }

    /// Stops all attached device loops cleanly.
    pub fn shutdown(&self) {
        let handles: Vec<LanDeviceHandle> = {
            let mut guard = self
                .devices
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *guard)
        };
        for mut handle in handles {
            if let Some(tx) = handle.shutdown.take()
                && tx.send(()).is_err()
            {
                handle.abort.abort();
            }
        }
    }
}

impl Drop for LanRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn run_lan_device_loop(
    config: LanConfig,
    device_id: String,
    backend: Arc<dyn DeviceBackend>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let initial_backoff = config.reconnect_initial;
    let max_backoff = config.reconnect_max.max(initial_backoff);
    let mut backoff = initial_backoff;
    let mut session_seq: u64 = 0;

    loop {
        if shutdown_rx.try_recv().is_ok() {
            break;
        }
        let connect_result = tokio::select! {
            _ = &mut shutdown_rx => break,
            result = connect_lan_ws(&config) => result,
        };
        match connect_result {
            Ok(mut ws) => {
                backoff = initial_backoff;
                let descriptor = backend.descriptor();
                let register = Frame::control(ControlMsg::Register {
                    device_id: device_id.clone(),
                    name: descriptor.name.clone(),
                    platform: descriptor.platform,
                    model: descriptor.model.clone(),
                    os_version: descriptor.os_version.clone(),
                    serial: Some(descriptor.stable_key.clone()),
                    screen_width: None,
                    screen_height: None,
                    density_dpi: None,
                });
                if tokio::time::timeout(
                    config.send_timeout,
                    ws.send(Message::Binary(register.encode())),
                )
                .await
                .is_err()
                {
                    tracing::debug!(%device_id, "LAN register send failed");
                } else {
                    tracing::info!(
                        %device_id,
                        name = %descriptor.name,
                        platform = ?descriptor.platform,
                        server = %config.server_ws_url,
                        "registered device with LAN farm-server"
                    );
                    session_seq = session_seq.wrapping_add(1);
                    let session_id = format!("lan-{device_id}-{session_seq}");
                    let keep_running = run_lan_session(
                        &mut ws,
                        &config,
                        &device_id,
                        descriptor.platform,
                        backend.start_session(&device_id, &session_id),
                        &mut shutdown_rx,
                    )
                    .await;
                    if !keep_running {
                        let _ = ws.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    %device_id,
                    server = %config.server_ws_url,
                    %error,
                    "LAN farm-server connection attempt failed"
                );
            }
        }

        tokio::select! {
            _ = &mut shutdown_rx => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
}

async fn connect_lan_ws(
    config: &LanConfig,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    let mut request = config
        .server_ws_url
        .as_str()
        .into_client_request()
        .map_err(|error| format!("invalid LAN server URL: {error}"))?;
    if let Some(token) = &config.auth_token {
        let header_value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|error| format!("invalid auth token header: {error}"))?;
        request.headers_mut().insert(AUTHORIZATION, header_value);
    }
    let (ws, _) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect_async_with_config(request, None, true),
    )
    .await
    .map_err(|_| "LAN server connect timed out".to_string())?
    .map_err(|error| format!("LAN server connect failed: {error}"))?;
    Ok(ws)
}

// The server issues Acquire on the first control viewer, not for passive previews.
// Retain the keyframe request for every platform, and let iOS prepare input too.
fn viewer_changed(session: &crate::DeviceSession, platform: Platform, msg: ControlMsg) {
    if matches!(msg, ControlMsg::Acquire { .. }) {
        let _ = session.inbound.try_send(Frame::KeyframeReq);
    }
    if platform == Platform::Ios {
        let _ = session.inbound.try_send(Frame::control(msg));
    }
}

async fn run_lan_session(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    config: &LanConfig,
    device_id: &str,
    platform: Platform,
    mut session: crate::DeviceSession,
    shutdown_rx: &mut oneshot::Receiver<()>,
) -> bool {
    let mut ping = tokio::time::interval(config.ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; consume it so pings start after one interval.
    ping.tick().await;

    loop {
        tokio::select! {
            _ = &mut *shutdown_rx => {
                let _ = session.cancel.send(());
                return false;
            }
            outbound = session.outbound.recv() => {
                let Some(frame) = outbound else {
                    tracing::debug!(%device_id, "device capture session ended; will reconnect");
                    return true;
                };
                let bytes = frame.encode();
                if tokio::time::timeout(
                    config.send_timeout,
                    ws.send(Message::Binary(bytes)),
                )
                .await
                .map_or(true, |res| res.is_err())
                {
                    let _ = session.cancel.send(());
                    return true;
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        let Some(frame) = Frame::decode(&bytes) else {
                            continue;
                        };
                        match frame {
                            Frame::ControlFrame(_) => {
                                if let Some(msg) = frame.decode_control() {
                                    match msg {
                                        ControlMsg::Ping => {
                                            let pong = Frame::control(ControlMsg::Pong).encode();
                                            if tokio::time::timeout(
                                                config.send_timeout,
                                                ws.send(Message::Binary(pong)),
                                            )
                                            .await
                                            .map_or(true, |res| res.is_err())
                                            {
                                                let _ = session.cancel.send(());
                                                return true;
                                            }
                                        }
                                        ControlMsg::Acquire { .. } | ControlMsg::Release { .. } => {
                                            viewer_changed(&session, platform, msg);
                                        }
                                        ControlMsg::DevSettingRequest { .. }
                                        | ControlMsg::InstallAppRequest { .. }
                                        | ControlMsg::ViewerStats(_) => {
                                            let _ = session.inbound.try_send(frame);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Frame::InputEvent(event) => {
                                // Drop stale move samples under backpressure rather than
                                // stalling outbound video frames; keep Down/Up/Cancel intact.
                                if event.kind == InputKind::Move {
                                    let _ = session.inbound.try_send(Frame::InputEvent(event));
                                } else {
                                    let _ = tokio::time::timeout(
                                        Duration::from_millis(50),
                                        session.inbound.send(Frame::InputEvent(event)),
                                    )
                                    .await;
                                }
                            }
                            Frame::KeyEvent(_)
                            | Frame::TextInput(_)
                            | Frame::AppCommand { .. }
                            | Frame::KeyframeReq => {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(50),
                                    session.inbound.send(frame),
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(msg) = serde_json::from_str::<ControlMsg>(&text) {
                            match msg {
                                ControlMsg::Ping => {
                                    let pong = Frame::control(ControlMsg::Pong).encode();
                                    let _ = tokio::time::timeout(
                                        config.send_timeout,
                                        ws.send(Message::Binary(pong)),
                                    )
                                    .await;
                                }
                                ControlMsg::Acquire { .. } | ControlMsg::Release { .. } => {
                                    viewer_changed(&session, platform, msg);
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = tokio::time::timeout(
                            config.send_timeout,
                            ws.send(Message::Pong(payload)),
                        )
                        .await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        let _ = session.cancel.send(());
                        return true;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
            _ = ping.tick() => {
                let frame = Frame::control(ControlMsg::Ping).encode();
                if tokio::time::timeout(
                    config.send_timeout,
                    ws.send(Message::Binary(frame)),
                )
                .await
                .map_or(true, |res| res.is_err())
                {
                    let _ = session.cancel.send(());
                    return true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_http_and_ws_server_urls() {
        assert_eq!(
            normalize_lan_server_url("http://127.0.0.1:8080").unwrap(),
            "ws://127.0.0.1:8080/ws/devices"
        );
        assert_eq!(
            normalize_lan_server_url("https://farm.local/").unwrap(),
            "wss://farm.local/ws/devices"
        );
        assert_eq!(
            normalize_lan_server_url("ws://192.168.1.5:8080/ws/devices").unwrap(),
            "ws://192.168.1.5:8080/ws/devices"
        );
        assert!(normalize_lan_server_url("ftp://example.com").is_err());
        assert!(normalize_lan_server_url("   ").is_err());
    }

    #[test]
    fn builds_stable_lan_device_ids() {
        assert_eq!(
            lan_device_id(Platform::Android, "emulator-5554"),
            "android-emulator-5554"
        );
        assert_eq!(
            lan_device_id(Platform::Ios, "00008110-001234"),
            "ios-00008110-001234"
        );
        assert_eq!(
            lan_device_id(Platform::Android, "192.168.1.20:5555"),
            "android-192.168.1.20-5555"
        );
        assert_eq!(lan_device_id(Platform::Android, "fake-0"), "fake-0");
    }
}
