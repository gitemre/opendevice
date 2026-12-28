//! device-farm-agent binary: local loopback admin server plus one fake device.

use std::{io::Write, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::Context;
use device_farm_agent::{
    AgentConfig, AgentRuntime, DEFAULT_HOTPLUG_INTERVAL, DeviceBackend, DiscoveryConfig,
    FakeBackend, IosDiscoveryConfig, LanConfig, LanRuntime, admin_cli,
    android::AndroidConfig,
    doctor::{self, DoctorConfig},
    hotplug, ios,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const DEFAULT_BIND: &str = "127.0.0.1:0";
const USAGE: &str = "Usage: device-farm-agent --server <http-or-ws-url> [--auth-token <token>] \
[--android] [--ios] [--adb <path>] [--scrcpy-server <path>] [--scrcpy-version <ver>] \
[--fake-video <path>] [--max-size <pixels>] [--max-fps <fps>] [--bitrate <bps>] \
[--ios-usbmuxd <addr>] [--ios-goios <path>] [--ios-runner <DeviceKit.app>] \
[--ios-p12 <p12>] [--ios-profile <mobileprovision>] [--ios-p12-password-file <path>] \
[--ios-host-port <port>] [--ios-bundle-id <id>] [--ios-mjpeg-port <port>] \
[--ios-screen <WxH>] [--hotplug-ms <ms>]\n\
       device-farm-agent --relay <ws-url> --enrollment-token <token> \
--data-dir <path> [--bind <addr>] [--android] [--ios] [backend options...]\n\
       device-farm-agent admin --url <http://127.0.0.1:port> --token <token> \
<status|code <device-id> [view|control] [ttl-secs]|revoke <device-id>|install <device-id> <apk-path>>\n\
       device-farm-agent --doctor [--android] [--ios] [--adb <path>] \
[--scrcpy-server <path>] [--data-dir <path>]\n\
With --server, connects USB Android and/or iOS devices directly to a LAN farm-server \
(auto-discovering both Android and iOS with live USB hot-plug when neither --android nor \
--ios is specified). With --relay, connects through a WAN farm-relay with E2E encryption \
and pairing codes; passing --android and --ios together serves both platforms in one process \
with live USB hot-plug. With --relay and neither --android nor --ios, runs one built-in fake \
device (--fake-video replays an Annex-B H.264 file).\n\
With --doctor, checks this host's prerequisites for the selected backends (both, \
informationally, when neither is given), prints the table, and exits 0 when every \
required check passes and 1 otherwise; no server, relay, or enrollment token is needed.\n\
Defaults: --max-size 0 (native), --max-fps 60, --bitrate 8000000 (up to 8 Mbps/stream), \
--ios-host-port 12004, --hotplug-ms 2000.\n\
Environment fallbacks: LDF_SERVER_URL, FARM_AUTH_TOKEN, LDF_RELAY_URL, LDF_ENROLLMENT_TOKEN, \
LDF_DATA_DIR, LDF_ADMIN_BIND, LDF_HOTPLUG_INTERVAL_MS, ADB, SCRCPY_SERVER, SCRCPY_VERSION, \
LDF_FAKE_VIDEO, LDF_MAX_SIZE, LDF_MAX_FPS, LDF_BITRATE, LDF_USBMUXD_ADDR, \
USBMUXD_SOCKET_ADDRESS, GOIOS, IOS_RUNNER_APP, IOS_P12, IOS_PROFILE, IOS_P12_PASSWORD, \
IOS_P12_PASSWORD_FILE, IOS_HOST_PORT, IOS_BUNDLE_ID, IOS_MJPEG_PORT, LDF_IOS_SCREEN";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetMode {
    Lan {
        server_url: String,
        auth_token: Option<String>,
    },
    Relay {
        relay_url: String,
        enrollment_token: String,
        data_dir: PathBuf,
        bind: SocketAddr,
    },
}

struct Options {
    mode: TargetMode,
    android: bool,
    ios: bool,
    hotplug_interval: Duration,
    adb: Option<PathBuf>,
    scrcpy_server: Option<PathBuf>,
    scrcpy_version: Option<String>,
    fake_video: Option<PathBuf>,
    max_size: Option<u32>,
    max_fps: Option<u32>,
    bitrate: Option<u32>,
    ios_usbmuxd: Option<String>,
    ios_goios: Option<PathBuf>,
    ios_runner: Option<PathBuf>,
    ios_p12: Option<PathBuf>,
    ios_profile: Option<PathBuf>,
    ios_p12_password_file: Option<PathBuf>,
    ios_host_port: Option<u16>,
    ios_bundle_id: Option<String>,
    ios_mjpeg_port: Option<u16>,
    ios_screen: Option<(u32, u32)>,
}

impl Options {
    /// Reads the p12 password (environment first, then file) on demand.
    ///
    /// Only called when `--ios` is active, so a loose-permissioned password
    /// file cannot fail unrelated runs.
    fn p12_password(&self) -> anyhow::Result<Option<ios::SecretString>> {
        if let Some(password) = env_nonempty("IOS_P12_PASSWORD") {
            return Ok(Some(ios::SecretString::new(password)));
        }
        let Some(path) = &self.ios_p12_password_file else {
            return Ok(None);
        };
        ios::read_secret_file(path).map(Some).map_err(|error| {
            anyhow::anyhow!("invalid p12 password file {}: {error}", path.display())
        })
    }

    /// Builds the legacy runner configuration from the parsed flags.
    ///
    /// Returns None when no runner flags are set (CoreDevice-only mode) and
    /// an actionable error for a partial configuration.
    fn legacy_config(&self) -> anyhow::Result<Option<ios::LegacyConfig>> {
        let has_signing = self.ios_p12.is_some()
            || self.ios_profile.is_some()
            || self.ios_p12_password_file.is_some();
        match (&self.ios_goios, &self.ios_runner) {
            (None, None) => {
                if has_signing {
                    anyhow::bail!(
                        "--ios-p12/--ios-profile/--ios-p12-password-file require --ios-runner and --ios-goios"
                    );
                }
                if self.ios_mjpeg_port.is_some() {
                    anyhow::bail!("--ios-mjpeg-port requires --ios-runner and --ios-goios");
                }
                Ok(None)
            }
            (Some(goios), Some(runner)) => {
                let mut config = ios::LegacyConfig::new(goios, runner);
                config.p12 = self.ios_p12.clone();
                config.profile = self.ios_profile.clone();
                config.p12_password = self.p12_password()?;
                if let Some(port) = self.ios_host_port {
                    config.host_port = port;
                }
                if let Some(bundle_id) = &self.ios_bundle_id {
                    config.bundle_id = bundle_id.clone();
                }
                if let Some(screen) = self.ios_screen {
                    config.screen = screen;
                }
                config.mjpeg_port = self.ios_mjpeg_port;
                Ok(Some(config))
            }
            _ => anyhow::bail!(
                "the legacy iOS runner needs both --ios-goios <go-ios binary> and --ios-runner <DeviceKit.app>"
            ),
        }
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn parse_u32(value: &str, source: &str) -> anyhow::Result<u32> {
    value
        .parse::<u32>()
        .with_context(|| format!("invalid integer for {source}: {value}"))
}

fn parse_u16(value: &str, source: &str) -> anyhow::Result<u16> {
    let parsed = parse_u32(value, source)?;
    u16::try_from(parsed)
        .with_context(|| format!("invalid port for {source}: {value} (expected 1-65535)"))
        .and_then(|port| {
            if port == 0 {
                anyhow::bail!("invalid port for {source}: 0 is not usable");
            }
            Ok(port)
        })
}

/// Parses a logical screen size in the `WIDTHxHEIGHT` form (points).
fn parse_screen_size(value: &str, source: &str) -> anyhow::Result<(u32, u32)> {
    let (width, height) = value.split_once(['x', 'X']).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid screen size for {source}: {value:?} (expected WIDTHxHEIGHT, e.g. 390x844)"
        )
    })?;
    let width = parse_u32(width, source)?;
    let height = parse_u32(height, source)?;
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        anyhow::bail!(
            "invalid screen size for {source}: {width}x{height} (each side must be 1..=8192)"
        );
    }
    Ok((width, height))
}

