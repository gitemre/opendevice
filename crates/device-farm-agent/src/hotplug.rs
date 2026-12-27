//! Unified Android + iOS discovery and live USB hot-plug watcher.
//!
//! Works identically with both [`AgentRuntime`] (WAN relay) and [`LanRuntime`]
//! (LAN `farm-server`) through the [`DeviceRegistry`] trait, so plugging or
//! unplugging Android or iOS devices dynamically updates the active device
//! list on macOS, Windows, and Linux without restarting the agent.

use std::{collections::HashSet, sync::Arc, time::Duration};

use device_farm_protocol::Platform;

use crate::{
    AgentError, AgentRuntime, DeviceBackend,
    android::{self, AndroidConfig},
    ios,
    lan::LanRuntime,
};

/// Default USB hot-plug polling interval.
pub const DEFAULT_HOTPLUG_INTERVAL: Duration = Duration::from_secs(2);

/// Coarse platform bucket used so Android and iOS discovery passes only
/// reconcile devices belonging to their own platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformFamily {
    Android,
    Ios,
}

impl PlatformFamily {
    pub fn from_platform(platform: Platform) -> Self {
        match platform {
            Platform::Android | Platform::EmulatorAndroid => Self::Android,
            Platform::Ios | Platform::EmulatorIos => Self::Ios,
        }
    }
}

/// Runtime sink that can attach newly discovered devices and detach unplugged ones.
pub trait DeviceRegistry: Send + Sync {
    fn attached_devices(&self) -> Vec<(String, Platform)>;
    fn attach_device(&self, backend: Arc<dyn DeviceBackend>) -> Result<String, AgentError>;
    fn detach_device_by_stable_key(&self, stable_key: &str) -> bool;
}

impl DeviceRegistry for AgentRuntime {
    fn attached_devices(&self) -> Vec<(String, Platform)> {
        AgentRuntime::attached_devices(self)
    }

    fn attach_device(&self, backend: Arc<dyn DeviceBackend>) -> Result<String, AgentError> {
        AgentRuntime::attach_device(self, backend)
    }

    fn detach_device_by_stable_key(&self, stable_key: &str) -> bool {
        AgentRuntime::detach_device_by_stable_key(self, stable_key)
    }
}

impl DeviceRegistry for LanRuntime {
    fn attached_devices(&self) -> Vec<(String, Platform)> {
        LanRuntime::attached_devices(self)
    }

    fn attach_device(&self, backend: Arc<dyn DeviceBackend>) -> Result<String, AgentError> {
        LanRuntime::attach_device(self, backend)
    }

    fn detach_device_by_stable_key(&self, stable_key: &str) -> bool {
        LanRuntime::detach_device_by_stable_key(self, stable_key)
    }
}

/// iOS discovery settings passed to [`DiscoveryConfig`].
#[derive(Clone)]
pub struct IosDiscoveryConfig {
    pub config: ios::IosConfig,
    pub legacy: Option<ios::LegacyConfig>,
}

/// Configuration for unified Android + iOS discovery and hot-plug polling.
#[derive(Clone)]
pub struct DiscoveryConfig {
    pub android: Option<AndroidConfig>,
    pub ios: Option<IosDiscoveryConfig>,
    /// When true, initial startup fails if Android prerequisites are missing.
    /// When false (auto-detect mode), missing Android tools log once and
    /// continue so iOS-only hosts work out of the box.
    pub android_required: bool,
    /// Same as `android_required`, for iOS / usbmuxd.
    pub ios_required: bool,
    pub poll_interval: Duration,
}

impl DiscoveryConfig {
    pub fn has_any(&self) -> bool {
        self.android.is_some() || self.ios.is_some()
    }
}

/// Outcome of one [`reconcile_family`] pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileStats {
    pub attached: usize,
    pub detached: usize,
}

/// Reconciles one platform family against a fresh discovery snapshot:
/// attaches newly connected devices and detaches any that disappeared.
pub fn reconcile_family(
    registry: &dyn DeviceRegistry,
    family: PlatformFamily,
    present_keys: &HashSet<String>,
    new_backends: Vec<Arc<dyn DeviceBackend>>,
) -> ReconcileStats {
    let mut stats = ReconcileStats::default();
    let attached_for_family: HashSet<String> = registry
        .attached_devices()
        .into_iter()
        .filter(|(_, platform)| PlatformFamily::from_platform(*platform) == family)
        .map(|(key, _)| key)
        .collect();

    for backend in new_backends {
        let descriptor = backend.descriptor();
        if attached_for_family.contains(&descriptor.stable_key) {
            continue;
        }
        match registry.attach_device(backend) {
            Ok(device_id) => {
                stats.attached += 1;
                tracing::info!(
                    %device_id,
                    stable_key = %descriptor.stable_key,
                    name = %descriptor.name,
                    platform = ?descriptor.platform,
                    "attached device via USB hot-plug"
                );
            }
            Err(error) => {
                tracing::warn!(
                    stable_key = %descriptor.stable_key,
                    %error,
                    "failed to attach hot-plugged device"
                );
            }
        }
    }

    for stale_key in attached_for_family
        .iter()
        .filter(|key| !present_keys.contains(*key))
    {
        if registry.detach_device_by_stable_key(stale_key) {
            stats.detached += 1;
            tracing::info!(
                stable_key = %stale_key,
                ?family,
                "detached unplugged device"
            );
        }
    }

    stats
}

