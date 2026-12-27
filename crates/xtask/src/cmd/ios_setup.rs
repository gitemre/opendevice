//! `xtask ios-setup`: install go-ios and the DeviceKit input runner.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, bail};

use crate::cmd::ios_devicekit::{self, DEFAULT_BUNDLE_ID};
use crate::util;

const HELP: &str = "\
usage: cargo xtask ios-setup [udid]

Install the go-ios helper used for physical iPhone screen streaming into the
git-ignored target/tools directory, verify the local capture toolchain, and
(when an iPhone is attached) sign + install the DeviceKit input runner.

Env: GO_IOS_VERSION (v1.3.2), IOS_UDID, IOS_BUNDLE_ID,
     IOS_DEVICEKIT_ARTIFACT, IOS_PROFILE, IOS_SIGN_IDENTITY.
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{HELP}");
        return Ok(0);
    }
    let root = util::workspace_root();
    let tools = root.join("target/tools");
    let ui_dir = tools.join("ios-ui");
    let go_ios_version = util::env_or("GO_IOS_VERSION", "v1.3.2");
    let udid_arg = args
        .first()
        .filter(|arg| !arg.is_empty())
        .cloned()
        .or_else(|| util::env_opt("IOS_UDID"));
    let bundle_id = util::env_or("IOS_BUNDLE_ID", DEFAULT_BUNDLE_ID);

    if util::which("go").is_none() {
        bail!("Go is required (brew install go)");
    }
    if util::which("ffmpeg").is_none() {
        bail!("ffmpeg is required (brew install ffmpeg)");
    }
    let xcode_ok = util::which("xcrun").is_some()
        && Command::new("xcrun")
            .args(["--find", "devicectl"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    if !xcode_ok {
        bail!("Xcode is required for devicectl/go-ios device access");
    }

    fs::create_dir_all(&tools)?;
    println!(
        "==> installing go-ios@{go_ios_version} into {}",
        tools.display()
    );
    let status = Command::new("go")
        .args([
            "install",
            &format!("github.com/danielpaulus/go-ios@{go_ios_version}"),
        ])
        .env("GOBIN", &tools)
        .status()
        .context("failed to run go install")?;
    if !status.success() {
        bail!("go install failed ({})", util::describe_status(status));
    }
    let goios = tools.join("go-ios");
    if !util::is_executable(&goios) {
        bail!("go-ios install did not produce {}", goios.display());
    }

    println!("go-ios: {}", goios.display());
    println!(
        "ffmpeg: {}",
        util::which("ffmpeg")
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    );
    println!();
    println!("connected physical devices:");
    // xcrun devicectl list devices 2>/dev/null | awk 'NR <= 2 || /physical/' || true
    if let Ok(output) = Command::new("xcrun")
        .args(["devicectl", "list", "devices"])
        .stderr(std::process::Stdio::null())
        .output()
        && output.status.success()
    {
        for (index, line) in String::from_utf8_lossy(&output.stdout).lines().enumerate() {
            if index < 2 || line.contains("physical") {
                println!("{line}");
            }
        }
    }
    println!();

    let udid = match udid_arg {
        Some(udid) => udid,
        None => match ios_devicekit::find_device(None)? {
            Some(udid) => udid,
            None => {
                println!("No connected physical iPhone found; skipping DeviceKit input setup.");
                println!(
                    "Connect, unlock and trust the iPhone, then re-run cargo xtask ios-setup."
                );
                println!();
                println!("next:");
                println!(
                    "  cargo xtask ios-capture <udid> > /tmp/ios.h264   # raw H.264 smoke test"
                );
                println!("  cargo run -p device-agent-android --example agent-host -- \\");
                println!("    --ios <udid> --device-id iphone --name 'iPhone'");
                return Ok(0);
            }
        },
    };

    fs::create_dir_all(&ui_dir)?;
    let ipa = if let Some(artifact) = util::env_opt("IOS_DEVICEKIT_ARTIFACT") {
        PathBuf::from(artifact)
    } else {
        println!("==> downloading DeviceKit runner");
        let output = Command::new(&goios)
            .args(["ui", "download", "devicekit", "--output"])
            .arg(&ui_dir)
            .output()
            .context("failed to run go-ios ui download")?;
        if !output.status.success() {
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            bail!("failed to download DeviceKit runner");
        }
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| anyhow::anyhow!("could not parse go-ios ui download output"))?;
        let artifact = json
            .get("downloaded")
            .and_then(|downloaded| downloaded.get(0))
            .and_then(|entry| entry.get("artifactPath"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("could not parse go-ios ui download output"))?;
        PathBuf::from(artifact)
    };
    if !ipa.is_file() {
        bail!("DeviceKit artifact not found: {}", ipa.display());
    }

    let signed_app = ui_dir.join("DeviceKit.app");
    println!("==> signing DeviceKit runner for UDID {udid}");
    let profile = util::env_opt("IOS_PROFILE");
    let identity = util::env_opt("IOS_SIGN_IDENTITY");
    let _ = ios_devicekit::sign_devicekit(
        &ipa.to_string_lossy(),
        &udid,
        &signed_app.to_string_lossy(),
        &bundle_id,
        profile.as_deref(),
        identity.as_deref(),
    )?;

    println!("==> installing DeviceKit runner on the iPhone");
    let output = Command::new("xcrun")
        .args(["devicectl", "device", "install", "app", "--device", &udid])
        .arg(&signed_app)
        .output()
        .context("failed to run xcrun devicectl install")?;
    if !output.status.success() {
        // The script merged stderr into stdout with 2>&1.
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        bail!(
            "failed to install DeviceKit runner (is the iPhone unlocked and Developer Mode enabled?)"
        );
    }
    fs::write(ui_dir.join("bundle-id"), format!("{bundle_id}\n"))?;
    println!("DeviceKit input runner installed: {bundle_id}");
    println!();
    println!("next:");
    println!("  cargo xtask ios-capture <udid> > /tmp/ios.h264   # raw H.264 smoke test");
    println!("  cargo run -p device-agent-android --example agent-host -- \\");
    println!("    --ios <udid> --device-id iphone --name 'iPhone'");
    println!();
    println!(
        "cargo xtask ios-capture starts the DeviceKit input runner automatically (IOS_INPUT=0 disables it)."
    );
    Ok(0)
}