fn env_u32(name: &str) -> anyhow::Result<Option<u32>> {
    env_nonempty(name)
        .map(|value| parse_u32(&value, name))
        .transpose()
}

fn next_value(
    args: &mut impl Iterator<Item = String>,
    inline: Option<String>,
    flag: &str,
) -> anyhow::Result<String> {
    match inline {
        Some(value) => Ok(value),
        None => args
            .next()
            .ok_or_else(|| anyhow::anyhow!("missing value for {flag}")),
    }
}

/// Splits `--flag=value` into (`--flag`, Some(value)); every other argument
/// keeps its whole text and has no inline value.
fn split_flag(arg: String) -> (String, Option<String>) {
    if arg.starts_with("--") {
        match arg.split_once('=') {
            Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
            None => (arg, None),
        }
    } else {
        (arg, None)
    }
}

fn parse_options(mut args: impl Iterator<Item = String>) -> anyhow::Result<Options> {
    let mut server = None;
    let mut auth_token = None;
    let mut relay = None;
    let mut token = None;
    let mut data_dir = None;
    let mut bind = None;
    let mut android = false;
    let mut ios = false;
    let mut hotplug_ms = None;
    let mut adb = None;
    let mut scrcpy_server = None;
    let mut scrcpy_version = None;
    let mut fake_video = None;
    let mut max_size = None;
    let mut max_fps = None;
    let mut bitrate = None;
    let mut ios_usbmuxd = None;
    let mut ios_goios = None;
    let mut ios_runner = None;
    let mut ios_p12 = None;
    let mut ios_profile = None;
    let mut ios_p12_password_file = None;
    let mut ios_host_port = None;
    let mut ios_bundle_id = None;
    let mut ios_mjpeg_port = None;
    let mut ios_screen = None;

    while let Some(arg) = args.next() {
        let (flag, inline) = split_flag(arg);
        match flag.as_str() {
            "--server" => server = Some(next_value(&mut args, inline, "--server")?),
            "--auth-token" => auth_token = Some(next_value(&mut args, inline, "--auth-token")?),
            "--relay" => relay = Some(next_value(&mut args, inline, "--relay")?),
            "--enrollment-token" => {
                token = Some(next_value(&mut args, inline, "--enrollment-token")?);
            }
            "--data-dir" => data_dir = Some(next_value(&mut args, inline, "--data-dir")?),
            "--bind" => bind = Some(next_value(&mut args, inline, "--bind")?),
            "--android" => {
                if inline.is_some() {
                    anyhow::bail!("--android does not take a value");
                }
                android = true;
            }
            "--ios" => {
                if inline.is_some() {
                    anyhow::bail!("--ios does not take a value");
                }
                ios = true;
            }
            "--hotplug-ms" => {
                let value = next_value(&mut args, inline, "--hotplug-ms")?;
                hotplug_ms = Some(parse_u32(&value, "--hotplug-ms")?);
            }
            "--ios-usbmuxd" => {
                ios_usbmuxd = Some(next_value(&mut args, inline, "--ios-usbmuxd")?);
            }
            "--adb" => adb = Some(PathBuf::from(next_value(&mut args, inline, "--adb")?)),
            "--scrcpy-server" => {
                scrcpy_server = Some(PathBuf::from(next_value(
                    &mut args,
                    inline,
                    "--scrcpy-server",
                )?));
            }
            "--scrcpy-version" => {
                scrcpy_version = Some(next_value(&mut args, inline, "--scrcpy-version")?);
            }
            "--fake-video" => {
                fake_video = Some(PathBuf::from(next_value(
                    &mut args,
                    inline,
                    "--fake-video",
                )?));
            }
            "--max-size" => {
                let value = next_value(&mut args, inline, "--max-size")?;
                max_size = Some(parse_u32(&value, "--max-size")?);
            }
            "--max-fps" => {
                let value = next_value(&mut args, inline, "--max-fps")?;
                max_fps = Some(parse_u32(&value, "--max-fps")?);
            }
            "--bitrate" => {
                let value = next_value(&mut args, inline, "--bitrate")?;
                bitrate = Some(parse_u32(&value, "--bitrate")?);
            }
            "--ios-goios" => {
                ios_goios = Some(PathBuf::from(next_value(&mut args, inline, "--ios-goios")?));
            }
            "--ios-runner" => {
                ios_runner = Some(PathBuf::from(next_value(
                    &mut args,
                    inline,
                    "--ios-runner",
                )?));
            }
            "--ios-p12" => {
                ios_p12 = Some(PathBuf::from(next_value(&mut args, inline, "--ios-p12")?));
            }
            "--ios-profile" => {
                ios_profile = Some(PathBuf::from(next_value(
                    &mut args,
                    inline,
                    "--ios-profile",
                )?));
            }
            "--ios-p12-password-file" => {
                ios_p12_password_file = Some(PathBuf::from(next_value(
                    &mut args,
                    inline,
                    "--ios-p12-password-file",
                )?));
            }
            "--ios-host-port" => {
                let value = next_value(&mut args, inline, "--ios-host-port")?;
                ios_host_port = Some(parse_u16(&value, "--ios-host-port")?);
            }
            "--ios-bundle-id" => {
                ios_bundle_id = Some(next_value(&mut args, inline, "--ios-bundle-id")?);
            }
            "--ios-mjpeg-port" => {
                let value = next_value(&mut args, inline, "--ios-mjpeg-port")?;
                ios_mjpeg_port = Some(parse_u16(&value, "--ios-mjpeg-port")?);
            }
            "--ios-screen" => {
                let value = next_value(&mut args, inline, "--ios-screen")?;
                ios_screen = Some(parse_screen_size(&value, "--ios-screen")?);
            }
            _ if flag.starts_with('-') => anyhow::bail!("unexpected option: {flag}"),
            _ => anyhow::bail!("unexpected positional argument"),
        }
    }

    let explicit_server = server.as_ref().is_some_and(|v| !v.is_empty());
    let explicit_relay = relay.as_ref().is_some_and(|v| !v.is_empty());
    if explicit_server && explicit_relay {
        anyhow::bail!("--server and --relay are mutually exclusive");
    }

    let resolved_server = if explicit_relay {
        None
    } else {
        server
            .or_else(|| env_nonempty("LDF_SERVER_URL"))
            .filter(|value| !value.is_empty())
    };
    let mode = if let Some(server_url) = resolved_server {
        let auth_token = auth_token
            .or_else(|| env_nonempty("FARM_AUTH_TOKEN"))
            .or_else(|| env_nonempty("LDF_LOCAL_TOKEN"))
            .or_else(|| device_farm_agent::read_local_session_token_for_url(&server_url))
            .filter(|value| !value.is_empty());
        TargetMode::Lan {
            server_url,
            auth_token,
        }
    } else {
        let relay_url = relay
            .or_else(|| env_nonempty("LDF_RELAY_URL"))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("--server / LDF_SERVER_URL or --relay / LDF_RELAY_URL is required")
            })?;
        let enrollment_token = token
            .or_else(|| env_nonempty("LDF_ENROLLMENT_TOKEN"))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("--enrollment-token or LDF_ENROLLMENT_TOKEN is required")
            })?;
        let data_dir = data_dir
            .or_else(|| env_nonempty("LDF_DATA_DIR"))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--data-dir or LDF_DATA_DIR is required"))?;
        let bind_raw = bind
            .or_else(|| env_nonempty("LDF_ADMIN_BIND"))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_BIND.to_string());
        let bind: SocketAddr = bind_raw
            .parse()
            .with_context(|| format!("invalid admin bind address: {bind_raw}"))?;
        TargetMode::Relay {
            relay_url,
            enrollment_token,
            data_dir: PathBuf::from(data_dir),
            bind,
        }
    };

    let hotplug_interval = match hotplug_ms {
        Some(ms) => Duration::from_millis(u64::from(ms.max(250))),
        None => env_u32("LDF_HOTPLUG_INTERVAL_MS")?
            .map(|ms| Duration::from_millis(u64::from(ms.max(250))))
            .unwrap_or(DEFAULT_HOTPLUG_INTERVAL),
    };
    let adb = adb.or_else(|| env_nonempty("ADB").map(PathBuf::from));
    let scrcpy_server = scrcpy_server.or_else(|| env_nonempty("SCRCPY_SERVER").map(PathBuf::from));
    let scrcpy_version = scrcpy_version.or_else(|| env_nonempty("SCRCPY_VERSION"));
    let fake_video = fake_video.or_else(|| env_nonempty("LDF_FAKE_VIDEO").map(PathBuf::from));
    let ios_usbmuxd = ios_usbmuxd.or_else(|| env_nonempty("LDF_USBMUXD_ADDR"));
    let ios_goios = ios_goios.or_else(|| env_nonempty("GOIOS").map(PathBuf::from));
    let ios_runner = ios_runner.or_else(|| env_nonempty("IOS_RUNNER_APP").map(PathBuf::from));
    let ios_p12 = ios_p12.or_else(|| env_nonempty("IOS_P12").map(PathBuf::from));
    let ios_profile = ios_profile.or_else(|| env_nonempty("IOS_PROFILE").map(PathBuf::from));
    let ios_p12_password_file =
        ios_p12_password_file.or_else(|| env_nonempty("IOS_P12_PASSWORD_FILE").map(PathBuf::from));
    let ios_host_port = match ios_host_port {
        Some(port) => Some(port),
        None => env_nonempty("IOS_HOST_PORT")
            .map(|value| parse_u16(&value, "IOS_HOST_PORT"))
            .transpose()?,
    };
    let ios_bundle_id = ios_bundle_id.or_else(|| env_nonempty("IOS_BUNDLE_ID"));
    let ios_mjpeg_port = match ios_mjpeg_port {
        Some(port) => Some(port),
        None => env_nonempty("IOS_MJPEG_PORT")
            .map(|value| parse_u16(&value, "IOS_MJPEG_PORT"))
            .transpose()?,
    };
    let ios_screen = match ios_screen {
        Some(screen) => Some(screen),
        None => env_nonempty("LDF_IOS_SCREEN")
            .map(|value| parse_screen_size(&value, "LDF_IOS_SCREEN"))
            .transpose()?,
    };
    // Only consult the env fallback when the CLI flag is absent, so a bad
    // env value does not fail a run that overrides it on the command line.
    let max_size = match max_size {
        Some(value) => Some(value),
        None => env_u32("LDF_MAX_SIZE")?,
    };
    let max_fps = match max_fps {
        Some(value) => Some(value),
        None => env_u32("LDF_MAX_FPS")?,
    };
    let bitrate = match bitrate {
        Some(value) => Some(value),
        None => env_u32("LDF_BITRATE")?,
    };

    Ok(Options {
        mode,
        android,
        ios,
        hotplug_interval,
        adb,
        scrcpy_server,
        scrcpy_version,
        fake_video,
        max_size,
        max_fps,
        bitrate,
        ios_usbmuxd,
        ios_goios,
        ios_runner,
        ios_p12,
        ios_profile,
        ios_p12_password_file,
        ios_host_port,
        ios_bundle_id,
        ios_mjpeg_port,
        ios_screen,
    })
}

