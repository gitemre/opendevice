//! Shared iOS/go-ios helpers for the capture, setup and devicekit tasks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

use crate::util;

/// Expand a leading `~` like the Python and shell scripts did.
pub fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        return util::home_dir();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return util::home_dir().join(rest);
    }
    PathBuf::from(value)
}

/// Resolve `GOIOS`/PATH/`target/tools/go-ios`, then canonicalize like the scripts.
pub fn resolve_goios() -> anyhow::Result<PathBuf> {
    let root = util::workspace_root();
    let value = if let Some(value) = util::env_opt("GOIOS") {
        value
    } else if let Some(path) = util::which("go-ios") {
        path.to_string_lossy().into_owned()
    } else {
        let bundled = root.join("target/tools/go-ios");
        if util::is_executable(&bundled) {
            bundled.to_string_lossy().into_owned()
        } else {
            bail!("go-ios not found; run cargo xtask ios-setup");
        }
    };
    let resolved = util::resolve_command(&value)
        .ok_or_else(|| anyhow::anyhow!("go-ios not found: {value}"))?;
    if !util::is_executable(&resolved) {
        bail!("go-ios is not executable: {}", resolved.display());
    }
    Ok(resolved)
}

/// `lsof -nP -iTCP:<port> -sTCP:LISTEN` succeeded.
pub fn port_in_use(port: u16) -> bool {
    Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn tail_to_stderr(path: &Path, count: usize) {
    for line in util::tail_lines(path, count) {
        eprintln!("{line}");
    }
}

/// Extract an IPA with `ditto -x -k` into `work_dir`.
pub fn extract_ipa(ipa: &Path, work_dir: &Path) -> anyhow::Result<()> {
    let output = Command::new("ditto")
        .args(["-x", "-k"])
        .arg(ipa)
        .arg(work_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to run ditto for {}", ipa.display()))?;
    if !output.status.success() {
        bail!(
            "failed to extract {}: {}",
            ipa.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Canonicalize as much of `path` as exists, keeping the rest appended
/// (Python's `Path.resolve()` is non-strict).
pub fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            let mut out = canonical;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                suffix.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}
