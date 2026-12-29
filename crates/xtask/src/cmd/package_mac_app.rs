//! `xtask package-mac-app`: package OpenDevice as a macOS `.app` bundle,
//! drag-to-install `.dmg`, and `.zip` archive with optional Apple Developer ID
//! signing, notarization, and stapling.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

use crate::util;

const HELP: &str = "\
usage: cargo xtask package-mac-app [--skip-build]

Package `farm`, `device-farm-agent`, and `farm-cli` as a self-contained macOS
app bundle with AppIcon.icns (plus `scrcpy-server.jar` in Contents/Resources
when present), then build a drag-to-install `.dmg` and `.zip`.

Environment:
  APPLE_SIGN_IDENTITY   Optional Developer ID Application identity for hardened
                        runtime inside-out signing (defaults to ad-hoc `-`).
  NOTARY_PROFILE        Optional `xcrun notarytool` keychain profile name. When
                        set alongside APPLE_SIGN_IDENTITY, notarizes and staples
                        both `OpenDevice.app` and the `.dmg`.
  SCRCPY_SERVER         Optional explicit path to `scrcpy-server.jar`.

Output:
  target/OpenDevice.app
  target/OpenDevice-macos-<arch>.dmg
  target/OpenDevice-macos-<arch>.zip

For Windows, use `cargo xtask package-win`.
";

const BUNDLE_ID: &str = "dev.opendevice.app";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{HELP}");
        return Ok(0);
    }
    if !cfg!(target_os = "macos") {
        bail!("package-mac-app is macOS-only (on Windows use `cargo xtask package-win`)");
    }

    let skip_build = args.iter().any(|a| a == "--skip-build");
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };

    let root = util::workspace_root();
    let version = workspace_version(&root).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let app = root.join("target/OpenDevice.app");
    let dmg = root.join(format!("target/OpenDevice-macos-{arch}.dmg"));
    let zip = root.join(format!("target/OpenDevice-macos-{arch}.zip"));
    let dmg_stage = root.join("target/dmg-stage");

    if !skip_build {
        println!("==> building farm, device-farm-agent, and farm-cli (release)");
        let cargo = util::env_opt("CARGO").unwrap_or_else(|| "cargo".to_string());
        let mut build = Command::new(cargo);
        build
            .args([
                "build",
                "--release",
                "-p",
                "farm-app",
                "--bin",
                "farm",
                "-p",
                "device-farm-agent",
                "--bin",
                "device-farm-agent",
                "-p",
                "farm-cli",
                "--bin",
                "farm-cli",
            ])
            .current_dir(&root);
        util::run_checked(&mut build, "cargo build release binaries")?;
    }

    println!("==> assembling {}", app.display());
    if app.exists() {
        fs::remove_dir_all(&app)?;
    }
    if dmg.exists() {
        fs::remove_file(&dmg)?;
    }
    if zip.exists() {
        fs::remove_file(&zip)?;
    }
    fs::create_dir_all(app.join("Contents/MacOS"))?;
    fs::create_dir_all(app.join("Contents/Resources"))?;
    for bin in ["farm", "device-farm-agent", "farm-cli"] {
        fs::copy(
            root.join("target/release").join(bin),
            app.join("Contents/MacOS").join(bin),
        )
        .with_context(|| format!("failed to copy target/release/{bin}"))?;
    }

    fs::copy(
        root.join("crates/farm-wall/assets/fonts/OpenMono-OFL.txt"),
        app.join("Contents/Resources/OpenMono-OFL.txt"),
    )
    .context("failed to bundle the OpenMono font license")?;

    let icns = root.join("assets/icons/OpenDevice.icns");
    if icns.is_file() {
        fs::copy(&icns, app.join("Contents/Resources/AppIcon.icns"))
            .context("failed to bundle OpenDevice.icns")?;
        println!("  bundled AppIcon.icns from {}", icns.display());
    } else {
        println!(
            "  warning: {} not found; bundle will use generic icon",
            icns.display()
        );
    }

    if let Some(scrcpy_jar) = find_scrcpy_server(&root) {
        fs::copy(
            &scrcpy_jar,
            app.join("Contents/Resources/scrcpy-server.jar"),
        )
        .context("failed to bundle scrcpy-server.jar")?;
        println!(
            "  bundled scrcpy-server.jar from {}",
            scrcpy_jar.display()
        );
    } else {
        println!(
            "  warning: scrcpy-server not found (Android mirroring will require Homebrew scrcpy)"
        );
    }

    fs::write(app.join("Contents/Info.plist"), info_plist(&version))?;

    let identity = util::env_opt("APPLE_SIGN_IDENTITY");
    let notary_profile = util::env_opt("NOTARY_PROFILE");

    if util::which("codesign").is_some() {
        sign_app(&app, identity.as_deref())?;
    }

    if let (Some(_), Some(profile)) = (identity.as_deref(), notary_profile.as_deref()) {
        println!("==> notarizing {}", app.display());
        let notary_zip = root.join("target/OpenDevice-notary-app.zip");
        if notary_zip.exists() {
            let _ = fs::remove_file(&notary_zip);
        }
        let mut ditto = Command::new("ditto");
        ditto
            .args(["-c", "-k", "--keepParent"])
            .arg(&app)
            .arg(&notary_zip);
        util::run_checked(&mut ditto, "ditto app for notarization")?;
        let res = notarize_and_staple(&notary_zip, &app, profile);
        let _ = fs::remove_file(&notary_zip);
        res?;
    }

    println!("==> creating {}", dmg.display());
    build_dmg(&app, &dmg_stage, &dmg)?;

    if let Some(id) = identity.as_deref()
        && util::which("codesign").is_some()
    {
        println!("==> signing {}", dmg.display());
        let mut sign = Command::new("codesign");
        sign.args(["--force", "--timestamp", "--sign", id])
            .arg(&dmg);
        util::run_checked(&mut sign, "codesign dmg")?;

        if let Some(profile) = notary_profile.as_deref() {
            println!("==> notarizing {}", dmg.display());
            notarize_and_staple(&dmg, &dmg, profile)?;
        }
    }

    println!("==> zipping {}", zip.display());
    let mut ditto = Command::new("ditto");
    ditto.args(["-c", "-k", "--keepParent"]).arg(&app).arg(&zip);
    util::run_checked(&mut ditto, "ditto")?;

    println!("done:");
    println!("  {}", app.display());
    println!("  {}", dmg.display());
    println!("  {}", zip.display());
    Ok(0)
}

