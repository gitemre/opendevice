# Contributing to OpenDevice

Thank you for your interest in contributing to **OpenDevice**!

## Development Prerequisites

- **Rust `1.99.1`** (edition 2024) with `rustfmt` and `clippy`
- Optional security/dependency tools: `cargo-audit`, `cargo-deny`
- Optional hardware testing tools:
  - **Android**: `adb` (Android Platform Tools) and `scrcpy-server.jar`
  - **iOS**: `usbmuxd` (built-in on macOS, **Apple Devices** on Windows, `usbmuxd` on Linux)

Verify your host setup at any time with:

```bash
cargo run -p device-farm-agent -- --doctor
```

## Project Layout

See the [Architecture & Workspace Layout](README.md#architecture) section in `README.md` for an overview of all crates and how media, input, LAN discovery, and P2P/relay transports fit together.

## Local Checks Before Opening a PR

Please make sure formatting, lints, and tests pass cleanly:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --exclude farm-wall
cargo test -p farm-wall --lib
```

If you added or updated dependencies, verify license and advisory policies against [deny.toml](deny.toml) and [.cargo/audit.toml](.cargo/audit.toml):

```bash
cargo deny check licenses
cargo audit
```

## Useful Developer Commands

- Run the full local dev stack: `cargo xtask dev`
- Run the [P2P lab](docs/remote-sharing.md#4-single-computer-p2p-lab) on one machine with `cargo p2p-lab`. Use `OD_LAB_WAIT_GUEST=1 cargo p2p-lab` to include the full host approval timeout.
- Run unit tests for a single crate: `cargo test -p farm-server` / `cargo test -p device-farm-p2p`
- Package macOS `.app` bundle: `cargo xtask package-mac-app`
- Package Windows portable `.zip`: `cargo xtask package-win`
- Set up legacy iOS runner (iOS 15–26): `cargo xtask ios-setup`

## Pull Request Guidelines

- Keep pull requests focused and include unit or integration tests for bug fixes and new behavior.
- Keep platform-specific dependencies behind `[target.'cfg(...)'.dependencies]` so macOS, Windows, and Linux builds stay green.
- Never commit personal device names, real UDIDs/serials, private IPs, or tokens in code, tests, or screenshots.
- Document any new CLI flags or environment variables in `README.md` (and `docs/remote-sharing.md` / `SECURITY.md` where applicable).

## Security Issues

If you discover a security vulnerability, please **do not** open a public issue or PR. Follow the private disclosure instructions in [SECURITY.md](SECURITY.md).
