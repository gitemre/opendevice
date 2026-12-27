//! End-to-end tests for `device-farm-agent --doctor`: the binary must print
//! the check table and exit 0/1 without a relay, enrollment token or data dir.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_device-farm-agent"))
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "device-farm-doctor-bin-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs the binary with `path` as PATH and without ambient tool overrides, so
/// the test controls exactly which `adb` the doctor sees.
fn doctor(path: &Path, args: &[&str]) -> Output {
    Command::new(binary())
        .args(args)
        .env("PATH", path)
        .env_remove("ADB")
        .env_remove("SCRCPY_SERVER")
        .env_remove("LDF_DATA_DIR")
        .env_remove("USBMUXD_SOCKET_ADDRESS")
        .output()
        .expect("run device-farm-agent")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn doctor_without_backends_needs_no_relay_or_token() {
    let path = temp_dir("empty");
    let output = doctor(&path, &["--doctor"]);
    let text = stdout(&output);
    assert!(
        output.status.success(),
        "stdout: {text}\nstderr: {}",
        stderr(&output)
    );
    assert!(
        text.contains("device-farm-agent prerequisite doctor"),
        "{text}"
    );
    assert!(text.contains("data directory writable"), "{text}");
    let _ = std::fs::remove_dir_all(path);
}

#[test]
fn doctor_android_fails_without_adb() {
    let path = temp_dir("no-adb");
    let missing_adb = path.join("missing-adb");
    let output = doctor(
        &path,
        &[
            "--doctor",
            "--android",
            "--adb",
            missing_adb.to_str().unwrap(),
        ],
    );
    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "stdout: {text}");
    assert!(text.contains("[fail] adb"), "{text}");
    assert!(text.contains("hint:"), "{text}");
    assert!(text.contains("required check(s) failed"), "{text}");
    let _ = std::fs::remove_dir_all(path);
}

#[cfg(unix)]
#[test]
fn doctor_android_passes_with_fake_adb_and_scrcpy_server() {
    use std::os::unix::fs::PermissionsExt;

    let bin = temp_dir("fake-bin");
    let adb = bin.join("adb");
    std::fs::write(
        &adb,
        "#!/bin/sh\n\
         if [ \"$1\" = \"devices\" ]; then\n\
           echo 'List of devices attached'\n\
           echo 'emulator-5554          device model:Pixel_8_Pro device:emu64xa transport_id:1'\n\
         fi\n",
    )
    .unwrap();
    std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
    let jar = bin.join("scrcpy-server.jar");
    std::fs::write(&jar, b"jar").unwrap();

    let output = doctor(
        &bin,
        &[
            "--doctor",
            "--android",
            "--scrcpy-server",
            jar.to_str().unwrap(),
        ],
    );
    let text = stdout(&output);
    assert!(
        output.status.success(),
        "stdout: {text}\nstderr: {}",
        stderr(&output)
    );
    assert!(text.contains("[ok] adb"), "{text}");
    assert!(text.contains("[ok] scrcpy-server"), "{text}");
    assert!(text.contains("attached Android devices"), "{text}");
    assert!(text.contains("emulator-5554"), "{text}");
    assert!(text.contains("all required checks passed"), "{text}");
    let _ = std::fs::remove_dir_all(bin);
}
