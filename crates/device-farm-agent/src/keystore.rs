//! Persistent device key storage.

use crate::AgentError;
use crate::secret_store::{KeyringStore, SecretStore};
use device_farm_security::DeviceKeypair;
use std::io::Write;
use std::path::{Path, PathBuf};

fn validate_stable_key(stable_key: &str) -> Result<(), AgentError> {
    let valid = !stable_key.is_empty()
        && stable_key.len() <= 64
        && stable_key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(AgentError::Internal(
            "stable key must be 1..=64 ASCII alphanumerics, '-' or '_'".to_string(),
        ))
    }
}

fn keypair_from_bytes(bytes: &[u8]) -> Result<DeviceKeypair, AgentError> {
    let secret: [u8; 32] = bytes.try_into().map_err(|_| {
        AgentError::Internal(format!(
            "invalid device key length: expected 32 bytes, got {}",
            bytes.len()
        ))
    })?;
    Ok(DeviceKeypair::from_secret_bytes(secret))
}

fn create_keys_dir(keys_dir: &Path) -> Result<(), AgentError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(keys_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(keys_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_new_key_file(
    keys_dir: &Path,
    final_path: &Path,
    secret: &[u8; 32],
) -> Result<(), AgentError> {
    let temp_path: PathBuf = keys_dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let write_result = (|| -> Result<(), AgentError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(secret)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp_path, final_path)?;
        #[cfg(unix)]
        {
            let dir = std::fs::File::open(keys_dir)?;
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    write_result
}

/// Loads the device keypair for `stable_key`, creating it on first use.
///
/// Keys live in the OS secret store when it is available; the legacy
/// restricted-permission key file is migrated into it and kept as a fallback.
pub fn load_or_create_keypair(
    data_dir: &Path,
    stable_key: &str,
) -> Result<DeviceKeypair, AgentError> {
    // Development escape hatch: unsigned rebuilds change the binary's
    // designated requirement, so macOS re-prompts for keychain access every
    // time. `LDF_KEYSTORE=file` keeps the restricted-permission file store.
    if std::env::var("LDF_KEYSTORE").is_ok_and(|value| value.eq_ignore_ascii_case("file")) {
        return load_or_create_keypair_with(&UnavailableStore, data_dir, stable_key);
    }
    load_or_create_keypair_with(&KeyringStore::default(), data_dir, stable_key)
}

/// Always-unavailable store: forces the documented file fallback.
struct UnavailableStore;

impl SecretStore for UnavailableStore {
    fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, AgentError> {
        Err(AgentError::Internal(
            "OS secret store disabled by LDF_KEYSTORE=file".to_string(),
        ))
    }

    fn store(&self, _account: &str, _secret: &[u8]) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "OS secret store disabled by LDF_KEYSTORE=file".to_string(),
        ))
    }

    fn delete(&self, _account: &str) -> Result<(), AgentError> {
        Ok(())
    }
}