/// Runs the initial discovery pass for all enabled platforms.
pub async fn initial_discover(
    config: &DiscoveryConfig,
) -> Result<Vec<Arc<dyn DeviceBackend>>, AgentError> {
    let mut all: Vec<Arc<dyn DeviceBackend>> = Vec::new();

    if let Some(android_cfg) = config.android.clone() {
        let result = tokio::task::spawn_blocking(move || android::discover(android_cfg))
            .await
            .map_err(|error| {
                AgentError::Internal(format!("Android discovery task failed: {error}"))
            })?;
        match result {
            Ok(backends) => {
                if backends.is_empty() && config.android_required {
                    tracing::warn!(
                        "Android enabled but no ready adb devices were found (watching for USB hot-plug)"
                    );
                }
                all.extend(
                    backends
                        .into_iter()
                        .map(|backend| Arc::new(backend) as Arc<dyn DeviceBackend>),
                );
            }
            Err(error) if config.android_required => return Err(error),
            Err(error) => {
                tracing::info!(
                    %error,
                    "Android auto-discovery unavailable on this host; will keep watching"
                );
            }
        }
    }

    if let Some(ios_cfg) = config.ios.clone() {
        match ios::discover_with_legacy(ios_cfg.config, ios_cfg.legacy).await {
            Ok(backends) => {
                if backends.is_empty() && config.ios_required {
                    tracing::warn!(
                        "iOS enabled but no USB iOS devices were found (watching for USB hot-plug)"
                    );
                }
                all.extend(backends);
            }
            Err(error) if config.ios_required => return Err(error),
            Err(error) => {
                tracing::info!(
                    %error,
                    "iOS auto-discovery unavailable on this host; will keep watching"
                );
            }
        }
    }

    Ok(all)
}

