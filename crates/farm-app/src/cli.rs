//! `farm` argument parsing: the no-argument default and the subcommands.

use anyhow::{Context, bail};

const FARM_HELP: &str = "\
OpenDevice - native mobile device hub & remote control

Usage:
  farm                         open the wall with an embedded farm-server
  farm [-- WALL-FLAGS...]      same, forwarding flags to the wall (--snap, --tree, --scene, ...)
  farm server [--bind ADDR]    run the farm server alone
  farm wall                    run the native wall alone
  farm relay [--bind ADDR] [--enrollment-token TOKEN]
                               run the relay alone
  farm agent [ARGS...]         run the device-farm-agent host agent
  farm --help                  show this help

With no arguments farm starts farm-server on 127.0.0.1:8080 (or reuses one
already listening there) and opens the wall against it: one process, one
window. The subcommands run each piece on its own, exactly like the
standalone binaries.

Environment:
  FARM_WALL_SERVER            wall server URL (default http://127.0.0.1:8080)
  FARM_BIND, FARM_RECORDINGS   farm server bind address and recordings dir
  LDF_BIND, LDF_ENROLLMENT_TOKEN
                              relay defaults

Run `farm <command> --help` for a command's own options.
";

const SERVER_HELP: &str = "\
Usage: farm server [--bind ADDR]

Runs the farm server alone (REST, device/viewer sockets, recordings).

Options:
  --bind ADDR   Bind address (env FARM_BIND, default 127.0.0.1:8080)
  -h, --help    Show this help message

Environment:
  FARM_RECORDINGS          Legacy archive directory (default `recordings`)
  FARM_RECORDINGS_MAX_MB   Legacy archive cleanup at startup in MB (default 1024, 0 disables)
";

const RELAY_HELP: &str = "\
Usage: farm relay [--bind ADDR] [--enrollment-token TOKEN] [--trust-proxy] [--trust-proxy-header MODE] [--stun-bind ADDR]

Runs the relay alone (agent registration, pairing codes, frame relay, optional STUN).

Options:
  --bind ADDR                   Bind address (env LDF_BIND, default 127.0.0.1:8080)
  --enrollment-token TOKEN      Relay enrollment token (env LDF_ENROLLMENT_TOKEN)
  --trust-proxy                 Read client IP from reverse-proxy headers (env LDF_TRUST_PROXY=1)
  --trust-proxy-header MODE     Proxy header mode: x-real-ip (default), cf-connecting-ip, x-forwarded-for (env LDF_TRUST_PROXY_HEADER)
  --stun-bind ADDR              Optional UDP STUN responder for Direct P2P (env LDF_STUN_BIND)
  -h, --help                    Show this help message
";

/// One parsed `farm` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// No subcommand: embedded server + wall.
    AllInOne,
    /// `farm server [--bind ADDR]`.
    Server { bind: Option<String> },
    /// `farm wall` (Rune parses its own flags from the process arguments).
    Wall,
    /// `farm relay [--bind ADDR] [--enrollment-token TOKEN] [--trust-proxy] [--trust-proxy-header MODE] [--stun-bind ADDR]`.
    Relay {
        bind: Option<String>,
        enrollment_token: Option<String>,
        trust_proxy: bool,
        trust_proxy_header: Option<String>,
        stun_bind: Option<String>,
    },
    /// `farm agent [ARGS...]`, passed through to `device-farm-agent`.
    Agent { args: Vec<String> },
    /// `farm --help`, `farm server --help`, `farm relay --help`.
    Help(HelpTopic),
}

/// Which usage text a help request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpTopic {
    Farm,
    Server,
    Relay,
}

impl HelpTopic {
    pub fn usage(self) -> &'static str {
        match self {
            HelpTopic::Farm => FARM_HELP,
            HelpTopic::Server => SERVER_HELP,
            HelpTopic::Relay => RELAY_HELP,
        }
    }
}

/// Parses arguments after the program name.
pub fn parse(args: impl IntoIterator<Item = String>) -> anyhow::Result<Command> {
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Command::AllInOne);
    };
    match first.as_str() {
        "-h" | "--help" => Ok(Command::Help(HelpTopic::Farm)),
        // Everything after `--` belongs to the wall's Rune runtime
        // (--snap/--tree/--scene/...). Rune reads the process arguments itself.
        "--" => Ok(Command::AllInOne),
        "server" => parse_server(args.collect()),
        "wall" => Ok(Command::Wall),
        "relay" => parse_relay(args.collect()),
        "agent" => Ok(Command::Agent {
            args: args.collect(),
        }),
        other if other.starts_with('-') => {
            bail!("unknown flag: {other} (run `farm --help` for usage)")
        }
        other => bail!("unknown command: {other} (run `farm --help` for usage)"),
    }
}

fn parse_server(args: Vec<String>) -> anyhow::Result<Command> {
    let mut bind = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(HelpTopic::Server)),
            "--bind" => {
                bind = Some(args.next().context("--bind requires an address")?);
            }
            other => {
                if let Some(value) = other.strip_prefix("--bind=") {
                    bind = Some(value.to_string());
                } else {
                    bail!("unknown argument for `farm server`: {other}");
                }
            }
        }
    }
    Ok(Command::Server { bind })
}

