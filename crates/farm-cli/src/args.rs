//! Command-line parsing and pairing-field validation.
//!
//! Mirrors the flags of the former `scripts/remote-node-client.mjs`:
//! `--relay`, `--device-id`, `--code`, `--seconds`, `--tap` and
//! `--dump-h264`. Device ids are trimmed and lowercased, pairing codes may be
//! typed with spaces/dashes, and the one-time code is never echoed by
//! [`std::fmt::Debug`].

use std::fmt;
use std::path::PathBuf;

use device_farm_security::{canonicalize_pairing_code, pairing_code_hash};

/// Relay used when `--relay` is omitted or empty.
pub const DEFAULT_RELAY_URL: &str = "ws://127.0.0.1:8080";
/// Session length used when `--seconds` is omitted.
pub const DEFAULT_SECONDS: u64 = 15;

pub const HELP: &str = "\
farm-cli [options]
  --relay <ws-url>     relay base URL (default ws://127.0.0.1:8080)
  --device-id <id>     device ID shown by the host agent
  --code <code>        one-time pairing code (XXXX-XXXX-XXXX-XXXX)
  --tap <x>,<y>        send one tap after the session is active (control scope)
  --seconds <n>        exit after n seconds (default 15)
  --dump-h264 <path>   write the received H.264 NAL units to an Annex-B file
  -h, --help           show this help";

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Help,
    Run(RunArgs),
}

/// A validated session request. The pairing code is kept only in its
/// canonical form and redacted from `Debug`.
#[derive(Clone, PartialEq)]
pub struct RunArgs {
    /// Normalized relay base URL (`ws://` or `wss://`, no trailing slash).
    pub relay: String,
    /// 16-character lowercase base32 device id.
    pub device_id: String,
    /// Canonical 16-character uppercase pairing code.
    pub canonical_code: String,
    /// SHA-256 pairing-code hash sent in the relay `claim`.
    pub code_hash: [u8; 32],
    /// How long the session may run.
    pub seconds: u64,
    /// One tap to send after the handshake, clamped to `0..=1`.
    pub tap: Option<(f32, f32)>,
    /// Optional Annex-B H.264 dump file.
    pub dump_h264: Option<PathBuf>,
}

// The one-time pairing code must never reach a log line.
impl fmt::Debug for RunArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunArgs")
            .field("relay", &self.relay)
            .field("device_id", &self.device_id)
            .field("code", &"<redacted>")
            .field("code_hash", &"<redacted>")
            .field("seconds", &self.seconds)
            .field("tap", &self.tap)
            .field("dump_h264", &self.dump_h264)
            .finish()
    }
}

/// Why a command line was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgsError {
    MissingValue(String),
    UnknownArgument(String),
    InvalidSeconds,
    InvalidTap,
    MissingPairing,
    InvalidDeviceId,
    InvalidPairingCode,
    InvalidRelay,
}

impl fmt::Display for ArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingValue(flag) => write!(f, "{flag} needs a value"),
            Self::UnknownArgument(flag) => write!(f, "unknown argument: {flag}"),
            Self::InvalidSeconds => f.write_str("--seconds expects a non-negative integer"),
            Self::InvalidTap => f.write_str("--tap expects x,y in 0..1"),
            Self::MissingPairing => f.write_str("--device-id and --code are required"),
            Self::InvalidDeviceId => {
                f.write_str("device id must be 16 base32 characters (a-z, 2-7)")
            }
            Self::InvalidPairingCode => f.write_str("invalid pairing code"),
            Self::InvalidRelay => f.write_str("relay URL must start with ws:// or wss://"),
        }
    }
}

impl std::error::Error for ArgsError {}

fn take_value(argv: &[String], index: &mut usize, flag: &str) -> Result<String, ArgsError> {
    *index += 1;
    argv.get(*index)
        .cloned()
        .ok_or_else(|| ArgsError::MissingValue(flag.to_string()))
}

/// Trims a relay URL and maps `http(s)://` to `ws(s)://`; a trailing slash is
/// dropped because the client appends `/ws/client` itself. An empty value
/// means [`DEFAULT_RELAY_URL`].
pub fn normalize_relay_url(input: &str) -> Result<String, ArgsError> {
    let url = input.trim().trim_end_matches('/');
    let url = if url.is_empty() {
        DEFAULT_RELAY_URL.to_string()
    } else if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        url.to_string()
    };
    if url.starts_with("ws://") || url.starts_with("wss://") {
        Ok(url)
    } else {
        Err(ArgsError::InvalidRelay)
    }
}

/// Trims and lowercases a device id, then requires the 16-character base32
/// form derived from the device public key.
pub fn normalize_device_id(input: &str) -> Result<String, ArgsError> {
    let device_id = input.trim().to_ascii_lowercase();
    if device_id.len() != 16
        || !device_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(&byte))
    {
        return Err(ArgsError::InvalidDeviceId);
    }
    Ok(device_id)
}

