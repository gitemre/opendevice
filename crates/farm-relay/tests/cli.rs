use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_farm-relay");

fn relay_command() -> Command {
    let mut command = Command::new(BIN);
    command
        .env_remove("LDF_BIND")
        .env_remove("LDF_ENROLLMENT_TOKEN");
    command
}

#[test]
fn help_flags_exit_zero_without_token_and_print_usage() {
    for flag in ["--help", "-h"] {
        let output = relay_command().arg(flag).output().unwrap();
        assert!(
            output.status.success(),
            "expected success for {flag}, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for expected in [
            "--bind",
            "--enrollment-token",
            "LDF_BIND",
            "LDF_ENROLLMENT_TOKEN",
            "127.0.0.1:8080",
        ] {
            assert!(
                stdout.contains(expected),
                "help output for {flag} missing {expected}: {stdout}"
            );
        }
    }
}

#[test]
fn unknown_arguments_error_without_echoing_secret_values() {
    let secret = "super-secret-enrollment-token-value";
    for args in [
        vec!["--bogus"],
        vec!["--bogus", secret],
        vec![secret],
        vec!["--enrollment-token", secret, "--bogus"],
        vec!["--enrollment-token", secret, secret],
    ] {
        let output = relay_command().args(&args).output().unwrap();
        assert!(
            !output.status.success(),
            "expected failure for args {args:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("unknown argument"),
            "expected unknown argument error for {args:?}, got: {stderr}"
        );
        assert!(
            !stderr.contains(secret),
            "stderr leaked secret for {args:?}: {stderr}"
        );
    }
}

#[test]
fn missing_enrollment_token_keeps_existing_error() {
    let output = relay_command().output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "missing enrollment token: pass --enrollment-token or set LDF_ENROLLMENT_TOKEN"
        ),
        "unexpected stderr: {stderr}"
    );
}
