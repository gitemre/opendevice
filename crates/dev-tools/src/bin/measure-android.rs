//! Host-side measurement for the Android latency probe.
//!
//! Captures `adb logcat -v brief` filtered to the probe app, injects N taps
//! with `adb shell input tap`, parses the LATENCY lines and prints
//! count/min/p50/p95/max of dispatchMs plus a CSV of every event.
//!
//! Rust port of `apps/latency-probe/host/measure_android.mjs`.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;

use dev_tools::cli;
use dev_tools::latency::{self, LatencyEvent, Summary};
use dev_tools::numbers;

const PACKAGE: &str = "com.landevicefarm.latencyprobe";
const ACTIVITY: &str = "com.landevicefarm.latencyprobe/.LatencyProbeActivity";

const USAGE: &str = "usage: measure-android [options]
  --taps <n>        number of injected taps (default 30)
  --interval <ms>   delay between taps (default 500)
  --x <px> --y <px> tap point (default: screen center)
  --serial <id>     adb device serial (default: first attached device)
  --out <file>      CSV output (default latency-android.csv)
  --no-launch       do not start the probe activity
  --settle <ms>     wait before stopping logcat (default 1000)
  --adb <path>      adb binary (default: SDK platform-tools, then PATH)
  -h, --help        show this help";

#[derive(Debug)]
struct Options {
    taps: u64,
    interval: f64,
    x: Option<String>,
    y: Option<String>,
    serial: Option<String>,
    out: String,
    no_launch: bool,
    settle: f64,
    adb: Option<String>,
}

fn parse_cli() -> Result<Option<Options>, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let parsed = cli::parse(
        &args,
        &[
            "taps", "interval", "x", "y", "serial", "out", "settle", "adb",
        ],
        &["no-launch", "help"],
    )?;
    if parsed.flag("help") {
        println!("{USAGE}");
        return Ok(None);
    }
    let raw_taps = parsed.value("taps").unwrap_or("30");
    let taps = numbers::parse_integer(raw_taps)
        .filter(|taps| *taps >= 1)
        .ok_or_else(|| "--taps must be a positive integer".to_string())?;
    let interval =
        numbers::parse_number(parsed.value("interval").unwrap_or("500")).unwrap_or(f64::NAN);
    if !interval.is_finite() || interval < 0.0 {
        return Err("--interval must be a non-negative number of milliseconds".to_string());
    }
    let settle =
        numbers::parse_number(parsed.value("settle").unwrap_or("1000")).unwrap_or(f64::NAN);
    Ok(Some(Options {
        taps: taps as u64,
        interval,
        x: parsed.value("x").map(str::to_string),
        y: parsed.value("y").map(str::to_string),
        serial: parsed.value("serial").map(str::to_string),
        out: parsed
            .value("out")
            .unwrap_or("latency-android.csv")
            .to_string(),
        no_launch: parsed.flag("no-launch"),
        settle,
        adb: parsed.value("adb").map(str::to_string),
    }))
}

fn run(adb: &str, args: &[&str]) -> Result<Output, String> {
    Command::new(adb)
        .args(args)
        .output()
        .map_err(|error| format!("failed to run {adb}: {error}"))
}

fn run_serial(adb: &str, serial: &str, args: &[&str]) -> Result<Output, String> {
    let mut all = Vec::with_capacity(args.len() + 2);
    all.push("-s");
    all.push(serial);
    all.extend_from_slice(args);
    run(adb, &all)
}

fn command_ok(program: &str) -> bool {
    Command::new(program)
        .arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME").map(PathBuf::from)
    }
}

fn find_adb(explicit: Option<&str>) -> Result<String, String> {
    if let Some(explicit) = explicit {
        return Ok(explicit.to_string());
    }
    let sdk = env::var("ANDROID_HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env::var("ANDROID_SDK_ROOT")
                .ok()
                .filter(|value| !value.is_empty())
        });
    let mut candidates = Vec::new();
    if let Some(sdk) = sdk {
        candidates.push(
            PathBuf::from(sdk)
                .join("platform-tools")
                .join("adb")
                .to_string_lossy()
                .into_owned(),
        );
    }
    if let Some(home) = home_dir() {
        candidates.push(
            home.join("Library")
                .join("Android")
                .join("sdk")
                .join("platform-tools")
                .join("adb")
                .to_string_lossy()
                .into_owned(),
        );
    }
    for candidate in candidates {
        if command_ok(&candidate) {
            return Ok(candidate);
        }
    }
    if command_ok("adb") {
        return Ok("adb".to_string());
    }
    Err("adb not found; pass --adb /path/to/adb or set ANDROID_HOME".to_string())
}

