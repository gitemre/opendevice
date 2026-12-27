//! Shared argument-parsing helpers.

pub fn help_requested(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

/// Match `--flag value` and `--flag=value`; returns the value when `arg` is a
/// form of `flag`. `index` is advanced past a separate value.
pub fn option_value<'a>(
    arg: &'a str,
    flag: &str,
    args: &'a [String],
    index: &mut usize,
) -> anyhow::Result<Option<&'a str>> {
    if arg == flag {
        *index += 1;
        return args
            .get(*index)
            .map(|value| Some(value.as_str()))
            .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"));
    }
    if let Some(value) = arg
        .strip_prefix(flag)
        .and_then(|tail| tail.strip_prefix('='))
    {
        return Ok(Some(value));
    }
    Ok(None)
}
