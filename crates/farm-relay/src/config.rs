//! Relay configuration and defaults.

use std::time::Duration;

/// Default number of claim attempts allowed per IP per window.
pub const DEFAULT_CLAIM_LIMIT: u32 = 20;
/// Default claim rate-limit window in seconds.
pub const DEFAULT_CLAIM_WINDOW_SECS: u64 = 60;
/// Default maximum number of concurrently active primary sessions.
pub const DEFAULT_MAX_CONCURRENT_SESSIONS: usize = 50;
/// Default maximum number of concurrently active monitor sessions across the
/// relay. Monitors are deliberately budgeted apart from primary sessions so a
/// wall tile never blocks a developer.
pub const DEFAULT_MAX_CONCURRENT_MONITORS: usize = 50;
/// Default maximum concurrently active WebSocket connections per IP.
pub const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 100;
/// Default number of agent registration attempts allowed per IP per window.
pub const DEFAULT_REGISTER_LIMIT: u32 = 30;
/// Default agent registration rate-limit window in seconds.
pub const DEFAULT_REGISTER_WINDOW_SECS: u64 = 60;
/// Default maximum offer lifetime in milliseconds.
pub const DEFAULT_OFFER_TTL_MAX_MS: u64 = 300_000;
/// Default WebSocket keepalive ping interval in seconds.
pub const DEFAULT_PING_INTERVAL_SECS: u64 = 15;
/// Default idle timeout (no inbound traffic) before a socket is closed.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
/// Default cap on entries in each claim-window map.
pub const DEFAULT_CLAIM_WINDOWS_MAX_ENTRIES: usize = 4096;
/// Default number of claim attempts allowed per device per window.
pub const DEFAULT_DEVICE_CLAIM_LIMIT: u32 = 10;
/// Default per-device claim rate-limit window in seconds.
pub const DEFAULT_DEVICE_CLAIM_WINDOW_SECS: u64 = 60;
/// Default number of claim attempts allowed globally per window.
pub const DEFAULT_GLOBAL_CLAIM_LIMIT: u32 = 100;
/// Default global claim rate-limit window in seconds.
pub const DEFAULT_GLOBAL_CLAIM_WINDOW_SECS: u64 = 60;

/// Which client-IP header `farm-relay` trusts when `trust_proxy` is enabled.
///
/// Only honored when the direct TCP peer is a loopback, RFC1918 private,
/// link-local, or IPv6 ULA reverse-proxy address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrustedProxyHeader {
    /// Prefer `X-Real-IP`, falling back to the rightmost `X-Forwarded-For`
    /// entry (default for Caddy, nginx, HAProxy, and standard reverse proxies).
    /// Deliberately ignores `CF-Connecting-IP` so clients behind non-Cloudflare
    /// proxies cannot spoof it.
    #[default]
    XRealIp,
    /// Trust `CF-Connecting-IP` (only enable behind Cloudflare Proxy / Tunnel
    /// with origin IP lockdown).
    CfConnectingIp,
    /// Trust only the rightmost valid IP in `X-Forwarded-For`.
    XForwardedFor,
}

impl TrustedProxyHeader {
    /// Parses a CLI/env header mode (`x-real-ip`, `cf-connecting-ip`, or
    /// `x-forwarded-for`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "x-real-ip" | "real-ip" | "realip" | "" => Ok(Self::XRealIp),
            "cf-connecting-ip" | "cf" | "cloudflare" => Ok(Self::CfConnectingIp),
            "x-forwarded-for" | "xff" => Ok(Self::XForwardedFor),
            other => Err(format!(
                "invalid proxy header {other:?} (expected x-real-ip, cf-connecting-ip, or x-forwarded-for)"
            )),
        }
    }
}

/// Relay configuration. The enrollment token is never printed by `Debug`.
#[derive(Clone)]
pub struct RelayConfig {
    pub enrollment_token: String,
    pub claim_limit: u32,
    pub claim_window: Duration,
    pub max_concurrent_sessions: usize,
    pub max_concurrent_monitors: usize,
    pub max_connections_per_ip: usize,
    pub register_limit: u32,
    pub register_window: Duration,
    pub offer_ttl_max_ms: u64,
    pub ping_interval: Duration,
    pub idle_timeout: Duration,
    pub claim_windows_max_entries: usize,
    pub device_claim_limit: u32,
    pub device_claim_window: Duration,
    pub global_claim_limit: u32,
    pub global_claim_window: Duration,
    /// When true (and the direct TCP peer is a loopback/private proxy IP),
    /// extract the client IP for rate limiting using `trust_proxy_header`.
    pub trust_proxy: bool,
    /// Which proxy header to honor when `trust_proxy` is enabled.
    pub trust_proxy_header: TrustedProxyHeader,
}