/// Parses `x,y`, requiring finite numbers and clamping to `0..=1` (the same
/// clamp the browser viewer applied when encoding the tap).
pub fn parse_tap(input: &str) -> Result<(f32, f32), ArgsError> {
    let (x, y) = input.split_once(',').ok_or(ArgsError::InvalidTap)?;
    let x: f32 = x.trim().parse().map_err(|_| ArgsError::InvalidTap)?;
    let y: f32 = y.trim().parse().map_err(|_| ArgsError::InvalidTap)?;
    if !x.is_finite() || !y.is_finite() {
        return Err(ArgsError::InvalidTap);
    }
    Ok((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

/// Parses the argument list (without the program name).
pub fn parse_args<I, S>(argv: I) -> Result<Command, ArgsError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let argv: Vec<String> = argv.into_iter().map(Into::into).collect();
    let mut relay = DEFAULT_RELAY_URL.to_string();
    let mut device_id: Option<String> = None;
    let mut code: Option<String> = None;
    let mut seconds = DEFAULT_SECONDS;
    let mut tap = None;
    let mut dump_h264 = None;
    let mut help = false;

    let mut index = 0;
    while index < argv.len() {
        let flag = argv[index].clone();
        match flag.as_str() {
            "--relay" => relay = take_value(&argv, &mut index, &flag)?,
            "--device-id" => device_id = Some(take_value(&argv, &mut index, &flag)?),
            "--code" => code = Some(take_value(&argv, &mut index, &flag)?),
            "--seconds" => {
                let value = take_value(&argv, &mut index, &flag)?;
                seconds = value
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| ArgsError::InvalidSeconds)?;
            }
            "--tap" => tap = Some(parse_tap(&take_value(&argv, &mut index, &flag)?)?),
            "--dump-h264" => dump_h264 = Some(PathBuf::from(take_value(&argv, &mut index, &flag)?)),
            "-h" | "--help" => help = true,
            _ => return Err(ArgsError::UnknownArgument(flag)),
        }
        index += 1;
    }

    if help {
        return Ok(Command::Help);
    }
    let (Some(device_id), Some(code)) = (device_id, code) else {
        return Err(ArgsError::MissingPairing);
    };
    let device_id = normalize_device_id(&device_id)?;
    let canonical_code = canonicalize_pairing_code(&code).ok_or(ArgsError::InvalidPairingCode)?;
    let code_hash =
        pairing_code_hash(&device_id, &canonical_code).ok_or(ArgsError::InvalidPairingCode)?;
    Ok(Command::Run(RunArgs {
        relay: normalize_relay_url(&relay)?,
        device_id,
        canonical_code,
        code_hash,
        seconds,
        tap,
        dump_h264,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_security::hex_encode;

    fn parse(argv: &[&str]) -> Result<Command, ArgsError> {
        parse_args(argv.iter().copied())
    }

    fn run(argv: &[&str]) -> RunArgs {
        match parse(argv) {
            Ok(Command::Run(args)) => args,
            other => panic!("expected a run command, got {other:?}"),
        }
    }

    #[test]
    fn help_needs_no_pairing_fields() {
        assert_eq!(parse(&["--help"]).unwrap(), Command::Help);
        assert_eq!(parse(&["-h"]).unwrap(), Command::Help);
        assert_eq!(parse(&["--device-id", "x", "-h"]).unwrap(), Command::Help);
    }

    #[test]
    fn device_id_and_code_are_required() {
        assert_eq!(parse(&[]).unwrap_err(), ArgsError::MissingPairing);
        assert_eq!(
            parse(&["--device-id", "abcdefghijklmnop"]).unwrap_err(),
            ArgsError::MissingPairing
        );
        assert_eq!(
            parse(&["--code", "ABCDEFGHIJKLMNOP"]).unwrap_err(),
            ArgsError::MissingPairing
        );
    }

    #[test]
    fn defaults_match_the_node_client() {
        let args = run(&[
            "--device-id",
            "abcdefghijklmnop",
            "--code",
            "ABCDEFGHIJKLMNOP",
        ]);
        assert_eq!(args.relay, DEFAULT_RELAY_URL);
        assert_eq!(args.seconds, DEFAULT_SECONDS);
        assert_eq!(args.tap, None);
        assert_eq!(args.dump_h264, None);
        assert_eq!(args.device_id, "abcdefghijklmnop");
        assert_eq!(args.canonical_code, "ABCDEFGHIJKLMNOP");
    }

    #[test]
    fn flags_are_parsed() {
        let args = run(&[
            "--relay",
            "ws://10.0.0.5:9000/",
            "--device-id",
            "ABCDEFGHIJKLMNOP",
            "--code",
            " abcd-efgh-ijkl-mnop ",
            "--seconds",
            "3",
            "--tap",
            "-1,2",
            "--dump-h264",
            "out.h264",
        ]);
        assert_eq!(args.relay, "ws://10.0.0.5:9000");
        assert_eq!(args.device_id, "abcdefghijklmnop");
        assert_eq!(args.canonical_code, "ABCDEFGHIJKLMNOP");
        assert_eq!(args.seconds, 3);
        assert_eq!(args.tap, Some((0.0, 1.0)));
        assert_eq!(args.dump_h264, Some(PathBuf::from("out.h264")));
    }

    #[test]
    fn code_hash_matches_the_security_known_answer() {
        let args = run(&[
            "--device-id",
            "6kvi5mdg4pr65n27",
            "--code",
            "ABCDEFGHIJKLMNOP",
        ]);
        assert_eq!(
            hex_encode(&args.code_hash),
            "b684e5196ef3236bd850fe93d17cc77f7baba05f8670d05e8378e2fa12c6e3c4"
        );
    }

    #[test]
    fn invalid_device_ids_are_rejected() {
        for device_id in [
            "",
            "short",
            "6kvi5mdg4pr65n2",
            "6kvi5mdg4pr65n278",
            "6kvi5mdg4pr65n0",
            "6kvi5mdg4pr65n1",
            "6kvi5mdg4pr65n8",
            "6kvi5mdg4pr65né",
        ] {
            assert_eq!(
                parse(&["--device-id", device_id, "--code", "ABCDEFGHIJKLMNOP"]).unwrap_err(),
                ArgsError::InvalidDeviceId,
                "expected rejection for {device_id:?}"
            );
            assert_eq!(
                normalize_device_id(device_id).unwrap_err(),
                ArgsError::InvalidDeviceId
            );
        }
        assert_eq!(
            normalize_device_id(" ABCDEFGHIJKLMNOP ").unwrap(),
            "abcdefghijklmnop"
        );
    }

    #[test]
    fn invalid_pairing_codes_are_rejected() {
        for code in [
            "",
            "short",
            "ABCDEFGHIJKLMNO0",
            "ABCDEFGHIJKLMNOPQ",
            "ABCD-EFGH-IJKL-MN0P",
            "ABCDEFGHIJKLMNOé",
        ] {
            assert_eq!(
                parse(&["--device-id", "abcdefghijklmnop", "--code", code]).unwrap_err(),
                ArgsError::InvalidPairingCode,
                "expected rejection for {code:?}"
            );
        }
    }

    #[test]
    fn relay_urls_are_normalized() {
        assert_eq!(normalize_relay_url("").unwrap(), DEFAULT_RELAY_URL);
        assert_eq!(
            normalize_relay_url(" http://127.0.0.1:8091/ ").unwrap(),
            "ws://127.0.0.1:8091"
        );
        assert_eq!(
            normalize_relay_url("https://relay.example/").unwrap(),
            "wss://relay.example"
        );
        assert_eq!(
            normalize_relay_url("ws://127.0.0.1:8080").unwrap(),
            "ws://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_relay_url("ftp://relay").unwrap_err(),
            ArgsError::InvalidRelay
        );
    }

    #[test]
    fn malformed_values_are_rejected() {
        let base = [
            "--device-id",
            "abcdefghijklmnop",
            "--code",
            "ABCDEFGHIJKLMNOP",
        ];
        assert_eq!(
            parse(&["--relay"]).unwrap_err(),
            ArgsError::MissingValue("--relay".to_string())
        );
        assert_eq!(
            parse(&["--bogus"]).unwrap_err(),
            ArgsError::UnknownArgument("--bogus".to_string())
        );
        assert_eq!(
            parse(&["--seconds", "-1", base[0], base[1], base[2], base[3]]).unwrap_err(),
            ArgsError::InvalidSeconds
        );
        assert_eq!(
            parse(&["--seconds", "1.5", base[0], base[1], base[2], base[3]]).unwrap_err(),
            ArgsError::InvalidSeconds
        );
        for tap in ["1", "1,", "a,2", "NaN,0.5", "0.5,Infinity"] {
            assert_eq!(
                parse(&["--tap", tap, base[0], base[1], base[2], base[3]]).unwrap_err(),
                ArgsError::InvalidTap,
                "expected rejection for {tap:?}"
            );
        }
    }

    #[test]
    fn debug_redacts_the_pairing_code() {
        let args = run(&[
            "--device-id",
            "abcdefghijklmnop",
            "--code",
            "ABCDEFGHIJKLMNOP",
        ]);
        let debug = format!("{args:?}");
        assert!(!debug.contains("ABCDEFGHIJKLMNOP"), "{debug}");
        assert!(!debug.contains("b684e519"), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
    }
}
