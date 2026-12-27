//! `xtask ios-devicekit`: find a connected iPhone and sign the DeviceKit
//! XCUITest runner for it (a Rust port of the former Python helper).
//!
//! The signer deliberately uses the Mac's existing Xcode signing assets
//! (keychain Apple Development identity + provisioning profile) through
//! `codesign`, so no p12 export is needed. `IOS_PROFILE`, `IOS_SIGN_IDENTITY`
//! and `IOS_BUNDLE_ID` can override discovery.

use std::collections::HashSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, bail};
use plist::{Dictionary, Value};
use sha1::{Digest, Sha1};

use crate::ios;
use crate::util;

pub const DEFAULT_BUNDLE_ID: &str = "com.deviceboxhq.goios.devicekit.runner";
const PROFILE_DIRS: &[&str] = &[
    "~/Library/Developer/Xcode/UserData/Provisioning Profiles",
    "~/Library/MobileDevice/Provisioning Profiles",
];
const BUNDLE_SUFFIXES: &[&str] = &["framework", "xctest", "appex", "bundle", "app"];
const MACHO_MAGICS: [[u8; 4]; 6] = [
    [0xcf, 0xfa, 0xed, 0xfe],
    [0xce, 0xfa, 0xed, 0xfe],
    [0xfe, 0xed, 0xfa, 0xcf],
    [0xfe, 0xed, 0xfa, 0xce],
    [0xca, 0xfe, 0xba, 0xbe],
    [0xca, 0xfe, 0xba, 0xbf],
];

const MAIN_HELP: &str = "\
usage: cargo xtask ios-devicekit <command> [options]

Find a connected iPhone and sign the DeviceKit XCUITest runner for it.

commands:
  find-device   print the connected physical iPhone UDID
  sign          sign a DeviceKit IPA for a device

Run `cargo xtask ios-devicekit <command> --help` for command options.
";

const FIND_HELP: &str = "\
usage: cargo xtask ios-devicekit find-device [--udid <udid>]

Prints the connected physical iPhone UDID.
Options:
  --udid <udid>   use this UDID instead of discovering one (default: $IOS_UDID)
";

const SIGN_HELP: &str = "\
usage: cargo xtask ios-devicekit sign --ipa <path> --udid <udid> --output <path>
       [--bundle-id <id>] [--profile <path>] [--identity <id>]

Signs a DeviceKit IPA for a device with the keychain identity and a
provisioning profile that matches the UDID and bundle id.

Options:
  --ipa <path>        DeviceKit IPA to sign (required)
  --udid <udid>       target device UDID (required)
  --output <path>     where to put the signed DeviceKit.app (required)
  --bundle-id <id>    bundle id to claim (default: $IOS_BUNDLE_ID or
                      com.deviceboxhq.goios.devicekit.runner)
  --profile <path>    provisioning profile override (default: $IOS_PROFILE)
  --identity <id>     codesigning identity sha or name (default: $IOS_SIGN_IDENTITY)
";

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    let Some(command) = args.first() else {
        eprint!("{MAIN_HELP}");
        return Ok(1);
    };
    let rest = &args[1..];
    match command.as_str() {
        "-h" | "--help" => {
            print!("{MAIN_HELP}");
            Ok(0)
        }
        "find-device" => run_find_device(rest),
        "sign" => run_sign(rest),
        other => {
            eprintln!("error: unknown command: {other}");
            eprint!("{MAIN_HELP}");
            Ok(2)
        }
    }
}

fn run_find_device(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{FIND_HELP}");
        return Ok(0);
    }
    let mut preferred = util::env_opt("IOS_UDID");
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(value) = crate::cli::option_value(arg, "--udid", args, &mut index)? {
            preferred = Some(value.to_string());
        } else {
            bail!("unrecognized arguments: {arg}");
        }
        index += 1;
    }
    match find_device(preferred.as_deref())? {
        Some(udid) => {
            println!("{udid}");
            Ok(0)
        }
        None => {
            eprintln!("no connected physical iPhone found");
            Ok(3)
        }
    }
}

