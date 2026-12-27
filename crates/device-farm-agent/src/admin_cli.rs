//! Command-line client for the loopback admin API.
//!
//! The agent serves JSON over HTTP on `127.0.0.1`; this is the replacement for
//! the retired browser admin page. The admin token only ever travels in the
//! `X-Admin-Token` request header and is never printed or logged.

use std::{fmt, time::Duration};

const USAGE: &str = "\
Usage: device-farm-agent admin --url <http://127.0.0.1:port> [--token <token>] <command>

Commands:
  status                                     Show the relay URL and attached devices
  code <device-id> [view|control] [ttl-secs] Issue a one-time pairing code
                                             (default scope: view; default TTL: server default)
  revoke <device-id>                         Revoke the pending offer and active session
  install <device-id> <apk-path>             Install a host-local APK

--url and --token may also be written as --url=<value> / --token=<value>.
The token is the per-launch admin token printed by device-farm-agent at startup.
Set LDF_ADMIN_TOKEN in the environment to avoid passing --token on the command line.";

/// Runs one `device-farm-agent admin ...` invocation and prints its output.
pub fn run(args: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let output = execute(args)?;
    println!("{output}");
    Ok(())
}

/// Executes one admin CLI invocation and returns the text to print.
///
/// Kept separate from [`run`] so tests can assert on output and errors
/// without capturing stdout.
pub fn execute(args: impl Iterator<Item = String>) -> anyhow::Result<String> {
    let args: Vec<String> = args.collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(USAGE.to_string());
    }
    let parsed = parse_args(args.into_iter())?;
    let client = AdminClient::new(&parsed.url, parsed.token)?;
    match parsed.command {
        Command::Status => client.get("/api/status"),
        Command::Code {
            device_id,
            scope,
            ttl_secs,
        } => {
            let mut body = serde_json::json!({ "scope": scope });
            if let Some(ttl_secs) = ttl_secs {
                body["ttl_secs"] = serde_json::json!(ttl_secs);
            }
            client.post(
                &format!("/api/devices/{}/codes", encode_segment(&device_id)),
                Some(&body.to_string()),
            )
        }
        Command::Revoke { device_id } => client.post(
            &format!("/api/devices/{}/revoke", encode_segment(&device_id)),
            None,
        ),
        Command::Install {
            device_id,
            apk_path,
        } => {
            let body = serde_json::json!({ "apk_path": apk_path }).to_string();
            client.post(
                &format!("/api/devices/{}/install", encode_segment(&device_id)),
                Some(&body),
            )
        }
    }
}

struct AdminArgs {
    url: String,
    token: String,
    command: Command,
}

enum Command {
    Status,
    Code {
        device_id: String,
        scope: &'static str,
        ttl_secs: Option<u64>,
    },
    Revoke {
        device_id: String,
    },
    Install {
        device_id: String,
        apk_path: String,
    },
}