fn pick_device(adb: &str, serial: Option<&str>) -> Result<String, String> {
    let output = run(adb, &["devices"])?;
    let text = String::from_utf8_lossy(&output.stdout);
    let devices: Vec<&str> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let id = parts.next()?;
            let state = parts.next()?;
            (state == "device").then_some(id)
        })
        .collect();
    if let Some(serial) = serial {
        if !devices.contains(&serial) {
            let attached = if devices.is_empty() {
                "none".to_string()
            } else {
                devices.join(", ")
            };
            return Err(format!(
                "device {serial} is not attached (adb devices: {attached})"
            ));
        }
        return Ok(serial.to_string());
    }
    devices
        .first()
        .map(|device| device.to_string())
        .ok_or_else(|| {
            "no Android device attached; plug one in or start an emulator, then retry".to_string()
        })
}

fn parse_dimension(text: &str, label: &str) -> Option<(u32, u32)> {
    let start = text.find(label)? + label.len();
    let rest = text[start..].trim_start();
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == 0 {
        return None;
    }
    let width: u32 = rest[..index].parse().ok()?;
    if bytes.get(index) != Some(&b'x') {
        return None;
    }
    let height_start = index + 1;
    let mut height_end = height_start;
    while height_end < bytes.len() && bytes[height_end].is_ascii_digit() {
        height_end += 1;
    }
    if height_end == height_start {
        return None;
    }
    let height: u32 = rest[height_start..height_end].parse().ok()?;
    Some((width, height))
}

fn screen_size(adb: &str, serial: &str) -> Result<(u32, u32), String> {
    let output = run_serial(adb, serial, &["shell", "wm", "size"])?;
    let text = String::from_utf8_lossy(&output.stdout);
    if let Some(size) = parse_dimension(&text, "Override size:") {
        return Ok(size);
    }
    if let Some(size) = parse_dimension(&text, "Physical size:") {
        return Ok(size);
    }
    Ok((1080, 1920))
}

fn app_pid(adb: &str, serial: &str) -> Result<Option<String>, String> {
    for _ in 0..10 {
        let output = run_serial(adb, serial, &["shell", "pidof", PACKAGE])?;
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(pid) = text.split_whitespace().next() {
            return Ok(Some(pid.to_string()));
        }
        numbers::sleep_ms(200.0);
    }
    Ok(None)
}