impl RelayConfig {
    /// Creates a config with the default limits for the given operator
    /// enrollment token.
    pub fn new(enrollment_token: impl Into<String>) -> Self {
        Self {
            enrollment_token: enrollment_token.into(),
            claim_limit: DEFAULT_CLAIM_LIMIT,
            claim_window: Duration::from_secs(DEFAULT_CLAIM_WINDOW_SECS),
            max_concurrent_sessions: DEFAULT_MAX_CONCURRENT_SESSIONS,
            max_concurrent_monitors: DEFAULT_MAX_CONCURRENT_MONITORS,
            max_connections_per_ip: DEFAULT_MAX_CONNECTIONS_PER_IP,
            register_limit: DEFAULT_REGISTER_LIMIT,
            register_window: Duration::from_secs(DEFAULT_REGISTER_WINDOW_SECS),
            offer_ttl_max_ms: DEFAULT_OFFER_TTL_MAX_MS,
            ping_interval: Duration::from_secs(DEFAULT_PING_INTERVAL_SECS),
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            claim_windows_max_entries: DEFAULT_CLAIM_WINDOWS_MAX_ENTRIES,
            device_claim_limit: DEFAULT_DEVICE_CLAIM_LIMIT,
            device_claim_window: Duration::from_secs(DEFAULT_DEVICE_CLAIM_WINDOW_SECS),
            global_claim_limit: DEFAULT_GLOBAL_CLAIM_LIMIT,
            global_claim_window: Duration::from_secs(DEFAULT_GLOBAL_CLAIM_WINDOW_SECS),
            trust_proxy: false,
            trust_proxy_header: TrustedProxyHeader::XRealIp,
        }
    }

    /// Overrides the WebSocket keepalive ping interval (tests use short values).
    pub fn with_ping_interval(mut self, ping_interval: Duration) -> Self {
        self.ping_interval = ping_interval;
        self
    }

    /// Overrides the idle timeout (tests use short values).
    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Overrides the cap on entries in each claim-window map.
    pub fn with_claim_windows_max_entries(mut self, max_entries: usize) -> Self {
        self.claim_windows_max_entries = max_entries;
        self
    }

    /// Overrides the maximum concurrently active connections per IP.
    pub fn with_max_connections_per_ip(mut self, max_connections: usize) -> Self {
        self.max_connections_per_ip = max_connections;
        self
    }

    /// Overrides the per-IP agent registration limit and window.
    pub fn with_register_limit(mut self, limit: u32, window: Duration) -> Self {
        self.register_limit = limit;
        self.register_window = window;
        self
    }

    /// Overrides the per-device claim limit and window.
    pub fn with_device_claim(mut self, limit: u32, window: Duration) -> Self {
        self.device_claim_limit = limit;
        self.device_claim_window = window;
        self
    }

    /// Overrides the global claim limit and window.
    pub fn with_global_claim(mut self, limit: u32, window: Duration) -> Self {
        self.global_claim_limit = limit;
        self.global_claim_window = window;
        self
    }

    /// Enables or disables reverse-proxy client IP extraction for rate limits.
    pub fn with_trust_proxy(mut self, trust_proxy: bool) -> Self {
        self.trust_proxy = trust_proxy;
        self
    }

    /// Chooses which proxy header is honored when `trust_proxy` is enabled.
    pub fn with_trust_proxy_header(mut self, header: TrustedProxyHeader) -> Self {
        self.trust_proxy_header = header;
        self
    }
}

impl std::fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig")
            .field("enrollment_token", &"<redacted>")
            .field("claim_limit", &self.claim_limit)
            .field("claim_window", &self.claim_window)
            .field("max_concurrent_sessions", &self.max_concurrent_sessions)
            .field("max_concurrent_monitors", &self.max_concurrent_monitors)
            .field("max_connections_per_ip", &self.max_connections_per_ip)
            .field("register_limit", &self.register_limit)
            .field("register_window", &self.register_window)
            .field("offer_ttl_max_ms", &self.offer_ttl_max_ms)
            .field("ping_interval", &self.ping_interval)
            .field("idle_timeout", &self.idle_timeout)
            .field("claim_windows_max_entries", &self.claim_windows_max_entries)
            .field("device_claim_limit", &self.device_claim_limit)
            .field("device_claim_window", &self.device_claim_window)
            .field("global_claim_limit", &self.global_claim_limit)
            .field("global_claim_window", &self.global_claim_window)
            .field("trust_proxy", &self.trust_proxy)
            .field("trust_proxy_header", &self.trust_proxy_header)
            .finish()
    }
}