fn run_sign(args: &[String]) -> anyhow::Result<i32> {
    if crate::cli::help_requested(args) {
        print!("{SIGN_HELP}");
        return Ok(0);
    }
    let mut ipa = None;
    let mut udid = None;
    let mut output = None;
    let mut bundle_id = util::env_opt("IOS_BUNDLE_ID");
    let mut profile = util::env_opt("IOS_PROFILE");
    let mut identity = util::env_opt("IOS_SIGN_IDENTITY");
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(value) = crate::cli::option_value(arg, "--ipa", args, &mut index)? {
            ipa = Some(value.to_string());
        } else if let Some(value) = crate::cli::option_value(arg, "--udid", args, &mut index)? {
            udid = Some(value.to_string());
        } else if let Some(value) = crate::cli::option_value(arg, "--output", args, &mut index)? {
            output = Some(value.to_string());
        } else if let Some(value) = crate::cli::option_value(arg, "--bundle-id", args, &mut index)?
        {
            bundle_id = Some(value.to_string());
        } else if let Some(value) = crate::cli::option_value(arg, "--profile", args, &mut index)? {
            profile = Some(value.to_string());
        } else if let Some(value) = crate::cli::option_value(arg, "--identity", args, &mut index)? {
            identity = Some(value.to_string());
        } else {
            bail!("unrecognized arguments: {arg}");
        }
        index += 1;
    }
    let ipa = ipa.context("--ipa is required")?;
    let udid = udid.context("--udid is required")?;
    let output = output.context("--output is required")?;
    let bundle_id = bundle_id.unwrap_or_else(|| DEFAULT_BUNDLE_ID.to_string());
    let path = sign_devicekit(
        &ipa,
        &udid,
        &output,
        &bundle_id,
        profile.as_deref(),
        identity.as_deref(),
    )?;
    println!("{}", path.display());
    Ok(0)
}

