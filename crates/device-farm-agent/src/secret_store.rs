//! OS secret store abstraction for device private keys.
//!
//! [`KeyringStore`] wraps the platform secret store (macOS Keychain, Windows
//! Credential Manager, Linux Secret Service) through the `keyring` crate.
//! Callers must treat any store error as "store unavailable" and fall back to
//! the restricted-permission file keystore instead of losing a key.

use crate::AgentError;
use std::fmt;

/// Service name used for every entry written by the host agent.
pub const DEFAULT_SERVICE: &str = "landevicefarm-agent";

/// A place to keep small secrets (device private keys) outside the data dir.
pub trait SecretStore: Send + Sync {
    /// Returns the stored secret, or `None` when `account` has no entry.
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, AgentError>;

    /// Creates or replaces the secret for `account`.
    fn store(&self, account: &str, secret: &[u8]) -> Result<(), AgentError>;

    /// Removes the secret for `account`; a missing entry is not an error.
    fn delete(&self, account: &str) -> Result<(), AgentError>;
}

/// [`SecretStore`] backed by the native OS keychain.
#[derive(Debug)]
pub struct KeyringStore {
    service: String,
}

impl KeyringStore {
    /// Creates a store whose entries live under `service`.
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl Default for KeyringStore {
    fn default() -> Self {
        Self::new(DEFAULT_SERVICE)
    }
}

/// Generic error: never includes key material or the stored value.
fn store_error(operation: &str) -> AgentError {
    AgentError::Internal(format!("OS secret store {operation} failed"))
}

impl SecretStore for KeyringStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, AgentError> {
        let entry =
            keyring::Entry::new(&self.service, account).map_err(|_| store_error("access"))?;
        match entry.get_secret() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(store_error("read")),
        }
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<(), AgentError> {
        let entry =
            keyring::Entry::new(&self.service, account).map_err(|_| store_error("access"))?;
        entry.set_secret(secret).map_err(|_| store_error("write"))
    }

    fn delete(&self, account: &str) -> Result<(), AgentError> {
        let entry =
            keyring::Entry::new(&self.service, account).map_err(|_| store_error("access"))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(store_error("delete")),
        }
    }
}

/// One recorded [`MockStore`] call.
///
/// `Debug` is implemented manually: `Store` holds key material and must never
/// print the stored bytes (a failing `assert_eq!` on calls would otherwise leak
/// a private key into the test output).
#[derive(Clone, PartialEq, Eq)]
pub enum MockCall {
    Load(String),
    Store(String, Vec<u8>),
    Delete(String),
}

impl fmt::Debug for MockCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(account) => f.debug_tuple("Load").field(account).finish(),
            Self::Store(account, secret) => f
                .debug_tuple("Store")
                .field(account)
                .field(&format_args!("<redacted: {} bytes>", secret.len()))
                .finish(),
            Self::Delete(account) => f.debug_tuple("Delete").field(account).finish(),
        }
    }
}

#[derive(Default)]
struct MockState {
    entries: std::collections::HashMap<String, Vec<u8>>,
    fail_load: bool,
    fail_store: bool,
    fail_delete: bool,
    calls: Vec<MockCall>,
}

/// Programmable [`SecretStore`] for tests that records every call.
#[derive(Default)]
pub struct MockStore {
    state: std::sync::Mutex<MockState>,
}

impl MockStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds the entry returned by [`SecretStore::load`] for `account`.
    pub fn with_entry(self, account: &str, secret: impl Into<Vec<u8>>) -> Self {
        self.state
            .lock()
            .unwrap()
            .entries
            .insert(account.to_string(), secret.into());
        self
    }

    /// Makes every [`SecretStore::load`] call fail.
    pub fn fail_load(self) -> Self {
        self.state.lock().unwrap().fail_load = true;
        self
    }

    /// Makes every [`SecretStore::store`] call fail.
    pub fn fail_store(self) -> Self {
        self.state.lock().unwrap().fail_store = true;
        self
    }

    /// Makes every [`SecretStore::delete`] call fail.
    pub fn fail_delete(self) -> Self {
        self.state.lock().unwrap().fail_delete = true;
        self
    }

    /// Returns every call made so far, in order.
    pub fn calls(&self) -> Vec<MockCall> {
        self.state.lock().unwrap().calls.clone()
    }

    /// Returns the currently stored secret for `account`, if any.
    pub fn entry(&self, account: &str) -> Option<Vec<u8>> {
        self.state.lock().unwrap().entries.get(account).cloned()
    }
}