/// Parses the `--doctor` subset: backend selection plus the tool paths the
/// checks probe. Relay, token, and bind options are deliberately not accepted.
fn parse_doctor_options(mut args: impl Iterator<Item = String>) -> anyhow::Result<DoctorConfig> {
    let mut config = DoctorConfig::default();
    while let Some(arg) = args.next() {
        let (flag, inline) = split_flag(arg);
        match flag.as_str() {
            "--doctor" => {
                if inline.is_some() {
                    anyhow::bail!("--doctor does not take a value");
                }
            }
            "--android" => {
                if inline.is_some() {
                    anyhow::bail!("--android does not take a value");
                }
                config.android = true;
            }
            "--ios" => {
                if inline.is_some() {
                    anyhow::bail!("--ios does not take a value");
                }
                config.ios = true;
            }
            "--adb" => config.adb = Some(PathBuf::from(next_value(&mut args, inline, "--adb")?)),
            "--scrcpy-server" => {
                config.scrcpy_server = Some(PathBuf::from(next_value(
                    &mut args,
                    inline,
                    "--scrcpy-server",
                )?));
            }
            "--data-dir" => {
                config.data_dir = Some(PathBuf::from(next_value(&mut args, inline, "--data-dir")?));
            }
            _ if flag.starts_with('-') => {
                anyhow::bail!("unexpected option for --doctor: {flag}")
            }
            _ => anyhow::bail!("unexpected positional argument"),
        }
    }
    config.adb = config
        .adb
        .or_else(|| env_nonempty("ADB").map(PathBuf::from));
    config.scrcpy_server = config
        .scrcpy_server
        .or_else(|| env_nonempty("SCRCPY_SERVER").map(PathBuf::from));
    config.data_dir = config
        .data_dir
        .or_else(|| env_nonempty("LDF_DATA_DIR").map(PathBuf::from));
    Ok(config)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "admin") {
        return admin_cli::run(args.into_iter().skip(1));
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if args
        .iter()
        .any(|arg| arg == "--doctor" || arg.starts_with("--doctor="))
    {
        let config = parse_doctor_options(args.into_iter())?;
        let checks = doctor::run_checks_with(&config);
        let (table, ok) = doctor::render(&checks);
        print!("{table}");
        let _ = std::io::stdout().flush();
        std::process::exit(if ok { 0 } else { 1 });
    }

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "device_farm_agent=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let options = parse_options(args.into_iter())?;
    if matches!(options.mode, TargetMode::Lan { .. })
        && std::env::var("LDF_MANAGED_STDIN").as_deref() == Ok("1")
    {
        // Only the embedded launcher owns the write end. EOF is delivered by
        // the OS even after a crash, SIGKILL or a native event-loop exit.
        // Use a dedicated thread so a blocked stdin read cannot keep Tokio
        // alive when discovery fails or the user sends Ctrl-C.
        let (closed, parent_gone) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("farm-parent".into())
            .spawn(move || {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                let _ = closed.send(());
            })?;
        tokio::select! {
            result = run_agent(options) => result,
            _ = parent_gone => {
                tracing::info!("OpenDevice exited, shutting down its USB agent");
                Ok(())
            }
        }
    } else {
        run_agent(options).await
    }
}