/// Print the first connected physical iPhone UDID, or `None` (exit code 3).
pub fn find_device(preferred: Option<&str>) -> anyhow::Result<Option<String>> {
    if let Some(preferred) = preferred.filter(|preferred| !preferred.is_empty()) {
        return Ok(Some(preferred.to_string()));
    }
    let temp = tempfile::Builder::new().prefix("ios-devlist-").tempdir()?;
    let json_path = temp.path().join("devices.json");
    let output = Command::new("xcrun")
        .args(["devicectl", "list", "devices", "--json-output"])
        .arg(&json_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run xcrun devicectl")?;
    if !output.status.success() {
        bail!(
            "xcrun devicectl list devices failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let data: serde_json::Value =
        serde_json::from_slice(&fs::read(&json_path)?).context("invalid devicectl JSON")?;

    let mut candidates = Vec::new();
    for device in data
        .get("result")
        .and_then(|result| result.get("devices"))
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let props = truthy(device.get("properties")).unwrap_or(&serde_json::Value::Null);
        let hardware = truthy(props.get("hardware"))
            .or_else(|| truthy(device.get("hardwareProperties")))
            .unwrap_or(&serde_json::Value::Null);
        if hardware.get("platform").and_then(serde_json::Value::as_str) != Some("iOS")
            || hardware.get("reality").and_then(serde_json::Value::as_str) != Some("physical")
        {
            continue;
        }
        let udid = hardware
            .get("udid")
            .and_then(serde_json::Value::as_str)
            .filter(|udid| !udid.is_empty())
            .or_else(|| device.get("identifier").and_then(serde_json::Value::as_str));
        let Some(udid) = udid else {
            continue;
        };
        let state = truthy(props.get("state"))
            .or_else(|| truthy(device.get("deviceProperties")))
            .unwrap_or(&serde_json::Value::Null);
        let connection = truthy(props.get("connection"))
            .or_else(|| truthy(device.get("connectionProperties")))
            .unwrap_or(&serde_json::Value::Null);
        candidates.push(Candidate {
            udid: udid.to_string(),
            name: state
                .get("name")
                .and_then(serde_json::Value::as_str)
                .or_else(|| device.get("name").and_then(serde_json::Value::as_str))
                .unwrap_or("iPhone")
                .to_string(),
            connected: connection
                .get("tunnelState")
                .and_then(serde_json::Value::as_str)
                == Some("connected"),
        });
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    if candidates.len() > 1 {
        let connected: Vec<&Candidate> = candidates
            .iter()
            .filter(|candidate| candidate.connected)
            .collect();
        if connected.len() == 1 {
            return Ok(Some(connected[0].udid.clone()));
        }
        let listing = candidates
            .iter()
            .map(|candidate| {
                format!(
                    "  {}  {}{}",
                    candidate.udid,
                    candidate.name,
                    if candidate.connected {
                        ""
                    } else {
                        "  (not connected)"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        bail!("multiple physical iPhones found; pass a UDID or set IOS_UDID:\n{listing}");
    }
    Ok(Some(candidates.remove(0).udid))
}

struct Candidate {
    udid: String,
    name: String,
    connected: bool,
}

/// Python truthiness for the `a or b` fallbacks: non-null, and not an empty
/// object/array/string.
fn truthy(value: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
    value.filter(|value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Object(map) => !map.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::String(text) => !text.is_empty(),
        _ => true,
    })
}

pub struct SigningAssets {
    pub path: PathBuf,
    pub profile: Value,
    pub sha: String,
    pub team: String,
    pub wildcard: bool,
    pub expiration: SystemTime,
}

fn decode_profile(path: &Path) -> anyhow::Result<Value> {
    let output = Command::new("security")
        .args(["cms", "-D", "-i"])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run security cms")?;
    if !output.status.success() {
        bail!("cannot decode provisioning profile {}", path.display());
    }
    Value::from_reader(Cursor::new(output.stdout))
        .map_err(|err| anyhow::anyhow!("invalid provisioning profile {}: {err}", path.display()))
}

/// Parse `security find-identity -v -p codesigning` output.
pub fn parse_identity_line(line: &str) -> Option<(String, String)> {
    let line = line.trim_start();
    let close = line.find(')')?;
    if close == 0 || !line[..close].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let rest = line[close + 1..].trim_start();
    let sha = rest.get(..40)?;
    if !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let rest = rest[40..].trim_start().trim_end();
    if !rest.starts_with('"') || !rest.ends_with('"') || rest.len() < 2 {
        return None;
    }
    Some((
        sha.to_ascii_lowercase(),
        rest[1..rest.len() - 1].to_string(),
    ))
}

fn codesigning_identities() -> anyhow::Result<Vec<(String, String)>> {
    let output = Command::new("security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
        .context("failed to run security find-identity")?;
    if !output.status.success() {
        bail!("security find-identity failed");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut identities: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some(identity) = parse_identity_line(line)
            && !identities.iter().any(|(sha, _)| *sha == identity.0)
        {
            identities.push(identity);
        }
    }
    Ok(identities)
}

fn profile_paths(override_path: Option<&str>) -> Vec<PathBuf> {
    if let Some(path) = override_path {
        return vec![ios::expand_tilde(path)];
    }
    let mut paths = Vec::new();
    for directory in PROFILE_DIRS {
        let directory = ios::expand_tilde(directory);
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("mobileprovision") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
}

pub fn profile_matches_bundle(entitlements: &Dictionary, team: &str, bundle_id: &str) -> bool {
    let Some(app_id) = entitlements
        .get("application-identifier")
        .and_then(Value::as_string)
    else {
        return false;
    };
    let prefix = format!("{team}.");
    let Some(pattern) = app_id.strip_prefix(&prefix) else {
        return false;
    };
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return bundle_id.starts_with(prefix);
    }
    pattern == bundle_id
}

pub fn select_signing_assets(
    udid: &str,
    bundle_id: &str,
    profile_override: Option<&str>,
    identity_override: Option<&str>,
) -> anyhow::Result<SigningAssets> {
    let mut identities = codesigning_identities()?;
    if let Some(override_value) = identity_override {
        let selected = identities
            .iter()
            .find(|(sha, name)| override_value.eq_ignore_ascii_case(sha) || override_value == name)
            .cloned();
        let selected = match selected {
            Some(selected) => selected,
            None if is_sha1(override_value) => (
                override_value.to_ascii_lowercase(),
                override_value.to_string(),
            ),
            None => {
                let available = identities
                    .iter()
                    .map(|(sha, name)| format!("  {sha}  {name}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                bail!(
                    "codesigning identity not found in keychain: {override_value}\navailable:\n{available}"
                );
            }
        };
        identities = vec![selected];
    }

    let now = SystemTime::now();
    let udid_lower = udid.to_lowercase();
    let mut candidates = Vec::new();
    let mut rejections = Vec::new();
    for path in profile_paths(profile_override) {
        if !path.is_file() {
            rejections.push(format!("{}: not found", path.display()));
            continue;
        }
        let profile = match decode_profile(&path) {
            Ok(profile) => profile,
            Err(err) => {
                rejections.push(err.to_string());
                continue;
            }
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let dictionary = profile.as_dictionary();
        let entitlements = dictionary
            .and_then(|dictionary| dictionary.get("Entitlements"))
            .and_then(Value::as_dictionary)
            .cloned()
            .unwrap_or_default();
        let Some(team) = dictionary
            .and_then(|dictionary| dictionary.get("TeamIdentifier"))
            .and_then(Value::as_array)
            .and_then(|teams| teams.first())
            .and_then(Value::as_string)
        else {
            rejections.push(format!("{name}: missing TeamIdentifier"));
            continue;
        };
        let Some(expiration) = dictionary
            .and_then(|dictionary| dictionary.get("ExpirationDate"))
            .and_then(Value::as_date)
            .map(SystemTime::from)
        else {
            rejections.push(format!("{name}: missing expiration date"));
            continue;
        };
        if expiration <= now {
            rejections.push(format!("{name}: expired"));
            continue;
        }
        let devices: HashSet<String> = dictionary
            .and_then(|dictionary| dictionary.get("ProvisionedDevices"))
            .and_then(Value::as_array)
            .map(|devices| {
                devices
                    .iter()
                    .filter_map(Value::as_string)
                    .map(str::to_lowercase)
                    .collect()
            })
            .unwrap_or_default();
        let provisions_all = dictionary
            .and_then(|dictionary| dictionary.get("ProvisionsAllDevices"))
            .and_then(Value::as_boolean)
            .unwrap_or(false);
        if !provisions_all && !devices.contains(&udid_lower) {
            rejections.push(format!("{name}: device UDID not provisioned"));
            continue;
        }
        if entitlements
            .get("get-task-allow")
            .and_then(Value::as_boolean)
            != Some(true)
        {
            rejections.push(format!("{name}: get-task-allow is not true"));
            continue;
        }
        if !profile_matches_bundle(&entitlements, team, bundle_id) {
            rejections.push(format!("{name}: app id does not match {bundle_id}"));
            continue;
        }
        let cert_hashes: HashSet<String> = dictionary
            .and_then(|dictionary| dictionary.get("DeveloperCertificates"))
            .and_then(Value::as_array)
            .map(|certs| {
                certs
                    .iter()
                    .filter_map(Value::as_data)
                    .map(sha1_hex)
                    .collect()
            })
            .unwrap_or_default();
        let matching: Vec<(String, String)> = identities
            .iter()
            .filter(|(sha, _)| cert_hashes.contains(sha))
            .cloned()
            .collect();
        if matching.is_empty() {
            rejections.push(format!(
                "{name}: no matching codesigning identity in keychain"
            ));
            continue;
        }
        let wildcard = entitlements
            .get("application-identifier")
            .and_then(Value::as_string)
            .map(|app_id| app_id.ends_with(".*"))
            .unwrap_or(false);
        for (sha, _identity) in matching {
            candidates.push(SigningAssets {
                path: path.clone(),
                profile: profile.clone(),
                sha,
                team: team.to_string(),
                wildcard,
                expiration,
            });
        }
    }

    if candidates.is_empty() {
        let mut message = format!(
            "no valid provisioning profile + codesigning identity found for UDID {udid} and bundle id {bundle_id}.\n\
             Open Xcode with your Apple ID, connect the iPhone once so Xcode creates a Team Provisioning Profile for it, or set IOS_PROFILE and IOS_SIGN_IDENTITY."
        );
        if !rejections.is_empty() {
            message.push_str("\nprofiles checked:");
            for reason in rejections.iter().take(8) {
                message.push_str(&format!("\n  {reason}"));
            }
        }
        bail!(message);
    }
    // Prefer non-wildcard profiles, then the latest expiration (stable sort).
    candidates.sort_by(|a, b| {
        a.wildcard
            .cmp(&b.wildcard)
            .then_with(|| b.expiration.cmp(&a.expiration))
    });
    Ok(candidates.remove(0))
}

fn is_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sha1_hex(data: &[u8]) -> String {
    let digest = Sha1::digest(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn valid_bundle_id(bundle_id: &str) -> bool {
    !bundle_id.is_empty()
        && bundle_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
}

pub fn sign_devicekit(
    ipa_path: &str,
    udid: &str,
    output_path: &str,
    bundle_id: &str,
    profile_override: Option<&str>,
    identity_override: Option<&str>,
) -> anyhow::Result<PathBuf> {
    if !valid_bundle_id(bundle_id) {
        bail!("invalid bundle id: {bundle_id}");
    }
    let ipa = ios::expand_tilde(ipa_path);
    if !ipa.is_file() {
        bail!("DeviceKit artifact not found: {}", ipa.display());
    }
    let output = ios::resolve_path(&ios::expand_tilde(output_path));
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let assets = select_signing_assets(udid, bundle_id, profile_override, identity_override)?;
    let entitlements = assets
        .profile
        .as_dictionary()
        .and_then(|dictionary| dictionary.get("Entitlements"))
        .and_then(Value::as_dictionary)
        .cloned()
        .unwrap_or_default();

    let work = tempfile::Builder::new()
        .prefix(".devicekit-sign-")
        .tempdir_in(parent)?;
    let app = ios::extract_ipa(&ipa, work.path()).and_then(|()| find_app(work.path(), &ipa))?;

    let info_path = app.join("Info.plist");
    if !info_path.is_file() {
        bail!("missing Info.plist in {}", app.display());
    }
    let mut info = Value::from_file(&info_path)
        .with_context(|| format!("cannot read {}", info_path.display()))?;
    let dictionary = info.as_dictionary_mut().ok_or_else(|| {
        anyhow::anyhow!("Info.plist is not a dictionary: {}", info_path.display())
    })?;
    dictionary.insert(
        "CFBundleIdentifier".to_string(),
        Value::String(bundle_id.to_string()),
    );
    info.to_file_xml(&info_path)?;

    fs::copy(&assets.path, app.join("embedded.mobileprovision"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            app.join("embedded.mobileprovision"),
            fs::Permissions::from_mode(0o644),
        )?;
    }

    let entitlements_path = work.path().join("entitlements.plist");
    Value::Dictionary(entitlements).to_file_xml(&entitlements_path)?;

    let (standalone, nested) = nested_signing_targets(&app)?;
    for binary in &standalone {
        run_codesign(
            &[
                "--force",
                "--sign",
                &assets.sha,
                "--timestamp=none",
                &binary.to_string_lossy(),
            ],
            &label(binary, &app),
        )?;
    }
    for bundle in &nested {
        run_codesign(
            &[
                "--force",
                "--sign",
                &assets.sha,
                "--timestamp=none",
                &bundle.to_string_lossy(),
            ],
            &label(bundle, &app),
        )?;
    }
    run_codesign(
        &[
            "--force",
            "--sign",
            &assets.sha,
            "--timestamp=none",
            "--entitlements",
            &entitlements_path.to_string_lossy(),
            &app.to_string_lossy(),
        ],
        &app.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| app.display().to_string()),
    )?;

    let verify = run_with_timeout(
        {
            let mut command = Command::new("codesign");
            command
                .args(["--verify", "--deep", "--strict", "--verbose=2"])
                .arg(&app);
            command
        },
        Duration::from_secs(180),
        "codesign --verify",
    )?;
    if !verify.status.success() {
        let mut output = verify.stdout;
        output.extend_from_slice(&verify.stderr);
        bail!(
            "signed DeviceKit bundle failed verification:\n{}",
            String::from_utf8_lossy(&output).trim()
        );
    }
    for path in standalone
        .iter()
        .chain(nested.iter())
        .chain(std::iter::once(&app))
    {
        let team = team_identifier(path)?;
        if team.as_deref() != Some(assets.team.as_str()) {
            let relative = path.strip_prefix(work.path()).unwrap_or(path);
            bail!(
                "signed {} has TeamIdentifier={}, expected {}",
                relative.display(),
                team.as_deref().unwrap_or("None"),
                assets.team
            );
        }
    }
    publish_directory(&app, &output)?;
    Ok(output)
}

fn label(path: &Path, app: &Path) -> String {
    path.strip_prefix(app).unwrap_or(path).display().to_string()
}

fn find_app(work_dir: &Path, ipa: &Path) -> anyhow::Result<PathBuf> {
    let mut apps = Vec::new();
    collect_apps(work_dir, &mut apps)?;
    if apps.is_empty() {
        bail!("no .app bundle found in {}", ipa.display());
    }
    apps.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.to_string_lossy().cmp(&b.to_string_lossy()))
    });
    Ok(apps.remove(0))
}

fn collect_apps(dir: &Path, apps: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if path.extension().and_then(|ext| ext.to_str()) == Some("app") {
                apps.push(path.clone());
            }
            collect_apps(&path, apps)?;
        }
    }
    Ok(())
}

fn run_codesign(args: &[&str], label: &str) -> anyhow::Result<()> {
    let mut command = Command::new("codesign");
    command.args(args);
    let output = run_with_timeout(command, Duration::from_secs(180), "codesign")?;
    if !output.status.success() {
        let mut text = output.stdout;
        text.extend_from_slice(&output.stderr);
        bail!(
            "codesign failed for {label}:\n{}",
            String::from_utf8_lossy(&text).trim()
        );
    }
    Ok(())
}

fn run_with_timeout(mut command: Command, timeout: Duration, what: &str) -> anyhow::Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run {what}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("command timed out after {}s: {what}", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child
        .wait_with_output()
        .context("failed to collect command output")
}

fn team_identifier(path: &Path) -> anyhow::Result<Option<String>> {
    let mut command = Command::new("codesign");
    command.arg("-dvv").arg(path);
    let output = run_with_timeout(command, Duration::from_secs(60), "codesign -dvv")?;
    let mut text = output.stdout;
    text.extend_from_slice(&output.stderr);
    let text = String::from_utf8_lossy(&text);
    Ok(text.lines().find_map(|line| {
        let rest = line.strip_prefix("TeamIdentifier=")?;
        // The Python regex was ^TeamIdentifier=(\S+)\s*$.
        let token = rest.split_whitespace().next()?;
        (rest.trim() == token).then(|| token.to_string())
    }))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_macho_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return false;
    }
    MACHO_MAGICS.contains(&magic)
}

fn bundle_executable_path(bundle: &Path) -> Option<PathBuf> {
    let info_path = bundle.join("Info.plist");
    let exec_name = if info_path.is_file() {
        Value::from_file(&info_path).ok().and_then(|info| {
            info.as_dictionary()
                .and_then(|dictionary| dictionary.get("CFBundleExecutable"))
                .and_then(Value::as_string)
                .map(str::to_string)
        })
    } else {
        None
    };
    let exec_name = exec_name.unwrap_or_else(|| {
        bundle
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let executable = bundle.join(exec_name);
    executable.is_file().then_some(executable)
}

fn walk_all(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        out.push(path.clone());
        if path.is_dir() {
            walk_all(&path, out)?;
        }
    }
    Ok(())
}

/// (standalone Mach-O binaries, nested bundles), both deepest-first.
pub fn nested_signing_targets(app: &Path) -> anyhow::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut entries = Vec::new();
    walk_all(app, &mut entries)?;
    let mut nested: Vec<PathBuf> = entries
        .iter()
        .filter(|path| {
            path.is_dir()
                && !is_symlink(path)
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| BUNDLE_SUFFIXES.contains(&ext))
        })
        .cloned()
        .collect();
    nested.sort_by_key(|path| std::cmp::Reverse(path.components().count()));

    let mut bundle_executables = HashSet::new();
    for bundle in nested.iter().chain(std::iter::once(&app.to_path_buf())) {
        if let Some(executable) = bundle_executable_path(bundle)
            && let Ok(resolved) = fs::canonicalize(&executable)
        {
            bundle_executables.insert(resolved);
        }
    }

    let mut standalone: Vec<PathBuf> = entries
        .into_iter()
        .filter(|path| path.is_file() && !is_symlink(path) && is_macho_file(path))
        .filter(|path| {
            fs::canonicalize(path)
                .map(|resolved| !bundle_executables.contains(&resolved))
                .unwrap_or(true)
        })
        .collect();
    standalone.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    Ok((standalone, nested))
}

fn publish_directory(staged_app: &Path, output: &Path) -> anyhow::Result<()> {
    if !output.exists() {
        fs::rename(staged_app, output)?;
        return Ok(());
    }
    let backup = output.with_file_name(format!(
        "{}.old-{}",
        output
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    if backup.exists() {
        fs::remove_dir_all(&backup)?;
    }
    fs::rename(output, &backup)?;
    match fs::rename(staged_app, output) {
        Ok(()) => {
            let _ = fs::remove_dir_all(&backup);
            Ok(())
        }
        Err(err) => {
            let _ = fs::rename(&backup, output);
            Err(err.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_lines() {
        let line = "  1) ABCDEF0123456789ABCDEF0123456789ABCDEF01 \"Apple Development: Someone (TEAM1234)\"";
        let (sha, name) = parse_identity_line(line).unwrap();
        assert_eq!(sha, "abcdef0123456789abcdef0123456789abcdef01");
        assert_eq!(name, "Apple Development: Someone (TEAM1234)");
        assert!(parse_identity_line("     0 valid identities found").is_none());
    }

    fn entitlements(app_id: &str) -> Dictionary {
        let mut dictionary = Dictionary::new();
        dictionary.insert(
            "application-identifier".to_string(),
            Value::String(app_id.to_string()),
        );
        dictionary
    }

    #[test]
    fn bundle_matching() {
        assert!(profile_matches_bundle(
            &entitlements("TEAM.*"),
            "TEAM",
            "a.b"
        ));
        assert!(profile_matches_bundle(
            &entitlements("TEAM.com.example.*"),
            "TEAM",
            "com.example.app"
        ));
        assert!(!profile_matches_bundle(
            &entitlements("TEAM.com.example.*"),
            "TEAM",
            "com.other.app"
        ));
        assert!(profile_matches_bundle(
            &entitlements("TEAM.com.example.app"),
            "TEAM",
            "com.example.app"
        ));
        assert!(!profile_matches_bundle(
            &entitlements("OTHER.com.example.app"),
            "TEAM",
            "com.example.app"
        ));
        assert!(!profile_matches_bundle(&Dictionary::new(), "TEAM", "a.b"));
    }

    #[test]
    fn bundle_ids() {
        assert!(valid_bundle_id("com.deviceboxhq.goios.devicekit.runner"));
        assert!(valid_bundle_id("a-b.c"));
        assert!(!valid_bundle_id(""));
        assert!(!valid_bundle_id("a_b"));
        assert!(!valid_bundle_id("a/b"));
    }

    #[test]
    fn sha1_hex_matches_known_value() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }
}