/// Like [`load_or_create_keypair`], but resolves the key through `store`.
///
/// Resolution order:
/// 1. the secret store entry (a malformed entry is an error, never a silent
///    regeneration, so the device ID cannot change),
/// 2. an existing key file (migrated into the store, removed only after the
///    store accepted it),
/// 3. a newly generated key (stored in the secret store, or written to the
///    file when the store is unavailable).
pub fn load_or_create_keypair_with(
    store: &dyn SecretStore,
    data_dir: &Path,
    stable_key: &str,
) -> Result<DeviceKeypair, AgentError> {
    validate_stable_key(stable_key)?;
    let account = format!("device:{stable_key}");

    let mut store_available = true;
    match store.load(&account) {
        Ok(Some(bytes)) => return keypair_from_bytes(&bytes),
        Ok(None) => {}
        Err(_) => {
            // Never overwrite an entry we could not read: keep the file path.
            store_available = false;
            tracing::warn!("OS secret store unavailable; falling back to the device key file");
        }
    }

    let keys_dir = data_dir.join("device-keys");
    let key_path = keys_dir.join(format!("{stable_key}.key"));

    if key_path.exists() {
        let bytes = std::fs::read(&key_path)?;
        let keypair = keypair_from_bytes(&bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
        }
        if store_available {
            match store.store(&account, &keypair.secret_bytes()) {
                Ok(()) => {
                    // The secret store now owns the key; the file is redundant.
                    let _ = std::fs::remove_file(&key_path);
                }
                Err(_) => {
                    tracing::warn!(
                        "could not migrate the device key to the OS secret store; keeping the key file"
                    );
                }
            }
        }
        return Ok(keypair);
    }

    let keypair = DeviceKeypair::generate();
    if store_available {
        match store.store(&account, &keypair.secret_bytes()) {
            Ok(()) => return Ok(keypair),
            Err(_) => {
                tracing::warn!(
                    "could not store the device key in the OS secret store; writing the key file"
                );
            }
        }
    }
    create_keys_dir(&keys_dir)?;
    write_new_key_file(&keys_dir, &key_path, &keypair.secret_bytes())?;
    Ok(keypair)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_store::{MockCall, MockStore};
    use std::io;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "device-farm-agent-keystore-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn account(stable_key: &str) -> String {
        format!("device:{stable_key}")
    }

    fn key_file(dir: &Path, stable_key: &str) -> PathBuf {
        dir.join("device-keys").join(format!("{stable_key}.key"))
    }

    fn write_key_file(dir: &Path, stable_key: &str, keypair: &DeviceKeypair) -> PathBuf {
        let path = key_file(dir, stable_key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, keypair.secret_bytes()).unwrap();
        path
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Runs `work` with a WARN-level subscriber that captures formatted logs.
    fn captured_warnings<T>(work: impl FnOnce() -> T) -> (T, String) {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, work);
        let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        (result, text)
    }

    #[test]
    fn store_hit_returns_same_device_id_and_never_touches_the_file() {
        let dir = temp_dir("store-hit");
        let file_keypair = DeviceKeypair::generate();
        let store_keypair = DeviceKeypair::generate();
        let path = write_key_file(&dir, "fake-0", &file_keypair);

        let store = MockStore::new().with_entry(&account("fake-0"), store_keypair.secret_bytes());
        let loaded = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();

        assert_eq!(loaded.secret_bytes(), store_keypair.secret_bytes());
        assert_eq!(loaded.device_id(), store_keypair.device_id());
        // The legacy file is neither read nor removed when the store has the key.
        assert_eq!(
            std::fs::read(&path).unwrap(),
            file_keypair.secret_bytes().to_vec()
        );
        assert_eq!(store.calls(), vec![MockCall::Load(account("fake-0"))]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_key_file_is_migrated_and_removed_after_store_succeeds() {
        let dir = temp_dir("migrate");
        let keypair = DeviceKeypair::generate();
        let path = write_key_file(&dir, "fake-0", &keypair);
        let store = MockStore::new();

        let loaded = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();

        assert_eq!(loaded.device_id(), keypair.device_id());
        assert_eq!(
            store.calls(),
            vec![
                MockCall::Load(account("fake-0")),
                MockCall::Store(account("fake-0"), keypair.secret_bytes().to_vec()),
            ]
        );
        assert_eq!(
            store.entry(&account("fake-0")).unwrap(),
            keypair.secret_bytes().to_vec()
        );
        assert!(!path.exists(), "migrated key file should be removed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_key_file_is_kept_when_store_fails() {
        let dir = temp_dir("migrate-fail");
        let keypair = DeviceKeypair::generate();
        let path = write_key_file(&dir, "fake-0", &keypair);
        let store = MockStore::new().fail_store();

        let (loaded, logs) =
            captured_warnings(|| load_or_create_keypair_with(&store, &dir, "fake-0"));
        let loaded = loaded.unwrap();

        assert_eq!(loaded.device_id(), keypair.device_id());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            keypair.secret_bytes().to_vec()
        );
        assert_eq!(
            store.calls(),
            vec![
                MockCall::Load(account("fake-0")),
                MockCall::Store(account("fake-0"), keypair.secret_bytes().to_vec()),
            ]
        );
        assert_eq!(
            logs.matches("WARN").count(),
            1,
            "expected exactly one warning: {logs}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generated_key_is_stored_without_creating_a_file() {
        let dir = temp_dir("generate-store");
        let store = MockStore::new();

        let loaded = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();

        let calls = store.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], MockCall::Load(account("fake-0")));
        match &calls[1] {
            MockCall::Store(name, bytes) => {
                assert_eq!(name, &account("fake-0"));
                assert_eq!(bytes, &loaded.secret_bytes().to_vec());
            }
            other => panic!("expected a store call, got {other:?}"),
        }
        assert_eq!(
            store.entry(&account("fake-0")).unwrap(),
            loaded.secret_bytes().to_vec()
        );
        assert!(!dir.join("device-keys").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generated_key_falls_back_to_file_when_store_fails() {
        let dir = temp_dir("generate-file");
        let store = MockStore::new().fail_store();

        let (first, logs) =
            captured_warnings(|| load_or_create_keypair_with(&store, &dir, "fake-0"));
        let first = first.unwrap();
        let path = key_file(&dir, "fake-0");
        assert_eq!(std::fs::read(&path).unwrap(), first.secret_bytes().to_vec());
        assert_eq!(
            logs.matches("WARN").count(),
            1,
            "expected exactly one warning: {logs}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // A second call reads the persisted file and keeps the same identity.
        let second = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();
        assert_eq!(first.device_id(), second.device_id());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_load_failure_falls_back_to_file_without_overwriting_the_store() {
        let dir = temp_dir("load-fail");
        let keypair = DeviceKeypair::generate();
        let path = write_key_file(&dir, "fake-0", &keypair);
        let store = MockStore::new().fail_load();

        let (loaded, logs) =
            captured_warnings(|| load_or_create_keypair_with(&store, &dir, "fake-0"));
        let loaded = loaded.unwrap();

        assert_eq!(loaded.device_id(), keypair.device_id());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            keypair.secret_bytes().to_vec()
        );
        // Only the failed read: an unreadable entry is never overwritten.
        assert_eq!(store.calls(), vec![MockCall::Load(account("fake-0"))]);
        assert_eq!(
            logs.matches("WARN").count(),
            1,
            "expected exactly one warning: {logs}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_store_entry_is_an_error_not_regeneration() {
        for bad_len in [31usize, 33] {
            let dir = temp_dir("corrupt-store");
            let store = MockStore::new().with_entry(&account("fake-0"), vec![0xabu8; bad_len]);

            assert!(load_or_create_keypair_with(&store, &dir, "fake-0").is_err());

            // The bad entry is left alone: no store overwrite and no file fallback.
            assert_eq!(store.calls(), vec![MockCall::Load(account("fake-0"))]);
            assert_eq!(
                store.entry(&account("fake-0")).unwrap(),
                vec![0xabu8; bad_len]
            );
            assert!(!key_file(&dir, "fake-0").exists());

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn creates_and_reloads_same_keypair_and_device_id() {
        let dir = temp_dir("reload");
        let store = MockStore::new();

        let first = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();
        let second = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();

        assert_eq!(first.secret_bytes(), second.secret_bytes());
        assert_eq!(first.public_key(), second.public_key());
        assert_eq!(first.device_id(), second.device_id());
        assert!(!dir.join("device-keys").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_stable_keys() {
        let dir = temp_dir("invalid");
        let store = MockStore::new();
        let too_long = "a".repeat(65);
        for key in [
            "",
            "a/b",
            "a\\b",
            "../x",
            "a.b",
            "a b",
            "é",
            "key\n",
            too_long.as_str(),
        ] {
            assert!(
                load_or_create_keypair_with(&store, &dir, key).is_err(),
                "expected invalid stable key to be rejected: {key:?}"
            );
        }
        assert!(
            store.calls().is_empty(),
            "invalid keys must not reach the store"
        );

        // Valid boundary key (64 chars) works.
        let valid = "A".repeat(64);
        assert!(load_or_create_keypair_with(&store, &dir, &valid).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_corrupted_key_files() {
        let dir = temp_dir("corrupt");
        let keys_dir = dir.join("device-keys");
        std::fs::create_dir_all(&keys_dir).unwrap();
        let store = MockStore::new();

        std::fs::write(keys_dir.join("short.key"), b"too short").unwrap();
        assert!(load_or_create_keypair_with(&store, &dir, "short").is_err());

        std::fs::write(keys_dir.join("long.key"), [0xabu8; 33]).unwrap();
        assert!(load_or_create_keypair_with(&store, &dir, "long").is_err());

        // Corrupted files are never overwritten or migrated.
        assert_eq!(
            store.calls(),
            vec![
                MockCall::Load(account("short")),
                MockCall::Load(account("long")),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sets_unix_permissions_on_key_file_and_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("permissions");
        let store = MockStore::new().fail_store();
        let _ = load_or_create_keypair_with(&store, &dir, "fake-0").unwrap();

        let keys_dir = dir.join("device-keys");
        let key_file = keys_dir.join("fake-0.key");

        let dir_mode = std::fs::metadata(&keys_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let file_mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
