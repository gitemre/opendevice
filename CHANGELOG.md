# Changelog

All notable changes to **OpenDevice** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.2] - 2026-12-29

### Added
- Open the command palette with **⌘K** on macOS or **Ctrl+K** on Windows and Linux to find device actions and keyboard shortcuts.
- The **Info** panel shows live frame rate, video bitrate and local decode delay.

### Changed
- Device Overview, the sidebar, toolbar, inspector and dialogs now use Rune's OpenCode theme with Inter and OpenMono. The layout adapts to narrow windows and keeps device controls within reach.

### Fixed
- OpenDevice prepares the iPhone touch channel when a control session starts and checks it before the first touch after five seconds of inactivity. Quick taps now keep their minimum contact time even when USB delivery takes longer.

## [0.1.1] - 2026-12-28

### Added
- OpenDevice can download, verify, personalize and install the Developer Disk Image automatically for iOS 27+ screen capture. The viewer shows **Preparing iPhone…** during setup.
- Run `cargo p2p-lab` to test remote sharing on one computer. Run `cargo p2p-check` to check live STUN and DHT access without sharing a device.

### Fixed
- Direct P2P guests detect silent hosts during approval and setup using encrypted heartbeats. Both peers need the update for early detection.
- Direct P2P guests stop connecting when they receive the host's encrypted failure, rejection, cancellation or approval timeout notice over the DHT.
- UDP negotiation stops echoing acknowledgements during the final handshake. Relay viewers wait for an authenticated host frame before enabling control.
- Source builds now use Rust 1.99.1. The setup instructions include the Android scrcpy-server 3.3.1 download.
- The iPhone viewer shows capture failures and offers **Retry**. When the display service is missing, OpenDevice checks whether iOS lists a Developer Disk Image. Capture retries automatically and reports call and camera or microphone restrictions separately.
- Accepting a guest shows **Connecting…** and prevents duplicate approvals. The host refreshes its UDP mapping while waiting, and guests allow time for both approval and connection setup.
- Direct connection failures include attempted endpoints in local logs. Review logs for private addresses before sharing.
- The embedded USB agent exits with the desktop app. On macOS, startup also checks for orphaned agents from older builds.

## [0.1.0] - 2026-12-26

Initial public release of **OpenDevice** — a native, near-zero-latency mobile device hub and remote control application for iOS and Android across macOS, Windows, and Linux.

### Added
- **Native 60 fps GPU Desktop Hub (`farm-wall` / `farm-app`)**:
  - 3-column Rune GPU interface with searchable, filterable sidebar (`This Computer`, `Company Network`, `Remote`), frameless center viewport with zero-copy GPU edge cropping, and OS-aware right inspector (`Settings`, `Logs`, `Info`).
  - Zero-copy **VideoToolbox → Metal** hardware decode (H.264 & HEVC) on macOS and cross-platform **OpenH264** + **`rusty_h265`** → biplanar **NV12 GPU** decode on Windows and Linux.
  - Built-in **Host Readiness** onboarding checker (`farm agent --doctor` parity) and **Report a Problem** diagnostic exporter with pre-filled GitHub Issue launcher.
- **iOS & Android USB Capture (`device-farm-agent`)**:
  - Pure-Rust iOS USB CoreDevice transport (iOS 27+) with native 60 fps HEVC passthrough, RTP marker-bit immediate frame flush, Indigo HID gestures (Home flick, App Switcher drag-and-hold), automatic rotation detection, and legacy iOS 15–26 runner support.
  - Android `scrcpy-server` v3 framed H.264 streaming at 60 fps with `< 2 ms` binary touch, key, and UTF-8 text control channel, plus live USB hot-plug for both platforms.
- **Developer Actions**:
  - 1-click cropped PNG **Screenshots** (OS clipboard + Desktop save), client-side **Video Recording** with automatic lossless `.mp4` remux via `ffmpeg`, **Clipboard → Device Paste**, and drag-and-drop / file-picker **`.apk` & `.ipa` App Installation**.
- **Local & Company LAN Sharing (`farm-server`)**:
  - Single-binary `farm` experience with automatic port fallback (`8081–8099`), opt-in **`Share on LAN`** toggle, UDP LAN discovery with self-beacon deduplication, and concurrent multi-viewer control.
- **Zero-Server Global Sharing & Optional Self-Hosted Relay (`device-farm-p2p` / `farm-relay`)**:
  - Zero-server 9-digit one-time access codes (`482 917 305`) over on-demand BitTorrent Mainline DHT (BEP-44), Host-only UPnP IGD, RFC 5389 STUN, HMAC-authenticated UDP hole-punching, and Direct QUIC with isolated media & control streams.
  - Optional self-hosted zero-knowledge `farm-relay` (Docker Compose + Caddy automatic HTTPS + built-in UDP STUN responder) with `Ed25519` + `P-256` ECDH + `AES-256-GCM` E2EE and automatic Make-Before-Break Direct P2P upgrade / seamless fallback.
- **Packaging**:
  - Native release bundlers via `cargo xtask package-mac-app` (`.app` + `.zip`) and `cargo xtask package-win` (portable `.zip`).

### Security
- **Explicit Host Accept / Reject confirmation**: All incoming remote shares (Direct P2P and Custom Relay) pause in `pending_approval` and display peer origin, requested scope, and a derived 6-digit verification code (`XXX-XXX`) before any hole-punching, video streaming, or input forwarding starts.
- **Mutual TLS 1.3 (mTLS) over Direct P2P QUIC**: Both Host and Guest generate per-session ephemeral certificates and mutually pin SHA-256 fingerprints (`ServerCertVerifier` + mandatory `ClientCertVerifier`).
- **Time-bucketed Mainline DHT rendezvous**: Rotating 15-minute Ed25519 keys, per-code BEP-44 salts, and AES-256-GCM keys, initialized lazily only on explicit remote share/connect.
- **Strict WAN privilege isolation**: `InstallAppRequest` and privileged control frames are rejected from remote guests on both `farm-server` and `device-farm-agent`.
- **Localhost & LAN hardening**: Per-launch 256-bit `local_token` (`0600`), HTTP `Host` DNS-rebinding protection, WebSocket `Origin` validation, `Share on LAN` reset to off on every launch, HMAC-SHA256 authenticated UDP beacons when `FARM_AUTH_TOKEN` is set, loopback-only default `/ws/devices` and `/install` protections, `0700`/`0600` staged package validation, reverse-proxy header locking (`--trust-proxy-header`), and comprehensive secret/IP/UDID log redaction.