fn parse_args(mut args: impl Iterator<Item = String>) -> anyhow::Result<AdminArgs> {
    let mut url = None;
    let mut token = None;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        let (flag, inline) = split_flag(arg);
        match flag.as_str() {
            "--url" => url = Some(next_value(&mut args, inline, "--url")?),
            "--token" => token = Some(next_value(&mut args, inline, "--token")?),
            _ if flag.starts_with('-') => {
                anyhow::bail!("unexpected option for admin: {flag} (try --help)")
            }
            _ => {
                if inline.is_some() {
                    anyhow::bail!("unexpected value for argument: {flag}");
                }
                positional.push(flag);
            }
        }
    }
    let url = url.ok_or_else(|| anyhow::anyhow!("--url is required (try --help)"))?;
    let token = token
        .or_else(|| {
            std::env::var("LDF_ADMIN_TOKEN")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .ok_or_else(|| {
            anyhow::anyhow!("--token or LDF_ADMIN_TOKEN is required (try --help)")
        })?;
    let command = parse_command(positional)?;
    Ok(AdminArgs {
        url,
        token,
        command,
    })
}

fn parse_command(positional: Vec<String>) -> anyhow::Result<Command> {
    let mut args = positional.into_iter();
    let command = args.next().ok_or_else(|| {
        anyhow::anyhow!("missing command (expected status, code, revoke or install)")
    })?;
    match command.as_str() {
        "status" => {
            no_more_args(args, "status")?;
            Ok(Command::Status)
        }
        "code" => {
            let device_id = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("code needs a device id"))?;
            let scope = match args.next().as_deref() {
                None | Some("view") => "view",
                Some("control") => "control",
                Some(other) => {
                    anyhow::bail!("invalid scope {other:?} (expected view or control)");
                }
            };
            let ttl_secs = args
                .next()
                .map(|value| {
                    value
                        .parse::<u64>()
                        .map_err(|_| anyhow::anyhow!("invalid ttl-secs: {value}"))
                })
                .transpose()?;
            no_more_args(args, "code")?;
            Ok(Command::Code {
                device_id,
                scope,
                ttl_secs,
            })
        }
        "revoke" => {
            let device_id = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("revoke needs a device id"))?;
            no_more_args(args, "revoke")?;
            Ok(Command::Revoke { device_id })
        }
        "install" => {
            let device_id = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("install needs a device id"))?;
            let apk_path = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("install needs an apk path"))?;
            no_more_args(args, "install")?;
            Ok(Command::Install {
                device_id,
                apk_path,
            })
        }
        other => {
            anyhow::bail!("unknown command {other:?} (expected status, code, revoke or install)")
        }
    }
}