async fn run_agent(options: Options) -> anyhow::Result<()> {
    let lan_auto_usb = matches!(options.mode, TargetMode::Lan { .. })
        && !options.android
        && !options.ios
        && options.fake_video.is_none();
    let enable_android = options.android || lan_auto_usb;
    let enable_ios = options.ios || lan_auto_usb;

    if (enable_android || enable_ios) && options.fake_video.is_some() {
        tracing::warn!(
            "--fake-video is ignored with --android/--ios (the fake device backend is not used)"
        );
    }
    if !enable_android
        && (options.max_size.is_some() || options.max_fps.is_some() || options.bitrate.is_some())
    {
        tracing::warn!("--max-size/--max-fps/--bitrate only apply with --android; ignoring");
    }
    if !enable_ios
        && (options.ios_usbmuxd.is_some()
            || options.ios_goios.is_some()
            || options.ios_runner.is_some()
            || options.ios_p12.is_some()
            || options.ios_profile.is_some()
            || options.ios_p12_password_file.is_some()
            || options.ios_host_port.is_some()
            || options.ios_bundle_id.is_some()
            || options.ios_mjpeg_port.is_some()
            || options.ios_screen.is_some())
    {
        tracing::warn!("--ios-usbmuxd and the legacy runner flags only apply with --ios; ignoring");
    }

    let discovery = if enable_android || enable_ios {
        let android_cfg = enable_android.then(|| {
            let defaults = AndroidConfig::default();
            AndroidConfig {
                adb: options.adb.clone(),
                scrcpy_server: options.scrcpy_server.clone(),
                scrcpy_version: options.scrcpy_version.clone(),
                max_size: options.max_size.unwrap_or(defaults.max_size),
                max_fps: options.max_fps.unwrap_or(defaults.max_fps),
                bitrate: options.bitrate.unwrap_or(defaults.bitrate),
            }
        });
        let ios_cfg = if enable_ios {
            let legacy = options.legacy_config()?;
            Some(IosDiscoveryConfig {
                config: ios::IosConfig {
                    usbmuxd_addr: options.ios_usbmuxd.clone(),
                    label: None,
                },
                legacy,
            })
        } else {
            None
        };
        Some(DiscoveryConfig {
            android: android_cfg,
            ios: ios_cfg,
            android_required: options.android,
            ios_required: options.ios,
            poll_interval: options.hotplug_interval,
        })
    } else {
        None
    };

    let backends: Vec<Arc<dyn DeviceBackend>> = match &discovery {
        Some(discovery_cfg) => hotplug::initial_discover(discovery_cfg)
            .await
            .context("failed to discover USB devices")?,
        None => {
            let fake = match &options.fake_video {
                Some(path) => FakeBackend::with_video_file(path)
                    .with_context(|| format!("failed to load fake video {}", path.display()))?,
                None => FakeBackend::new(),
            };
            vec![Arc::new(fake) as Arc<dyn DeviceBackend>]
        }
    };

    match options.mode {
        TargetMode::Lan {
            server_url,
            auth_token,
        } => {
            let lan_config = LanConfig::from_server_url(&server_url, auth_token)
                .context("invalid LAN server configuration")?;
            let runtime = Arc::new(
                LanRuntime::start(lan_config, backends).context("failed to start LAN runtime")?,
            );
            let watcher = discovery.map(|cfg| hotplug::spawn_hotplug_watcher(runtime.clone(), cfg));
            tracing::info!(
                server = %runtime.server_ws_url(),
                attached = runtime.attached_devices().len(),
                "device-farm-agent running in LAN mode"
            );
            tokio::signal::ctrl_c()
                .await
                .context("failed to listen for shutdown signal")?;
            if let Some(handle) = watcher {
                handle.abort();
            }
            runtime.shutdown();
            tracing::info!("device-farm-agent shutting down");
            Ok(())
        }
        TargetMode::Relay {
            relay_url,
            enrollment_token,
            data_dir,
            bind,
        } => {
            let config = AgentConfig::new(relay_url, enrollment_token, data_dir);
            let runtime = Arc::new(
                AgentRuntime::start(config, backends).context("failed to start agent runtime")?,
            );
            let watcher = discovery.map(|cfg| hotplug::spawn_hotplug_watcher(runtime.clone(), cfg));
            let admin = runtime
                .start_admin(bind)
                .await
                .context("failed to start admin server")?;
            let port = admin.addr.port();
            println!("admin API: http://127.0.0.1:{port}/");
            println!(
                "admin CLI: device-farm-agent admin --url http://127.0.0.1:{port} --token {} status",
                admin.token
            );
            let _ = std::io::stdout().flush();
            tracing::info!("device-farm-agent running");

            tokio::signal::ctrl_c()
                .await
                .context("failed to listen for shutdown signal")?;
            if let Some(handle) = watcher {
                handle.abort();
            }
            tracing::info!("device-farm-agent shutting down");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> impl Iterator<Item = String> {
        values
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_android_media_flags() {
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--android",
            "--adb",
            "/tmp/adb",
            "--scrcpy-server",
            "/tmp/scrcpy-server.jar",
            "--scrcpy-version",
            "3.3.1",
            "--fake-video",
            "/tmp/sample.h264",
            "--max-size=1280",
            "--max-fps",
            "24",
            "--bitrate",
            "3000000",
        ]))
        .expect("parse options");
        assert!(options.android);
        assert_eq!(options.adb, Some(PathBuf::from("/tmp/adb")));
        assert_eq!(
            options.scrcpy_server,
            Some(PathBuf::from("/tmp/scrcpy-server.jar"))
        );
        assert_eq!(options.scrcpy_version.as_deref(), Some("3.3.1"));
        assert_eq!(options.fake_video, Some(PathBuf::from("/tmp/sample.h264")));
        assert_eq!(options.max_size, Some(1280));
        assert_eq!(options.max_fps, Some(24));
        assert_eq!(options.bitrate, Some(3_000_000));
    }

    #[test]
    fn rejects_invalid_media_flag_values() {
        let result = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--bitrate",
            "fast",
        ]));
        assert!(result.is_err());
    }

    #[test]
    fn parses_ios_flags() {
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--ios",
            "--ios-usbmuxd",
            "/tmp/usbmuxd.sock",
        ]))
        .expect("parse options");
        assert!(options.ios);
        assert!(!options.android);
        assert_eq!(options.ios_usbmuxd.as_deref(), Some("/tmp/usbmuxd.sock"));
    }

    #[test]
    fn accepts_android_and_ios_together() {
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--android",
            "--ios",
        ]))
        .expect("combined --android --ios must be accepted");
        assert!(options.android);
        assert!(options.ios);
    }

    #[test]
    fn parses_lan_server_mode_without_relay_flags() {
        let options = parse_options(args(&[
            "--server",
            "http://127.0.0.1:8080",
            "--auth-token",
            "lan-secret",
            "--hotplug-ms",
            "1500",
        ]))
        .expect("parse LAN options");
        assert_eq!(
            options.mode,
            TargetMode::Lan {
                server_url: "http://127.0.0.1:8080".to_string(),
                auth_token: Some("lan-secret".to_string()),
            }
        );
        assert_eq!(options.hotplug_interval, Duration::from_millis(1500));
    }

    #[test]
    fn rejects_server_and_relay_together() {
        let result = parse_options(args(&[
            "--server",
            "http://127.0.0.1:8080",
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
        ]));
        assert!(result.is_err());
    }

    #[test]
    fn parses_ios_screen_flag() {
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--ios",
            "--ios-goios",
            "/tmp/go-ios",
            "--ios-runner",
            "/tmp/DeviceKit.app",
            "--ios-screen",
            "430x932",
        ]))
        .expect("parse options");
        let legacy = options
            .legacy_config()
            .expect("legacy config")
            .expect("configured");
        assert_eq!(legacy.screen, (430, 932));
    }

    #[test]
    fn rejects_invalid_ios_screen_sizes() {
        for value in ["0x844", "390", "390x0", "8193x844", "axb"] {
            let result = parse_options(args(&[
                "--relay",
                "ws://127.0.0.1:1",
                "--enrollment-token",
                "token",
                "--data-dir",
                "/tmp/device-farm",
                "--ios",
                "--ios-screen",
                value,
            ]));
            assert!(result.is_err(), "screen size {value:?} must be rejected");
        }
    }

    #[test]
    fn loose_password_file_is_ignored_without_ios() {
        let path = std::env::temp_dir().join(format!(
            "ldf-loose-password-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, b"hunter2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--ios-p12-password-file",
            path.to_str().unwrap(),
        ]))
        .expect("a loose password file must not fail a run without --ios");
        assert_eq!(
            options.ios_p12_password_file.as_deref(),
            Some(path.as_path())
        );
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn password_file_permissions_are_checked_with_ios() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var("IOS_P12_PASSWORD").is_ok() {
            return; // the environment secret takes precedence over the file
        }
        let path = std::env::temp_dir().join(format!(
            "ldf-loose-password-ios-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, b"hunter2\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--ios",
            "--ios-goios",
            "/tmp/go-ios",
            "--ios-runner",
            "/tmp/DeviceKit.app",
            "--ios-p12-password-file",
            path.to_str().unwrap(),
        ]))
        .unwrap();
        let error = options
            .legacy_config()
            .expect_err("a loose password file must fail with --ios");
        assert!(error.to_string().contains("chmod 600"), "{error}");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let legacy = options
            .legacy_config()
            .expect("config")
            .expect("legacy configured");
        assert_eq!(
            legacy.p12_password.as_ref().map(ios::SecretString::expose),
            Some("hunter2")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parses_legacy_ios_runner_flags() {
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--ios",
            "--ios-goios",
            "/tmp/go-ios",
            "--ios-runner",
            "/tmp/DeviceKit.app",
            "--ios-p12",
            "/tmp/dev.p12",
            "--ios-profile",
            "/tmp/dev.mobileprovision",
            "--ios-host-port",
            "12004",
            "--ios-bundle-id",
            "com.example.runner",
            "--ios-mjpeg-port",
            "3333",
        ]))
        .expect("parse options");
        let legacy = options
            .legacy_config()
            .expect("legacy config")
            .expect("configured");
        assert_eq!(legacy.goios, PathBuf::from("/tmp/go-ios"));
        assert_eq!(legacy.runner_app, PathBuf::from("/tmp/DeviceKit.app"));
        assert_eq!(legacy.host_port, 12004);
        assert_eq!(legacy.bundle_id, "com.example.runner");
        assert_eq!(legacy.mjpeg_port, Some(3333));
    }

    #[test]
    fn legacy_flags_require_both_helper_and_runner() {
        let options = parse_options(args(&[
            "--relay",
            "ws://127.0.0.1:1",
            "--enrollment-token",
            "token",
            "--data-dir",
            "/tmp/device-farm",
            "--ios",
            "--ios-goios",
            "/tmp/go-ios",
        ]))
        .expect("parse options");
        assert!(options.legacy_config().is_err());
    }

    #[test]
    fn rejects_port_zero_and_out_of_range_ports() {
        for port in ["0", "65536"] {
            let result = parse_options(args(&[
                "--relay",
                "ws://127.0.0.1:1",
                "--enrollment-token",
                "token",
                "--data-dir",
                "/tmp/device-farm",
                "--ios",
                "--ios-host-port",
                port,
            ]));
            assert!(result.is_err(), "port {port} must be rejected");
        }
    }

    #[test]
    fn parses_doctor_flags_without_relay_or_token() {
        let config = parse_doctor_options(args(&[
            "--doctor",
            "--android",
            "--adb",
            "/tmp/adb",
            "--scrcpy-server",
            "/tmp/scrcpy-server.jar",
            "--data-dir",
            "/tmp/doctor-data",
        ]))
        .expect("parse doctor options");
        assert!(config.android);
        assert!(!config.ios);
        assert_eq!(config.adb, Some(PathBuf::from("/tmp/adb")));
        assert_eq!(
            config.scrcpy_server,
            Some(PathBuf::from("/tmp/scrcpy-server.jar"))
        );
        assert_eq!(config.data_dir, Some(PathBuf::from("/tmp/doctor-data")));
    }

    #[test]
    fn doctor_accepts_both_backends() {
        let config = parse_doctor_options(args(&["--doctor", "--android", "--ios"]))
            .expect("parse doctor options");
        assert!(config.android);
        assert!(config.ios);
    }

    #[test]
    fn doctor_rejects_runtime_only_options() {
        let result = parse_doctor_options(args(&["--doctor", "--relay", "ws://127.0.0.1:1"]));
        assert!(result.is_err());
    }

    #[test]
    fn doctor_rejects_an_inline_value() {
        assert!(parse_doctor_options(args(&["--doctor=1"])).is_err());
    }
}
