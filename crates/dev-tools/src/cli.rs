//! Minimal long-option parser matching the `node:util` `parseArgs` behavior
//! the original JavaScript helpers relied on: `--name value`, `--name=value`,
//! boolean `--flag`, `-h` for `--help`, and `--` to end option parsing.

use std::collections::{HashMap, HashSet};

#[derive(Debug, Default)]
pub struct ParsedArgs {
    values: HashMap<String, String>,
    flags: HashSet<String>,
}

impl ParsedArgs {
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }
}

/// Parse `args` (without the program name).
///
/// `value_options` take an argument, `flag_options` are booleans. Both tools
/// this backs take no positional arguments, so any positional is an error,
/// mirroring `parseArgs`' default `allowPositionals: false`.
pub fn parse(
    args: &[String],
    value_options: &[&str],
    flag_options: &[&str],
) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs::default();
    let mut index = 0;
    let mut options_done = false;
    while index < args.len() {
        let arg = &args[index];
        if options_done {
            return Err(format!("unexpected argument '{arg}'"));
        }
        if arg == "--" {
            options_done = true;
            index += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            if value_options.contains(&name) {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        index += 1;
                        args.get(index)
                            .cloned()
                            .ok_or_else(|| format!("option '--{name}' requires a value"))?
                    }
                };
                parsed.values.insert(name.to_string(), value);
            } else if flag_options.contains(&name) {
                if inline.is_some() {
                    return Err(format!("option '--{name}' does not take a value"));
                }
                parsed.flags.insert(name.to_string());
            } else {
                return Err(format!("unknown option '--{name}'"));
            }
            index += 1;
            continue;
        }
        if arg == "-h" && flag_options.contains(&"help") {
            parsed.flags.insert("help".to_string());
            index += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            return Err(format!("unknown option '{arg}'"));
        }
        return Err(format!("unexpected argument '{arg}'"));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_separate_and_inline_values() {
        let parsed = parse(
            &args(&["--host", "10.0.0.1", "--port=1234", "--help"]),
            &["host", "port"],
            &["help"],
        )
        .unwrap();
        assert_eq!(parsed.value("host"), Some("10.0.0.1"));
        assert_eq!(parsed.value("port"), Some("1234"));
        assert!(parsed.flag("help"));
    }

    #[test]
    fn short_h_maps_to_help() {
        let parsed = parse(&args(&["-h"]), &[], &["help"]).unwrap();
        assert!(parsed.flag("help"));
    }

    #[test]
    fn rejects_unknown_options_and_positionals() {
        assert!(parse(&args(&["--nope"]), &[], &[]).is_err());
        assert!(parse(&args(&["file.txt"]), &[], &[]).is_err());
    }

    #[test]
    fn rejects_flags_with_values() {
        assert!(parse(&args(&["--help=1"]), &[], &["help"]).is_err());
    }
}