#[cfg(unix)]
fn terminate(child: &Child) {
    // SAFETY: kill(2) on the child's pid; the child handle owns that process.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(not(unix))]
fn terminate(child: &Child) {
    let _ = child.kill();
}

fn fmt_opt(value: Option<i64>) -> String {
    value.map_or_else(|| "null".to_string(), |value| value.to_string())
}

fn print_summary(action: &str, summary: &Summary) {
    println!(
        "  {action}: count={} min={} p50={} p95={} max={}",
        summary.count,
        fmt_opt(summary.min),
        fmt_opt(summary.p50),
        fmt_opt(summary.p95),
        fmt_opt(summary.max)
    );
}

fn measure(options: Options) -> Result<(), String> {
    let adb = find_adb(options.adb.as_deref())?;
    let serial = pick_device(&adb, options.serial.as_deref())?;

    let installed = run_serial(&adb, &serial, &["shell", "pm", "path", PACKAGE])?;
    if !String::from_utf8_lossy(&installed.stdout).contains("package:") {
        return Err(format!(
            "{PACKAGE} is not installed; run: adb -s {serial} install -r latency-probe.apk"
        ));
    }

    if !options.no_launch {
        run_serial(
            &adb,
            &serial,
            &["shell", "am", "start", "-W", "-n", ACTIVITY],
        )?;
    }
    let pid = app_pid(&adb, &serial)?
        .ok_or_else(|| format!("{PACKAGE} is not running; launch it or drop --no-launch"))?;

    let (width, height) = screen_size(&adb, &serial)?;
    let x = match options.x.as_deref() {
        Some(raw) => numbers::parse_number(raw).unwrap_or(f64::NAN),
        None => (f64::from(width) / 2.0).round(),
    };
    let y = match options.y.as_deref() {
        Some(raw) => numbers::parse_number(raw).unwrap_or(f64::NAN),
        None => (f64::from(height) / 2.0).round(),
    };
    if !x.is_finite() || x.fract() != 0.0 || !y.is_finite() || y.fract() != 0.0 {
        return Err("--x and --y must be integers".to_string());
    }
    let x = x as i64;
    let y = y as i64;

    // Start from a clean log buffer so only this run's events are counted.
    run_serial(&adb, &serial, &["logcat", "-c"])?;

    let pid_arg = format!("--pid={pid}");
    let mut logcat = Command::new(&adb)
        .args(["-s", &serial, "logcat", "-v", "brief", &pid_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start adb logcat: {error}"))?;

    let stdout = logcat.stdout.take().expect("logcat stdout is piped");
    let stderr = logcat.stderr.take().expect("logcat stderr is piped");
    let (event_sender, event_receiver) = mpsc::channel::<LatencyEvent>();
    let reader = thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if let Some(event) = latency::parse_latency_line(&line)
                        && event_sender.send(event).is_err()
                    {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    let stderr_reader = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut text = String::new();
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => text.push_str(&String::from_utf8_lossy(&buffer[..read])),
                Err(_) => break,
            }
        }
        text
    });

    numbers::sleep_ms(300.0); // let logcat attach before the first tap

    eprintln!(
        "device {serial}: tapping ({x}, {y}) {} times, every {interval} ms",
        options.taps,
        interval = options.interval
    );
    let mut tap_error = None;
    for tap in 0..options.taps {
        let x_arg = x.to_string();
        let y_arg = y.to_string();
        let output = run_serial(&adb, &serial, &["shell", "input", "tap", &x_arg, &y_arg]);
        match output {
            Err(error) => {
                tap_error = Some(error);
                break;
            }
            Ok(output) if !output.status.success() => {
                tap_error = Some(format!(
                    "input tap failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
                break;
            }
            Ok(_) => {}
        }
        if tap + 1 < options.taps {
            numbers::sleep_ms(options.interval);
        }
    }

    numbers::sleep_ms(options.settle); // let the last events reach logcat
    terminate(&logcat);
    let _ = logcat.wait();
    let _ = reader.join();
    let stderr_text = stderr_reader.join().unwrap_or_default();
    let events: Vec<LatencyEvent> = event_receiver.try_iter().collect();

    if let Some(error) = tap_error {
        return Err(error);
    }

    let valid: Vec<i64> = events
        .iter()
        .filter(|event| event.dispatch_ms >= 0)
        .map(|event| event.dispatch_ms)
        .collect();
    let overall = latency::summarize(&valid);
    let mut by_action: Vec<(String, Vec<i64>)> = Vec::new();
    for event in &events {
        let action = event.action.as_str();
        if let Some(entry) = by_action.iter_mut().find(|(name, _)| name == action) {
            entry.1.push(event.dispatch_ms);
        } else {
            by_action.push((action.to_string(), vec![event.dispatch_ms]));
        }
    }

    fs::write(&options.out, latency::to_csv(&events))
        .map_err(|error| format!("failed to write {}: {error}", options.out))?;

    println!();
    println!("device:  {serial}");
    println!("taps:    {} at ({x}, {y})", options.taps);
    let counts = by_action
        .iter()
        .map(|(action, values)| format!("{action}={}", values.len()))
        .collect::<Vec<_>>()
        .join(" ");
    let counts = if counts.is_empty() {
        "none".to_string()
    } else {
        counts
    };
    println!("events:  {} ({counts})", events.len());
    println!(
        "dispatchMs: count={} min={} p50={} p95={} max={}",
        overall.count,
        fmt_opt(overall.min),
        fmt_opt(overall.p50),
        fmt_opt(overall.p95),
        fmt_opt(overall.max)
    );
    for (action, values) in &by_action {
        print_summary(action, &latency::summarize(values));
    }
    let rejected = events.len() - valid.len();
    if rejected > 0 {
        println!("  rejected (clock guard, dispatchMs=-1): {rejected}");
    }
    let csv_path =
        std::path::absolute(&options.out).unwrap_or_else(|_| PathBuf::from(&options.out));
    println!("csv:     {}", csv_path.display());

    if events.is_empty() {
        let hint = stderr_text.trim();
        return Err(if hint.is_empty() {
            "no LATENCY lines captured".to_string()
        } else {
            format!("no LATENCY lines captured (logcat: {hint})")
        });
    }
    Ok(())
}

fn main() {
    let options = match parse_cli() {
        Ok(Some(options)) => options,
        Ok(None) => return,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = measure(options) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_override_and_physical_sizes() {
        assert_eq!(
            parse_dimension("Physical size: 1080x1920\n", "Physical size:"),
            Some((1080, 1920))
        );
        assert_eq!(
            parse_dimension(
                "Physical size: 1080x1920\nOverride size: 720x1280\n",
                "Override size:"
            ),
            Some((720, 1280))
        );
        assert_eq!(parse_dimension("garbage", "Override size:"), None);
    }
}