fn no_more_args(mut args: impl Iterator<Item = String>, command: &str) -> anyhow::Result<()> {
    if let Some(extra) = args.next() {
        anyhow::bail!("unexpected argument for {command}: {extra}");
    }
    Ok(())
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

/// Percent-encodes one path segment (device ids are hex today, but an id must
/// never be able to escape its `/api/devices/{id}/...` position).
fn encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

struct AdminClient {
    base_url: String,
    token: String,
    agent: ureq::Agent,
}

impl fmt::Debug for AdminClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminClient")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl AdminClient {
    fn new(url: &str, token: String) -> anyhow::Result<Self> {
        let base_url = url.trim().trim_end_matches('/').to_string();
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            anyhow::bail!("--url must start with http:// or https://");
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .build();
        Ok(Self {
            base_url,
            token,
            agent,
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn get(&self, path: &str) -> anyhow::Result<String> {
        let request = self
            .agent
            .get(&self.endpoint(path))
            .set("X-Admin-Token", &self.token);
        finish(request.call())
    }

    fn post(&self, path: &str, body: Option<&str>) -> anyhow::Result<String> {
        let request = self
            .agent
            .post(&self.endpoint(path))
            .set("X-Admin-Token", &self.token);
        match body {
            Some(body) => finish(
                request
                    .set("Content-Type", "application/json")
                    .send_string(body),
            ),
            None => finish(request.call()),
        }
    }
}

fn finish(result: Result<ureq::Response, ureq::Error>) -> anyhow::Result<String> {
    match result {
        Ok(response) => {
            let body = response
                .into_string()
                .map_err(|error| anyhow::anyhow!("failed to read admin API response: {error}"))?;
            Ok(pretty_json(&body))
        }
        Err(ureq::Error::Status(code, response)) => {
            let body = response.into_string().unwrap_or_default();
            anyhow::bail!(
                "admin API request failed ({code}): {}",
                error_message(&body)
            )
        }
        Err(ureq::Error::Transport(error)) => {
            anyhow::bail!("admin API request failed: {error}")
        }
    }
}

/// Extracts `{"error": "..."}` from an admin API error body, falling back to
/// the raw body.
fn error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(message) = value.get("error").and_then(|error| error.as_str())
    {
        return message.to_string();
    }
    let body = body.trim();
    if body.is_empty() {
        "request failed".to_string()
    } else {
        body.to_string()
    }
}

fn pretty_json(body: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| body.to_string()),
        Err(_) => body.to_string(),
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
    fn parses_inline_flag_values_and_defaults() {
        let parsed = parse_args(args(&[
            "--url=http://127.0.0.1:1234",
            "--token",
            "secret",
            "code",
            "fake-0",
        ]))
        .expect("parse args");
        assert_eq!(parsed.url, "http://127.0.0.1:1234");
        assert_eq!(parsed.token, "secret");
        match parsed.command {
            Command::Code {
                device_id,
                scope,
                ttl_secs,
            } => {
                assert_eq!(device_id, "fake-0");
                assert_eq!(scope, "view");
                assert_eq!(ttl_secs, None);
            }
            _ => panic!("expected code command"),
        }
    }

    #[test]
    fn parses_scope_and_ttl() {
        let parsed = parse_args(args(&[
            "--url",
            "http://127.0.0.1:1234",
            "--token",
            "secret",
            "code",
            "fake-0",
            "control",
            "30",
        ]))
        .expect("parse args");
        match parsed.command {
            Command::Code {
                scope, ttl_secs, ..
            } => {
                assert_eq!(scope, "control");
                assert_eq!(ttl_secs, Some(30));
            }
            _ => panic!("expected code command"),
        }
    }

    #[test]
    fn rejects_missing_flags_and_bad_commands() {
        for values in [
            &["--token", "secret", "status"][..],
            &["--url", "http://127.0.0.1:1", "status"][..],
            &["--url", "http://127.0.0.1:1", "--token", "secret"][..],
            &["--url", "http://127.0.0.1:1", "--token", "secret", "nope"][..],
            &["--url", "http://127.0.0.1:1", "--token", "secret", "code"][..],
            &[
                "--url",
                "http://127.0.0.1:1",
                "--token",
                "secret",
                "code",
                "fake-0",
                "admin",
            ][..],
            &[
                "--url",
                "http://127.0.0.1:1",
                "--token",
                "secret",
                "code",
                "fake-0",
                "view",
                "fast",
            ][..],
            &[
                "--url",
                "http://127.0.0.1:1",
                "--token",
                "secret",
                "status",
                "extra",
            ][..],
        ] {
            assert!(parse_args(args(values)).is_err(), "must reject {values:?}");
        }
    }

    #[test]
    fn help_is_available_without_url_or_token() {
        let output = execute(args(&["--help"])).expect("help");
        assert!(output.contains("device-farm-agent admin --url"));
        assert!(output.contains("status"));
    }

    #[test]
    fn rejects_non_http_urls() {
        let error = AdminClient::new("ftp://127.0.0.1", "secret".to_string())
            .expect_err("ftp must be rejected");
        assert!(error.to_string().contains("http://"));
    }

    #[test]
    fn debug_output_redacts_the_token() {
        let client = AdminClient::new("http://127.0.0.1:1", "super-secret".to_string()).unwrap();
        let debug = format!("{client:?}");
        assert!(!debug.contains("super-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn encodes_path_segments() {
        assert_eq!(encode_segment("fake-0"), "fake-0");
        assert_eq!(encode_segment("../revoke"), "..%2Frevoke");
        assert_eq!(encode_segment("a b"), "a%20b");
    }

    #[test]
    fn error_message_prefers_the_json_error_field() {
        assert_eq!(
            error_message(r#"{"error":"unknown device"}"#),
            "unknown device"
        );
        assert_eq!(error_message("plain failure\n"), "plain failure");
        assert_eq!(error_message(""), "request failed");
    }

    #[test]
    fn pretty_json_formats_json_and_passes_text_through() {
        assert_eq!(
            pretty_json(r#"{"revoked":true}"#),
            "{\n  \"revoked\": true\n}"
        );
        assert_eq!(pretty_json("not json"), "not json");
    }
}
