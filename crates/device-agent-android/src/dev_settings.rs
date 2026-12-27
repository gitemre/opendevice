//! Android developer settings over adb: the host-side half of the Dev panel.
//!
//! Only the whitelisted catalog in `device_farm_protocol::dev_settings` is
//! accepted. The catalog carries the exact argv for every read/write, so a
//! request can never turn into an arbitrary shell command: the key must exist
//! in the table and the value must be one of its fixed choices.
//!
//! The JNI (on-device) path does not implement this yet: it ignores the
//! request event, so the wall's Dev panel is a host-agent (`agent-host`)
//! feature for now.

use std::process::Command;

use anyhow::{Context, Result, bail};
use device_farm_protocol::{
    dev_settings::{self, DevSettingEntry},
    types::{DevSettingAction, DevSettingValue},
};

/// Runs catalog commands against one device through the `adb` binary.
#[derive(Debug, Clone)]
pub struct AdbDevSettings {
    /// adb binary (tests point this at a fake script).
    pub adb: String,
    /// Optional `-s <serial>` selector.
    pub serial: Option<String>,
}

/// The agent's answer to one [`DevSettingAction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevSettingOutcome {
    pub ok: bool,
    pub message: String,
    pub values: Vec<DevSettingValue>,
}

impl AdbDevSettings {
    pub fn new(serial: Option<String>) -> Self {
        Self {
            adb: "adb".to_string(),
            serial,
        }
    }