fn parse_relay(args: Vec<String>) -> anyhow::Result<Command> {
    let mut bind = None;
    let mut enrollment_token = None;
    let mut trust_proxy = false;
    let mut trust_proxy_header = None;
    let mut stun_bind = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(HelpTopic::Relay)),
            "--bind" => {
                bind = Some(args.next().context("--bind requires an address")?);
            }
            "--enrollment-token" => {
                enrollment_token =
                    Some(args.next().context("--enrollment-token requires a value")?);
            }
            "--trust-proxy" => {
                trust_proxy = true;
            }
            "--trust-proxy-header" => {
                trust_proxy_header = Some(
                    args.next()
                        .context("--trust-proxy-header requires a value")?,
                );
            }
            "--stun-bind" => {
                stun_bind = Some(args.next().context("--stun-bind requires an address")?);
            }
            other => {
                if let Some(value) = other.strip_prefix("--bind=") {
                    bind = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--enrollment-token=") {
                    enrollment_token = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--trust-proxy-header=") {
                    trust_proxy_header = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--stun-bind=") {
                    stun_bind = Some(value.to_string());
                } else {
                    bail!("unknown argument for `farm relay`: {other}");
                }
            }
        }
    }
    Ok(Command::Relay {
        bind,
        enrollment_token,
        trust_proxy,
        trust_proxy_header,
        stun_bind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> anyhow::Result<Command> {
        parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn no_arguments_is_the_all_in_one_app() {
        assert_eq!(parse_args(&[]).unwrap(), Command::AllInOne);
        // `--` hands the rest to the wall's Rune runtime.
        assert_eq!(
            parse_args(&["--", "--snap", "/tmp/wall.png", "--scene", "demo"]).unwrap(),
            Command::AllInOne
        );
    }

    #[test]
    fn subcommands_parse_with_their_flags() {
        assert_eq!(
            parse_args(&["server"]).unwrap(),
            Command::Server { bind: None }
        );
        assert_eq!(
            parse_args(&["server", "--bind", "127.0.0.1:9090"]).unwrap(),
            Command::Server {
                bind: Some("127.0.0.1:9090".into())
            }
        );
        assert_eq!(
            parse_args(&["server", "--bind=127.0.0.1:9091"]).unwrap(),
            Command::Server {
                bind: Some("127.0.0.1:9091".into())
            }
        );
        assert_eq!(parse_args(&["wall"]).unwrap(), Command::Wall);
        assert_eq!(
            parse_args(&[
                "relay",
                "--bind",
                "127.0.0.1:7070",
                "--enrollment-token",
                "secret"
            ])
            .unwrap(),
            Command::Relay {
                bind: Some("127.0.0.1:7070".into()),
                enrollment_token: Some("secret".into()),
                trust_proxy: false,
                trust_proxy_header: None,
                stun_bind: None,
            }
        );
        assert_eq!(
            parse_args(&[
                "relay",
                "--bind=127.0.0.1:7071",
                "--trust-proxy",
                "--trust-proxy-header=cf-connecting-ip",
                "--stun-bind=0.0.0.0:3478"
            ])
            .unwrap(),
            Command::Relay {
                bind: Some("127.0.0.1:7071".into()),
                enrollment_token: None,
                trust_proxy: true,
                trust_proxy_header: Some("cf-connecting-ip".into()),
                stun_bind: Some("0.0.0.0:3478".into()),
            }
        );
        assert_eq!(
            parse_args(&["agent", "--doctor", "--ios"]).unwrap(),
            Command::Agent {
                args: vec!["--doctor".into(), "--ios".into()]
            }
        );
    }

    #[test]
    fn help_topics_cover_the_top_level_and_flagged_subcommands() {
        assert_eq!(
            parse_args(&["--help"]).unwrap(),
            Command::Help(HelpTopic::Farm)
        );
        assert_eq!(parse_args(&["-h"]).unwrap(), Command::Help(HelpTopic::Farm));
        assert_eq!(
            parse_args(&["server", "--help"]).unwrap(),
            Command::Help(HelpTopic::Server)
        );
        assert_eq!(
            parse_args(&["relay", "--help"]).unwrap(),
            Command::Help(HelpTopic::Relay)
        );
        // `farm wall --help` and `farm agent --help` belong to those tools.
        assert_eq!(
            parse_args(&["wall", "--help"]).unwrap(),
            Command::Wall,
            "the wall's own flags are parsed by Rune from the process arguments"
        );
    }

    #[test]
    fn unknown_flags_and_commands_are_errors() {
        for args in [
            &["--bogus"][..],
            &["-x"][..],
            &["bogus"][..],
            &["server", "--bogus"][..],
            &["server", "extra"][..],
            &["relay", "--bogus"][..],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
    }

    #[test]
    fn flags_that_need_values_report_a_clear_error() {
        let err = parse_args(&["server", "--bind"]).unwrap_err().to_string();
        assert!(err.contains("--bind"), "{err}");
        let err = parse_args(&["relay", "--enrollment-token"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("--enrollment-token"), "{err}");
    }
}