impl fmt::Debug for MockStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print stored secrets, even when a test panics with this value.
        f.debug_struct("MockStore").finish_non_exhaustive()
    }
}

impl SecretStore for MockStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, AgentError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(MockCall::Load(account.to_string()));
        if state.fail_load {
            return Err(AgentError::Internal(
                "mock secret store load failure".to_string(),
            ));
        }
        Ok(state.entries.get(account).cloned())
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<(), AgentError> {
        let mut state = self.state.lock().unwrap();
        state
            .calls
            .push(MockCall::Store(account.to_string(), secret.to_vec()));
        if state.fail_store {
            return Err(AgentError::Internal(
                "mock secret store store failure".to_string(),
            ));
        }
        state.entries.insert(account.to_string(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), AgentError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(MockCall::Delete(account.to_string()));
        if state.fail_delete {
            return Err(AgentError::Internal(
                "mock secret store delete failure".to_string(),
            ));
        }
        state.entries.remove(account);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_service_name_and_constructor() {
        assert_eq!(KeyringStore::default().service, DEFAULT_SERVICE);
        assert_eq!(
            KeyringStore::new("custom-service").service,
            "custom-service"
        );
    }

    #[test]
    fn keyring_store_debug_never_prints_secrets() {
        let store = KeyringStore::default();
        let debug = format!("{store:?}");
        assert!(debug.contains(DEFAULT_SERVICE));
        for secret in ["hunter2", "device-secret", "super-secret-value"] {
            assert!(!debug.contains(secret), "secret leaked in Debug: {debug}");
        }
    }

    #[test]
    fn mock_store_debug_redacts_entries() {
        let mock = MockStore::new().with_entry("device:a", b"super-secret-value".to_vec());
        let debug = format!("{mock:?}");
        assert!(
            !debug.contains("super-secret-value"),
            "secret leaked in Debug: {debug}"
        );
    }

    #[test]
    fn mock_call_debug_redacts_stored_bytes() {
        let secret = b"super-secret-value";
        let call = MockCall::Store("device:a".to_string(), secret.to_vec());
        let debug = format!("{call:?}");
        assert!(
            debug.contains("device:a"),
            "account should stay visible: {debug}"
        );
        assert!(
            debug.contains("redacted"),
            "stored bytes must be marked: {debug}"
        );
        assert!(
            !debug.contains(&format!("{secret:?}")),
            "secret bytes leaked in Debug: {debug}"
        );
    }

    /// Touches the real OS keychain. Run explicitly with
    /// `cargo test -p device-farm-agent real_keychain_round_trip -- --ignored`.
    /// Uses a unique service name and deletes every entry it creates.
    #[test]
    #[ignore = "touches the real OS keychain"]
    fn real_keychain_round_trip_is_opt_in() {
        let service = format!("landevicefarm-agent-test-{}", uuid::Uuid::new_v4());
        let store = KeyringStore::new(service);
        let account = "device:round-trip";
        let secret = b"round-trip-secret".to_vec();

        let result = (|| -> Result<(), AgentError> {
            store.delete(account)?;
            assert!(store.load(account)?.is_none());
            store.store(account, &secret)?;
            assert_eq!(store.load(account)?.unwrap(), secret);
            store.delete(account)?;
            assert!(store.load(account)?.is_none());
            Ok(())
        })();

        // Never leave an entry behind, even when an assertion failed.
        let _ = store.delete(account);
        result.unwrap();
    }
}
