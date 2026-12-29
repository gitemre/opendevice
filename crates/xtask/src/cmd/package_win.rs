//! `xtask package-win`: package the Windows release bundle (`farm.exe`,
//! `device-farm-agent.exe`, `farm-cli.exe`, plus `scrcpy-server.jar` if present).

use std::fs;
use std::process::Command;

use anyhow::{Context, bail};

use crate::util;

const HELP: &str = "\
usage: cargo xtask package-win [--skip-build]

Build and bundle `farm.exe`, `device-farm-agent.exe`, and `farm-cli.exe` into
a portable Windows zip archive and (when Inno Setup `iscc` is installed) a
double-click `OpenDevice-Setup-x64.exe` installer.

Output:
  target/opendevice-windows/
  target/OpenDevice-windows-x64.zip
  target/OpenDevice-Setup-x64.exe (when `iscc` is found)

If `target/tools/android/scrcpy-server.jar` exists, it is bundled alongside
`device-farm-agent.exe` so Android capture works out of the box.
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{HELP}");
        return Ok(0);
    }
    if !cfg!(target_os = "windows") {
        bail!("package-win must be run on Windows (builds native .exe binaries)");
    }

    let skip_build = args.iter().any(|a| a == "--skip-build");
    let root = util::workspace_root();
    let version = workspace_version(&root).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let stage = root.join("target/opendevice-windows");
    let zip = root.join("target/OpenDevice-windows-x64.zip");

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

    println!("==> staging {}", stage.display());
    if stage.exists() && fs::remove_dir_all(&stage).is_err() {
        // On Windows, an open Explorer window or shell CWD can lock the folder
        // itself; remove every entry inside instead so packaging still succeeds.
        for entry in fs::read_dir(&stage)? {
            let path = entry?.path();
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    }
    if zip.exists() {
        fs::remove_file(&zip)?;
    }
    fs::create_dir_all(&stage)?;

    for bin in ["farm.exe", "device-farm-agent.exe", "farm-cli.exe"] {
        fs::copy(root.join("target/release").join(bin), stage.join(bin))
            .with_context(|| format!("failed to copy target/release/{bin}"))?;
    }

    if let Some(scrcpy_jar) = find_scrcpy_server(&root) {
        fs::copy(&scrcpy_jar, stage.join("scrcpy-server.jar"))
            .context("failed to copy scrcpy-server.jar")?;
        println!("  bundled scrcpy-server.jar from {}", scrcpy_jar.display());
    } else {
        println!(
            "  warning: scrcpy-server not found (Android mirroring will require WinGet scrcpy)"
        );
    }

    let ico = root.join("assets/icons/OpenDevice.ico");
    if ico.is_file() {
        fs::copy(&ico, stage.join("OpenDevice.ico")).context("failed to copy OpenDevice.ico")?;
    }

    fs::copy(
        root.join("crates/farm-wall/assets/fonts/OpenMono-OFL.txt"),
        stage.join("OpenMono-OFL.txt"),
    )
    .context("failed to bundle the OpenMono font license")?;

    for doc in ["README.md", "LICENSE"] {
        let src = root.join(doc);
        if src.is_file() {
            let _ = fs::copy(&src, stage.join(doc));
        }
    }

    println!("==> zipping {}", zip.display());
    let mut ps = Command::new("powershell");
    ps.args([
        "-NoProfile",
        "-Command",
        &format!(
            "Compress-Archive -Path '{}' -DestinationPath '{}' -Force",
            stage.display(),
            zip.display()
        ),
    ]);
    util::run_checked(&mut ps, "Compress-Archive")?;

    let iss = root.join("packaging/windows/opendevice.iss");
    let installer = root.join("target/OpenDevice-Setup-x64.exe");
    if iss.is_file()
        && let Some(iscc) = find_iscc()
    {
        println!("==> building installer {}", installer.display());
        let mut cmd = Command::new(iscc);
        cmd.arg(format!("/DAppVersion={version}"))
            .arg(format!("/DStageDir={}", stage.display()))
            .arg(format!("/DOutputDir={}", root.join("target").display()))
            .arg(&iss);
        util::run_checked(&mut cmd, "iscc")?;
    } else {
        println!("  note: Inno Setup (`iscc`) not found; skipping OpenDevice-Setup-x64.exe");
    }

    println!("done:");
    println!("  {}", stage.display());
    println!("  {}", zip.display());
    if installer.is_file() {
        println!("  {}", installer.display());
    }
    Ok(0)
}

fn workspace_version(root: &std::path::Path) -> Option<String> {
    let text = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let line = text.lines().find(|line| line.starts_with("version = "))?;
    let mut parts = line.split('"');
    parts.next();
    parts.next().map(str::to_string)
}

fn find_iscc() -> Option<std::path::PathBuf> {
    if let Some(found) = util::which("iscc") {
        return Some(found);
    }
    for candidate in [
        r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 6\ISCC.exe",
    ] {
        let p = std::path::PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn find_scrcpy_server(root: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("SCRCPY_SERVER") {
        let p = std::path::PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let local_jar = root.join("target/tools/android/scrcpy-server.jar");
    if local_jar.is_file() {
        return Some(local_jar);
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let winget = std::path::PathBuf::from(local)
            .join("Microsoft")
            .join("WinGet")
            .join("Packages");
        if let Ok(entries) = fs::read_dir(winget) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("Genymobile.scrcpy")
                    && let Ok(sub) = fs::read_dir(entry.path())
                {
                    for child in sub.flatten() {
                        for name in ["scrcpy-server", "scrcpy-server.jar"] {
                            let p = child.path().join(name);
                            if p.is_file() {
                                return Some(p);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        for rel in [
            r"scoop\apps\scrcpy\current\scrcpy-server",
            r"scoop\apps\scrcpy\current\scrcpy-server.jar",
        ] {
            let p = std::path::PathBuf::from(&profile).join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}
