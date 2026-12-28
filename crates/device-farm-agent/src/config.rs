//! Host agent configuration.

use crate::secret_store::{KeyringStore, SecretStore};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Per-user storage for device support files.
pub(crate) fn user_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|dir| PathBuf::from(dir).join("landevicefarm"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("landevicefarm")
            })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("landevicefarm"));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("landevicefarm")
            })
    }
}

/// Default idle timeout on the relay socket before reconnecting.
pub const DEFAULT_SOCKET_IDLE_TIMEOUT_SECS: u64 = 60;
/// Default deadline for the browser handshake (`AwaitingHello`/`AwaitingFinish`).
pub const DEFAULT_HANDSHAKE_TIMEOUT_SECS: u64 = 15;
/// Default timeout for a single outbound WebSocket send.
pub const DEFAULT_SEND_TIMEOUT_SECS: u64 = 10;

/// Configuration for the host agent runtime.
#[derive(Clone)]
pub struct AgentConfig {
    pub relay_url: String,
    pub enrollment_token: String,
    pub data_dir: PathBuf,
    pub reconnect_initial: Duration,
    pub reconnect_max: Duration,
    pub socket_idle_timeout: Duration,
    pub handshake_timeout: Duration,
    pub send_timeout: Duration,
    /// Where device private keys are kept; defaults to the OS secret store.
    pub secret_store: Arc<dyn SecretStore>,
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentConfig")
            .field("relay_url", &self.relay_url)
            .field("enrollment_token", &"<redacted>")
            .field("data_dir", &self.data_dir)
            .field("reconnect_initial", &self.reconnect_initial)
            .field("reconnect_max", &self.reconnect_max)
            .field("socket_idle_timeout", &self.socket_idle_timeout)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("send_timeout", &self.send_timeout)
            .field("secret_store", &"<configured>")
            .finish()
    }
}

impl AgentConfig {
    /// Creates a config with default reconnect backoff (1s initial, 4s max) and
    /// default socket idle/handshake/send timeouts.
    pub fn new(
        relay_url: impl Into<String>,
        enrollment_token: impl Into<String>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            relay_url: relay_url.into(),
            enrollment_token: enrollment_token.into(),
            data_dir,
            reconnect_initial: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(4),
            socket_idle_timeout: Duration::from_secs(DEFAULT_SOCKET_IDLE_TIMEOUT_SECS),
            handshake_timeout: Duration::from_secs(DEFAULT_HANDSHAKE_TIMEOUT_SECS),
            send_timeout: Duration::from_secs(DEFAULT_SEND_TIMEOUT_SECS),
            secret_store: Arc::new(KeyringStore::default()),
        }
    }

    /// Overrides the socket idle, handshake, and outbound send timeouts.
    pub fn with_timeouts(
        mut self,
        socket_idle_timeout: Duration,
        handshake_timeout: Duration,
        send_timeout: Duration,
    ) -> Self {
        self.socket_idle_timeout = socket_idle_timeout;
        self.handshake_timeout = handshake_timeout;
        self.send_timeout = send_timeout;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_enrollment_token() {
        let token = "super-secret-enrollment-token-123";
        let config = AgentConfig::new("wss://relay.example", token, PathBuf::from("/tmp/data"));
        let debug = format!("{config:?}");
        assert!(
            !debug.contains(token),
            "token leaked in Debug output: {debug}"
        );
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("<configured>"));
        assert!(debug.contains("wss://relay.example"));
    }

    #[test]
    fn timeout_defaults_and_overrides() {
        let config = AgentConfig::new("ws://relay", "token", PathBuf::from("/tmp/data"));
        assert_eq!(config.socket_idle_timeout, Duration::from_secs(60));
        assert_eq!(config.handshake_timeout, Duration::from_secs(15));
        assert_eq!(config.send_timeout, Duration::from_secs(10));

        let config = config.with_timeouts(
            Duration::from_millis(200),
            Duration::from_millis(300),
            Duration::from_millis(400),
        );
        assert_eq!(config.socket_idle_timeout, Duration::from_millis(200));
        assert_eq!(config.handshake_timeout, Duration::from_millis(300));
        assert_eq!(config.send_timeout, Duration::from_millis(400));
    }
}
