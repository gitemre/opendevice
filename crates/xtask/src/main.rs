//! Host-side build/run tasks for device-farm, replacing the former shell
//! scripts. Run through `cargo xtask <command>` (see `.cargo/config.toml`).

mod android;
mod cli;
mod cmd;
mod http;
mod ios;
mod process;
mod util;

use std::process::ExitCode;

const GLOBAL_HELP: &str = "\
usage: cargo xtask <command> [options]

Host-side build/run tasks for device-farm.

commands:
  dev                       run the local dev stack (server + device + wall)
  android-logcat            stream adb logcat
  scrcpy-raw                raw H.264 scrcpy-server over an adb forward
  ios-setup                 install go-ios and the DeviceKit runner
  ios-capture               stream an iPhone screen as H.264 Annex-B
  ios-battery               print go-ios batterycheck JSON
  ios-syslog                stream go-ios syslog JSON lines
  ios-devicekit             find an iPhone / sign the DeviceKit runner
  validate-android-windows  validate a device end to end on Windows
  package-mac-app           package farm + agent + cli as a macOS app bundle
  package-win               package farm + agent + cli as a Windows zip bundle

Run `cargo xtask <command> --help` for command options.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        eprint!("{GLOBAL_HELP}");
        return ExitCode::from(1);
    };
    if command == "-h" || command == "--help" {
        print!("{GLOBAL_HELP}");
        return ExitCode::SUCCESS;
    }
    let rest = &args[1..];
    let result = match command.as_str() {
        "dev" => cmd::dev::run(rest),
        "android-logcat" => cmd::android_logcat::run(rest),
        "scrcpy-raw" => cmd::scrcpy_raw::run(rest),
        "ios-setup" => cmd::ios_setup::run(rest),
        "ios-capture" => cmd::ios_capture::run(rest),
        "ios-battery" => cmd::ios_battery::run(rest),
        "ios-syslog" => cmd::ios_syslog::run(rest),
        "ios-devicekit" => cmd::ios_devicekit::run(rest),
        "validate-android-windows" => cmd::validate_android_windows::run(rest),
        "package-mac-app" => cmd::package_mac_app::run(rest),
        "package-win" => cmd::package_win::run(rest),
        other => {
            eprintln!("error: unknown command: {other}");
            eprintln!();
            eprint!("{GLOBAL_HELP}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}