/// Spawns a background task that periodically polls enabled USB backends and
/// attaches/detaches devices live.
pub fn spawn_hotplug_watcher(
    registry: Arc<dyn DeviceRegistry>,
    config: DiscoveryConfig,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let interval = config.poll_interval.max(Duration::from_millis(250));
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate first tick because initial_discover just ran.
        ticker.tick().await;

        let mut last_android_err: Option<String> = None;
        let mut last_ios_err: Option<String> = None;

        loop {
            ticker.tick().await;

            if let Some(android_cfg) = config.android.clone() {
                let already_attached: HashSet<String> = registry
                    .attached_devices()
                    .into_iter()
                    .filter(|(_, platform)| {
                        PlatformFamily::from_platform(*platform) == PlatformFamily::Android
                    })
                    .map(|(key, _)| key)
                    .collect();

                let discovery = tokio::task::spawn_blocking(move || {
                    android::discover_with_skip(android_cfg, &already_attached)
                })
                .await;

                match discovery {
                    Ok(Ok((new_backends, present_keys))) => {
                        if last_android_err.take().is_some() {
                            tracing::info!("Android USB discovery recovered");
                        }
                        let boxed = new_backends
                            .into_iter()
                            .map(|backend| Arc::new(backend) as Arc<dyn DeviceBackend>)
                            .collect();
                        reconcile_family(
                            registry.as_ref(),
                            PlatformFamily::Android,
                            &present_keys,
                            boxed,
                        );
                    }
                    Ok(Err(error)) => {
                        let msg = error.to_string();
                        if last_android_err.as_deref() != Some(msg.as_str()) {
                            tracing::debug!(%error, "Android hot-plug poll failed; keeping attached devices");
                            last_android_err = Some(msg);
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Android hot-plug worker panicked");
                    }
                }
            }

            if let Some(ios_cfg) = config.ios.clone() {
                let already_attached: HashSet<String> = registry
                    .attached_devices()
                    .into_iter()
                    .filter(|(_, platform)| {
                        PlatformFamily::from_platform(*platform) == PlatformFamily::Ios
                    })
                    .map(|(key, _)| key)
                    .collect();

                match ios::discover_with_legacy(ios_cfg.config, ios_cfg.legacy).await {
                    Ok(backends) => {
                        if last_ios_err.take().is_some() {
                            tracing::info!("iOS USB discovery recovered");
                        }
                        let present_keys: HashSet<String> = backends
                            .iter()
                            .map(|backend| backend.descriptor().stable_key)
                            .collect();
                        let new_backends = backends
                            .into_iter()
                            .filter(|backend| {
                                !already_attached.contains(&backend.descriptor().stable_key)
                            })
                            .collect();
                        reconcile_family(
                            registry.as_ref(),
                            PlatformFamily::Ios,
                            &present_keys,
                            new_backends,
                        );
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        if last_ios_err.as_deref() != Some(msg.as_str()) {
                            tracing::debug!(%error, "iOS hot-plug poll failed; keeping attached devices");
                            last_ios_err = Some(msg);
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{DeviceDescriptor, DeviceSession};
    use tokio::sync::{mpsc, oneshot};

    struct StubBackend {
        key: String,
        platform: Platform,
    }

    impl StubBackend {
        fn boxed(key: &str, platform: Platform) -> Arc<dyn DeviceBackend> {
            Arc::new(Self {
                key: key.to_string(),
                platform,
            })
        }
    }

    impl DeviceBackend for StubBackend {
        fn descriptor(&self) -> DeviceDescriptor {
            DeviceDescriptor {
                stable_key: self.key.clone(),
                name: format!("Stub {}", self.key),
                platform: self.platform,
                model: None,
                os_version: None,
                capabilities: Vec::new(),
            }
        }

        fn start_session(&self, _device_id: &str, _session_id: &str) -> DeviceSession {
            let (_out_tx, out_rx) = mpsc::channel(1);
            let (in_tx, _in_rx) = mpsc::channel(1);
            let (cancel_tx, _cancel_rx) = oneshot::channel();
            DeviceSession {
                outbound: out_rx,
                inbound: in_tx,
                cancel: cancel_tx,
            }
        }
    }

    #[derive(Default)]
    struct MockRegistry {
        devices: Mutex<Vec<(String, Platform)>>,
    }

    impl DeviceRegistry for MockRegistry {
        fn attached_devices(&self) -> Vec<(String, Platform)> {
            self.devices.lock().unwrap().clone()
        }

        fn attach_device(&self, backend: Arc<dyn DeviceBackend>) -> Result<String, AgentError> {
            let d = backend.descriptor();
            let mut list = self.devices.lock().unwrap();
            if !list.iter().any(|(k, _)| k == &d.stable_key) {
                list.push((d.stable_key.clone(), d.platform));
            }
            Ok(d.stable_key)
        }

        fn detach_device_by_stable_key(&self, stable_key: &str) -> bool {
            let mut list = self.devices.lock().unwrap();
            let before = list.len();
            list.retain(|(k, _)| k != stable_key);
            list.len() < before
        }
    }

    #[test]
    fn reconcile_attaches_and_detaches_per_platform_without_touching_other_os() {
        let registry = MockRegistry::default();

        // Plug in one Android and one iPhone.
        let android_keys = HashSet::from(["pixel-1".to_string()]);
        let stats = reconcile_family(
            &registry,
            PlatformFamily::Android,
            &android_keys,
            vec![StubBackend::boxed("pixel-1", Platform::Android)],
        );
        assert_eq!(
            stats,
            ReconcileStats {
                attached: 1,
                detached: 0
            }
        );

        let ios_keys = HashSet::from(["iphone-1".to_string()]);
        let stats = reconcile_family(
            &registry,
            PlatformFamily::Ios,
            &ios_keys,
            vec![StubBackend::boxed("iphone-1", Platform::Ios)],
        );
        assert_eq!(
            stats,
            ReconcileStats {
                attached: 1,
                detached: 0
            }
        );

        // Re-polling with same devices is idempotent.
        let stats = reconcile_family(
            &registry,
            PlatformFamily::Android,
            &android_keys,
            vec![StubBackend::boxed("pixel-1", Platform::Android)],
        );
        assert_eq!(
            stats,
            ReconcileStats {
                attached: 0,
                detached: 0
            }
        );

        // Unplug pixel-1 and plug in pixel-2; iphone-1 must remain untouched.
        let android_keys_2 = HashSet::from(["pixel-2".to_string()]);
        let stats = reconcile_family(
            &registry,
            PlatformFamily::Android,
            &android_keys_2,
            vec![StubBackend::boxed("pixel-2", Platform::Android)],
        );
        assert_eq!(
            stats,
            ReconcileStats {
                attached: 1,
                detached: 1
            }
        );

        let attached = registry.attached_devices();
        assert_eq!(attached.len(), 2);
        assert!(attached.contains(&("pixel-2".to_string(), Platform::Android)));
        assert!(attached.contains(&("iphone-1".to_string(), Platform::Ios)));
    }
}