fn sign_app(app: &Path, identity: Option<&str>) -> anyhow::Result<()> {
    if let Some(id) = identity {
        println!("==> signing {} inside-out with Developer ID", app.display());
        // Sign nested helper binaries first, then the main bundle (Apple notarization requirement).
        for helper in ["Contents/MacOS/device-farm-agent", "Contents/MacOS/farm-cli"] {
            let bin = app.join(helper);
            let mut sign = Command::new("codesign");
            sign.args(["--force", "--options", "runtime", "--timestamp", "--sign", id])
                .arg(&bin);
            util::run_checked(&mut sign, &format!("codesign {helper}"))?;
        }
        let mut sign = Command::new("codesign");
        sign.args(["--force", "--options", "runtime", "--timestamp", "--sign", id])
            .arg(app);
        util::run_checked(&mut sign, "codesign OpenDevice.app")?;
    } else {
        let status = Command::new("codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(app)
            .stdout(Stdio::null())
            .status()
            .context("failed to run codesign")?;
        if !status.success() {
            bail!("codesign failed");
        }
    }

    let mut verify = Command::new("codesign");
    verify
        .args(["--verify", "--deep", "--strict"])
        .arg(app);
    util::run_checked(&mut verify, "codesign --verify")?;
    Ok(())
}

fn notarize_and_staple(submit_path: &Path, staple_target: &Path, profile: &str) -> anyhow::Result<()> {
    let mut submit = Command::new("xcrun");
    submit
        .args(["notarytool", "submit"])
        .arg(submit_path)
        .args(["--keychain-profile", profile, "--wait"]);
    util::run_checked(&mut submit, "xcrun notarytool submit")?;

    let mut staple = Command::new("xcrun");
    staple.args(["stapler", "staple"]).arg(staple_target);
    util::run_checked(&mut staple, "xcrun stapler staple")?;
    Ok(())
}

fn build_dmg(app: &Path, stage: &Path, dmg: &Path) -> anyhow::Result<()> {
    if stage.exists() {
        fs::remove_dir_all(stage)?;
    }
    fs::create_dir_all(stage)?;

    // Use `ditto` so macOS bundle symlinks, code signatures, and stapled
    // notarization tickets are preserved verbatim inside the DMG staging directory.
    let staged_app = stage.join("OpenDevice.app");
    let mut copy = Command::new("ditto");
    copy.arg(app).arg(&staged_app);
    util::run_checked(&mut copy, "ditto app into dmg staging")?;

    #[cfg(unix)]
    std::os::unix::fs::symlink("/Applications", stage.join("Applications"))
        .context("failed to create /Applications symlink in dmg staging")?;

    let mut hdiutil = Command::new("hdiutil");
    hdiutil
        .args(["create", "-volname", "OpenDevice", "-srcfolder"])
        .arg(stage)
        .args(["-ov", "-format", "UDZO"])
        .arg(dmg);
    let result = util::run_checked(&mut hdiutil, "hdiutil create dmg");
    let _ = fs::remove_dir_all(stage);
    result?;
    Ok(())
}

fn find_scrcpy_server(root: &Path) -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("SCRCPY_SERVER") {
        let p = std::path::PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        root.join("target/tools/android/scrcpy-server.jar"),
        std::path::PathBuf::from("/opt/homebrew/share/scrcpy/scrcpy-server"),
        std::path::PathBuf::from("/usr/local/share/scrcpy/scrcpy-server"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn workspace_version(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let line = text.lines().find(|line| line.starts_with("version = "))?;
    let mut parts = line.split('"');
    parts.next();
    parts.next().map(str::to_string)
}

fn info_plist(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>OpenDevice</string>
	<key>CFBundleDisplayName</key>
	<string>OpenDevice</string>
	<key>CFBundleIdentifier</key>
	<string>{BUNDLE_ID}</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>CFBundleExecutable</key>
	<string>farm</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>LSMinimumSystemVersion</key>
	<string>13.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSLocalNetworkUsageDescription</key>
	<string>OpenDevice discovers device servers and connects to phones on your local network.</string>
</dict>
</plist>
"#
    )
}
