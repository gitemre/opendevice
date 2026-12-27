//! Small std-only helpers shared by the xtask subcommands.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Locate the workspace root by walking up from the current directory until a
/// `Cargo.toml` containing a `[workspace]` table is found. Falls back to the
/// current directory when nothing matches (e.g. when running outside a checkout).
pub fn workspace_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut dir = cwd.as_path();
    loop {
        let manifest = dir.join("Cargo.toml");
        if let Ok(text) = fs::read_to_string(&manifest)
            && text.lines().any(|line| line.trim() == "[workspace]")
        {
            return dir.to_path_buf();
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => return cwd,
        }
    }
}

/// Non-empty environment value.
pub fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub fn env_or(name: &str, default: &str) -> String {
    env_opt(name).unwrap_or_else(|| default.to_string())
}

pub fn home_dir() -> PathBuf {
    env_opt("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `command -v <name>`: search `PATH` for an executable file.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exts =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            for ext in exts.split(';').filter(|ext| !ext.is_empty()) {
                let candidate = dir.join(format!("{name}{ext}"));
                if is_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Resolve a command name or path the way the shell scripts did before using it:
/// bare names go through `PATH`, paths are returned as-is.
pub fn resolve_command(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if value.contains('/') || (cfg!(windows) && value.contains('\\')) {
        if is_executable(path) {
            return Some(path.to_path_buf());
        }
        // The scripts canonicalized the parent directory and re-joined the file name.
        let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty())?;
        let canonical = fs::canonicalize(dir).ok()?;
        let joined = canonical.join(path.file_name()?);
        return is_executable(&joined).then_some(joined);
    }
    which(value)
}

/// Run a command and treat a non-zero exit as an error.
pub fn run_checked(command: &mut Command, what: &str) -> anyhow::Result<ExitStatus> {
    let status = command.status()?;
    if !status.success() {
        anyhow::bail!("{what} failed ({})", describe_status(status));
    }
    Ok(status)
}

pub fn describe_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit {code}"),
        None => "terminated by signal".to_string(),
    }
}

/// Shell `$?` for a child: its exit code, or 128 + signal number.
pub fn status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// Parse a decimal integer exactly like `[[ "$x" =~ ^[0-9]+$ ]] && (( 10#$x > 0 ))`.
pub fn parse_uint(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// `^[0-9]+(\.[0-9]+)?$`
pub fn parse_number(value: &str) -> bool {
    let mut parts = value.split('.');
    let whole = parts.next().unwrap_or("");
    let frac = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    digits(whole) && frac.map(digits).unwrap_or(true)
}

/// `^[0-9]+(\.[0-9]+)*$`
pub fn is_dotted_version(value: &str) -> bool {
    !value.is_empty()
        && value
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Return the last `count` lines of a file (used for failure log dumps).
pub fn tail_lines(path: &Path, count: usize) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|line| line.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{parse_number, parse_uint};

    #[test]
    fn uint_parsing() {
        assert_eq!(parse_uint("0"), Some(0));
        assert_eq!(parse_uint("27190"), Some(27190));
        assert_eq!(parse_uint(""), None);
        assert_eq!(parse_uint("-1"), None);
        assert_eq!(parse_uint("12a"), None);
        assert_eq!(parse_uint(" 12"), None);
    }

    #[test]
    fn number_parsing() {
        assert!(parse_number("30"));
        assert!(parse_number("29.97"));
        assert!(!parse_number(""));
        assert!(!parse_number("30."));
        assert!(!parse_number(".5"));
        assert!(!parse_number("1.2.3"));
        assert!(!parse_number("-1"));
    }
}
