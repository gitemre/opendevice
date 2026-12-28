//! One-time migration for macOS agents started before the parent pipe existed.
//! Never signal a process based on its name or a stored PID alone.

use std::{path::Path, process::Command};

fn matches_orphan(row: &str, exe: &Path, base_url: &str) -> bool {
    let Some((parent, args)) = row.trim().split_once(char::is_whitespace) else {
        return false;
    };
    parent == "1" && args.trim() == format!("{} --server {base_url}", exe.display())
}

pub(super) fn stop_orphans(exe: &Path, base_url: &str, dir: &Path) {
    if !exe.is_absolute() {
        return;
    }
    let log = dir.join("agent.log");
    if !log.is_file() {
        return;
    }
    // Only consider writers to this user's app log. A standalone agent
    // running in a terminal or against another server must remain untouched.
    let Ok(writers) = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-d", "1,2", "-t"])
        .arg(log)
        .output()
    else {
        return;
    };
    for pid in String::from_utf8_lossy(&writers.stdout).lines() {
        if !pid.parse::<u32>().is_ok_and(|id| id > 1) {
            continue;
        }
        let Ok(info) = Command::new("/bin/ps")
            .args(["-ww", "-p", pid, "-o", "ppid=,command="])
            .output()
        else {
            continue;
        };
        if info.status.success()
            && matches_orphan(&String::from_utf8_lossy(&info.stdout), exe, base_url)
            && Command::new("/bin/kill")
                .args(["-TERM", pid])
                .status()
                .is_ok_and(|status| status.success())
        {
            tracing::info!(pid, "stopped orphaned OpenDevice USB agent");
        }
    }
}

#[test]
fn only_matches_adopted_children_with_exact_executable_and_arguments() {
    let exe = Path::new("/Applications/Open Device.app/Contents/MacOS/device-farm-agent");
    let url = "http://127.0.0.1:8080";
    let args = format!("{} --server {url}", exe.display());
    assert!(matches_orphan(&format!("  1  {args}\n"), exe, url));
    assert!(!matches_orphan(&format!(" 41  {args}"), exe, url));
    assert!(!matches_orphan(&format!("1 {args} --ios"), exe, url));
    assert!(!matches_orphan(
        &format!("1 {args}"),
        exe,
        "http://localhost:9090"
    ));
    assert!(!matches_orphan(
        &format!("1 {args}"),
        Path::new("/other/device-farm-agent"),
        url
    ));
}