    /// `adb [-s serial]` prefix shared by every command.
    fn base_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(serial) = &self.serial {
            args.push("-s".to_string());
            args.push(serial.clone());
        }
        args
    }

    /// Full argv for one catalog template, substituting `{value}`.
    ///
    /// The catalog guarantees `{value}` is a whole argument after the command
    /// word, and callers validate it against the entry's choices first.
    pub fn command_args(&self, template: &[&str], value: Option<&str>) -> Vec<String> {
        let mut args = self.base_args();
        for arg in template {
            match (*arg, value) {
                ("{value}", Some(value)) => args.push(value.to_string()),
                _ => args.push((*arg).to_string()),
            }
        }
        args
    }

    fn output(&self, args: &[String]) -> Result<String> {
        let output = Command::new(&self.adb)
            .args(args)
            .output()
            .with_context(|| format!("run {} {:?}", self.adb, args))?;
        if !output.status.success() {
            bail!(
                "adb exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Read one catalog entry as a canonical value.
    pub fn read(&self, entry: &DevSettingEntry) -> Result<Option<String>> {
        let raw = self.output(&self.command_args(entry.read_argv, None))?;
        if entry.key == "display_density" {
            return Ok(parse_density(&raw));
        }
        Ok(dev_settings::canonical_value(entry, &raw))
    }

    /// Read every catalog entry; unreadable entries report `None`.
    pub fn read_all(&self) -> Vec<DevSettingValue> {
        dev_settings::CATALOG
            .iter()
            .map(|entry| DevSettingValue {
                key: entry.key.to_string(),
                value: self.read(entry).ok().flatten(),
            })
            .collect()
    }

    /// Validate and write one entry (`write_argv` in order).
    pub fn write_value(&self, entry: &DevSettingEntry, value: &str) -> Result<()> {
        if !entry.writable() {
            bail!("{} is read-only", entry.key);
        }
        if !entry.allows(value) {
            bail!("{} does not accept {value:?}", entry.key);
        }
        for template in entry.write_argv {
            self.output(&self.command_args(template, Some(value)))?;
        }
        Ok(())
    }

    /// Execute one concrete (no-value) catalog command.
    fn run(&self, template: &[&str]) -> Result<()> {
        self.output(&self.command_args(template, None)).map(|_| ())
    }

    /// Run a request and gather the values afterwards.
    pub fn handle(&self, action: &DevSettingAction) -> DevSettingOutcome {
        match action {
            DevSettingAction::Read => {
                let values = self.read_all();
                outcome(true, format!("read {} settings", values.len()), values)
            }
            DevSettingAction::Set { key, value } => {
                let Some(entry) = dev_settings::entry(key) else {
                    return self.failure(format!("unknown setting {key:?}"));
                };
                match self.write_value(entry, value) {
                    Ok(()) => outcome(
                        true,
                        format!("{} = {}", entry.key, entry.value_label(value)),
                        self.read_all(),
                    ),
                    Err(err) => self.failure(format!("{}: {err}", entry.key)),
                }
            }
            DevSettingAction::QaPreset => {
                let mut applied = 0usize;
                let mut errors = Vec::new();
                for entry in dev_settings::CATALOG {
                    let Some(value) = entry.qa_value else {
                        continue;
                    };
                    match self.write_value(entry, value) {
                        Ok(()) => applied += 1,
                        Err(err) => errors.push(format!("{}: {err}", entry.key)),
                    }
                }
                self.summary("QA preset", applied, errors)
            }
            DevSettingAction::Reset => {
                let mut applied = 0usize;
                let mut errors = Vec::new();
                for entry in dev_settings::CATALOG
                    .iter()
                    .filter(|entry| entry.writable())
                {
                    let result = match entry.reset_argv {
                        Some(argv) => self.run(argv),
                        None => self.write_value(entry, entry.default_value),
                    };
                    match result {
                        Ok(()) => applied += 1,
                        Err(err) => errors.push(format!("{}: {err}", entry.key)),
                    }
                }
                self.summary("reset", applied, errors)
            }
        }
    }

    fn failure(&self, message: String) -> DevSettingOutcome {
        // No device round-trip on a rejected request, and a failed write may
        // have left adb unusable: the wall keeps its last known values.
        outcome(false, message, Vec::new())
    }

    fn summary(&self, label: &str, applied: usize, errors: Vec<String>) -> DevSettingOutcome {
        let ok = errors.is_empty();
        let message = if ok {
            format!("{label}: {applied} settings applied")
        } else {
            format!(
                "{label}: {applied} applied, {} failed ({})",
                errors.len(),
                errors.join("; ")
            )
        };
        outcome(ok, message, self.read_all())
    }
}

fn outcome(ok: bool, message: String, values: Vec<DevSettingValue>) -> DevSettingOutcome {
    DevSettingOutcome {
        ok,
        message,
        values,
    }
}

/// `wm density` prints `Physical density: N` and, when overridden,
/// `Override density: M`. The override wins; without one the physical value is
/// the current density.
fn parse_density(raw: &str) -> Option<String> {
    let mut physical = None;
    for line in raw.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Override density:") {
            let value = value.trim();
            if !value.is_empty() && value != "0" {
                return Some(value.to_string());
            }
        } else if let Some(value) = line.strip_prefix("Physical density:") {
            let value = value.trim();
            if !value.is_empty() {
                physical = Some(value.to_string());
            }
        }
    }
    physical
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "landevicefarm-devsettings-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes an executable fake `adb` that appends its argv to `record` and
    /// then answers with `body` (a shell snippet).
    fn fake_adb(dir: &TempDir, body: &str) -> (String, PathBuf) {
        let record = dir.path().join("argv.log");
        let script = dir.path().join("adb");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{}\n",
                record.display(),
                body
            ),
        )
        .expect("write fake adb");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake adb");
        }
        (script.to_string_lossy().into_owned(), record)
    }

    fn recorded(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn settings(adb: String) -> AdbDevSettings {
        AdbDevSettings {
            adb,
            serial: Some("emulator-5554".to_string()),
        }
    }

    #[test]
    fn command_args_prefix_the_serial_and_substitute_the_value() {
        let dev = AdbDevSettings::new(Some("ABC123".into()));
        assert_eq!(
            dev.command_args(
                &["shell", "settings", "get", "system", "show_touches"],
                None
            ),
            [
                "-s",
                "ABC123",
                "shell",
                "settings",
                "get",
                "system",
                "show_touches"
            ]
        );
        assert_eq!(
            dev.command_args(
                &[
                    "shell",
                    "settings",
                    "put",
                    "system",
                    "show_touches",
                    "{value}"
                ],
                Some("1")
            ),
            [
                "-s",
                "ABC123",
                "shell",
                "settings",
                "put",
                "system",
                "show_touches",
                "1"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn set_runs_only_the_catalog_command() {
        let dir = TempDir::new();
        let (adb, record) = fake_adb(&dir, "echo 1");
        let dev = settings(adb);

        let outcome = dev.handle(&DevSettingAction::Set {
            key: "show_touches".to_string(),
            value: "1".to_string(),
        });
        assert!(outcome.ok, "{}", outcome.message);
        assert_eq!(outcome.message, "show_touches = On");
        assert!(outcome.values.iter().any(|v| v.key == "show_touches"));

        let lines = recorded(&record);
        assert!(
            lines
                .contains(&"-s emulator-5554 shell settings put system show_touches 1".to_string()),
            "{lines:?}"
        );
        // Every invocation is a catalog command, never a caller-supplied word.
        assert!(
            lines
                .iter()
                .all(|line| line.starts_with("-s emulator-5554 shell "))
        );
    }

    #[cfg(unix)]
    #[test]
    fn unknown_key_and_value_never_reach_adb() {
        let dir = TempDir::new();
        let (adb, record) = fake_adb(&dir, "echo 1");
        let dev = settings(adb);

        for action in [
            DevSettingAction::Set {
                key: "rm_rf".to_string(),
                value: "1".to_string(),
            },
            DevSettingAction::Set {
                key: "show_touches".to_string(),
                value: "1; reboot".to_string(),
            },
            DevSettingAction::Set {
                key: "adb_enabled".to_string(),
                value: "0".to_string(),
            },
        ] {
            let outcome = dev.handle(&action);
            assert!(!outcome.ok, "{action:?} must be rejected");
        }
        assert!(
            recorded(&record).is_empty(),
            "rejected requests must not run adb"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_parses_settings_and_density_override() {
        let dir = TempDir::new();
        let (adb, _record) = fake_adb(
            &dir,
            "case \"$*\" in\n  *'wm density'*) printf 'Physical density: 560\\nOverride density: 420\\n' ;;\n  *) echo 1.0 ;;\nesac",
        );
        let dev = settings(adb);

        let density = dev.read(dev_settings::entry("display_density").unwrap());
        assert_eq!(density.unwrap().as_deref(), Some("420"));
        let animations = dev.read(dev_settings::entry("window_animation_scale").unwrap());
        assert_eq!(animations.unwrap().as_deref(), Some("1"));
        let all = dev.read_all();
        assert_eq!(all.len(), dev_settings::CATALOG.len());
    }

    #[cfg(unix)]
    #[test]
    fn qa_preset_and_reset_apply_the_catalog() {
        let dir = TempDir::new();
        let (adb, record) = fake_adb(&dir, "echo 0");
        let dev = settings(adb);

        let qa = dev.handle(&DevSettingAction::QaPreset);
        assert!(qa.ok, "{}", qa.message);
        assert_eq!(qa.message, "QA preset: 5 settings applied");

        let reset = dev.handle(&DevSettingAction::Reset);
        assert!(reset.ok, "{}", reset.message);

        let lines = recorded(&record);
        for expected in [
            "shell settings put system show_touches 1",
            "shell settings put global window_animation_scale 0",
            "shell settings put global transition_animation_scale 0",
            "shell settings put global animator_duration_scale 0",
            "shell settings put global stay_on_while_plugged_in 3",
            "shell wm density reset",
            "shell settings put global adb_enabled",
        ] {
            let hit = lines.iter().any(|line| line.contains(expected));
            if expected.ends_with("adb_enabled") {
                assert!(!hit, "read-only entry must never be written: {lines:?}");
            } else {
                assert!(hit, "missing {expected:?} in {lines:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_adb_reports_the_error_without_values() {
        let dir = TempDir::new();
        let (adb, _record) = fake_adb(&dir, "echo boom >&2; exit 7");
        let dev = settings(adb);

        let outcome = dev.handle(&DevSettingAction::Set {
            key: "show_touches".to_string(),
            value: "1".to_string(),
        });
        assert!(!outcome.ok);
        assert!(outcome.message.contains("exit"), "{}", outcome.message);
        // A failed write may leave adb unusable: no follow-up reads.
        assert!(outcome.values.is_empty());
    }

    #[test]
    fn density_parser_prefers_the_override() {
        assert_eq!(
            parse_density("Physical density: 560\nOverride density: 420\n").as_deref(),
            Some("420")
        );
        assert_eq!(
            parse_density("Physical density: 560\n").as_deref(),
            Some("560")
        );
        assert_eq!(parse_density("").as_deref(), None);
    }
}
