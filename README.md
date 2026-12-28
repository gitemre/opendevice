# OpenDevice

**Control real iPhones and Androids on your computer at 60 fps — and share them on your Wi-Fi or anywhere in the world.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Desktop: macOS | Windows | Linux](https://img.shields.io/badge/Desktop-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey.svg)](#download)
[![Mobile: iOS | Android](https://img.shields.io/badge/Mobile-iOS%20%7C%20Android-brightgreen.svg)](#download)

![OpenDevice — Control and share real phones anywhere](docs/assets/opendevice-overview.svg)

---

## Download

<p>
  <a href="https://github.com/gitemre/opendevice/releases/latest/download/OpenDevice-macos-arm64.dmg"><img src="docs/assets/download-macos.svg" alt="Download for macOS (.dmg)" height="40"></a>&nbsp;
  <a href="https://github.com/gitemre/opendevice/releases/latest/download/OpenDevice-Setup-x64.exe"><img src="docs/assets/download-windows.svg" alt="Download for Windows (Setup.exe)" height="40"></a>&nbsp;
  <a href="https://github.com/gitemre/opendevice/releases/latest/download/OpenDevice-linux-x64.deb"><img src="docs/assets/download-linux.svg" alt="Download for Linux (.deb)" height="40"></a>
</p>

<sub>Portable archives (<code>.zip</code> / <code>.tar.gz</code>) &amp; SHA-256 checksums: <a href="https://github.com/gitemre/opendevice/releases/latest">GitHub Releases</a></sub>

Open **OpenDevice** and plug in your iPhone or Android over USB. Everything happens right inside the app — live 60 fps control, screenshots, `.mp4` recording, drag-and-drop `.apk`/`.ipa` install, live logs, 1-click **`Share on LAN`**, and **9-digit remote sharing**. No accounts, no setup wizards, no terminal required.

<details>
<summary><strong>Build from source, platform notes &amp; packaging</strong></summary>

### Run from source (Rust 1.99.1)

Install Rust with rustup. The repository pins the same toolchain as the Rune revision in Cargo.lock. If Cargo reports `no matching package named rune found`, check `rustc --version` inside the checkout and remove any older toolchain override.

```bash
git clone https://github.com/gitemre/opendevice.git && cd opendevice
cargo build --locked --release -p farm-app -p device-farm-agent
# Android only, using the same scrcpy-server version as the release bundles
curl -fLsS https://github.com/Genymobile/scrcpy/releases/download/v3.3.1/scrcpy-server-v3.3.1 \
  -o target/release/scrcpy-server.jar
# Verify the Android download on macOS
echo "a0f70b20aa4998fbf658c94118cd6c8dab6abbb0647a3bdab344d70bc1ebcbb8  target/release/scrcpy-server.jar" | shasum -a 256 -c -
./target/release/farm
```

### USB prerequisites
- **Android:** Enable USB debugging and authorize the computer. Source builds need **scrcpy-server 3.3.1** beside `device-farm-agent` as `scrcpy-server.jar` (see above), or set `SCRCPY_SERVER` to the file path. Also install `adb` (`brew install --cask android-platform-tools` on macOS, `winget install Google.PlatformTools` on Windows, `sudo apt install android-tools-adb scrcpy` on Linux).
- **iOS (27+):** Built-in `usbmuxd` on macOS / **Apple Devices** on Windows / `usbmuxd` on Linux — unlock phone, tap **Trust**, enable **Developer Mode**. *(iOS 15–26: `cargo xtask ios-setup`.)*
  - Open the iPhone screen in OpenDevice and keep it unlocked while **Preparing iPhone…** is visible. OpenDevice automatically sets up the Developer Disk Image (DDI) if the display service is missing. No Xcode or pymobiledevice3 installation is needed for this flow.
  - The first setup downloads about 20 MB from [DeveloperDiskImage on GitHub](https://github.com/doronz88/DeveloperDiskImage/tree/d35005adb77a9912fcacda65873cd7f08fb72f7f/PersonalizedImages/Xcode_iOS_DDI_Cryptex). Each installation needs internet access to Apple for device-specific signing. [How setup, image replacement and privacy work](docs/ios-ddi.md).
  - If iOS blocks capture with error **9022**, follow the reason shown on screen. End the phone or VoIP call, or stop the app using the camera or microphone. Capture retries every 5 seconds.
- **Package release bundles:** `cargo xtask package-mac-app` (macOS) · `cargo xtask package-win` (Windows).

</details>

---

## Highlights

- **Native 60 fps GPU hub** — Rust desktop UI with zero-copy Metal decode on macOS and D3D12/Vulkan NV12 decode on Windows & Linux.
- **Real iOS & Android over USB** — live hot-plug, native iOS HEVC passthrough & HID gestures, framed `scrcpy-server` streaming on Android.
- **1-Click Office Sharing** — flip **`Share on LAN`** so teammates on your Wi-Fi test on your desk phones simultaneously; resets to off on every restart.
- **Zero-Server Global Sharing** — send a 9-digit one-time code, verify and click **Accept**, and collaborate over direct **mTLS QUIC** without sharing your desktop.
- **Built-In Dev Tools** — 1-click PNG screenshots, `.mp4` recording, drag-and-drop `.apk`/`.ipa` installs, clipboard paste, Android dev toggles, and live `logcat` / `syslog`.
- **Private & Self-Hostable** — localhost-only by default, zero accounts, plus an optional Docker [relay](docs/remote-sharing.md) for UDP-blocked corporate firewalls.

---

## Architecture

![OpenDevice Deployment and Network Topology](docs/assets/opendevice-architecture.svg)

Full Direct P2P protocol walkthrough and self-hosted `farm-relay` Docker setup: [docs/remote-sharing.md](docs/remote-sharing.md).

Run `cargo p2p-lab` for a [single-computer P2P test](docs/remote-sharing.md#4-single-computer-p2p-lab) with simulated UDP paths. Use `cargo p2p-check` separately to check live STUN and DHT access.

<details>
<summary><strong>Workspace crates &amp; environment variables</strong></summary>

### Workspace Crates

| Crate | Role |
| --- | --- |
| [`farm-app`](crates/farm-app) | Unified `farm` binary (`farm`, `farm server`, `farm wall`, `farm relay`, `farm agent`) |
| [`farm-wall`](crates/farm-wall) | Native Rune GPU UI, decoders, screenshots, recordings, Host approval modal |
| [`device-farm-agent`](crates/device-farm-agent) | Cross-platform iOS & Android USB hot-plug capture/input agent |
| [`farm-server`](crates/farm-server) | Local/LAN hub, GOP cache, staged installs, LAN beacon, WAN bridge |
| [`device-farm-p2p`](crates/device-farm-p2p) | Mainline DHT rendezvous, STUN, Host-only UPnP, HMAC hole-punch, mTLS QUIC |
| [`farm-relay`](crates/farm-relay) | Optional self-hosted zero-knowledge WebSocket relay + built-in STUN |
| [`device-farm-security`](crates/device-farm-security) | Ed25519 identity, 9-digit/16-char codes, P-256 ECDH, HKDF, AES-256-GCM |
| [`device-farm-protocol`](crates/device-farm-protocol) | Binary wire frames, OS-filtered dev settings, Apple model lookup |
| [`farm-cli`](crates/farm-cli) | Headless remote client for scripted testing |

### Key Environment Variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `FARM_AUTH_TOKEN` | *(unset)* | Shared Bearer secret + HMAC-SHA256 LAN beacon authentication |
| `FARM_SHARE_LAN` | `0` | Start with `Share on LAN` enabled |
| `LDF_P2P` / `LDF_UPNP` | `1` / `1` | Disable Direct P2P QUIC (`0`) or Host-side UPnP port mapping (`0`) |
| `LDF_P2P_STUN_ONLY` | `0` | Set to `1` on both peers for diagnostics to advertise only the STUN mapping and skip LAN candidates and UPnP |
| `LDF_ENROLLMENT_TOKEN` | *(required)* | Enrollment secret for self-hosted `farm-relay` |
| `LDF_TRUST_PROXY` / `LDF_TRUST_PROXY_HEADER` | `0` / `x-real-ip` | Reverse-proxy client IP handling for `farm-relay` |
| `SCRCPY_SERVER` / `SCRCPY_SERVER_SHA256` | auto | Custom `scrcpy-server.jar` path and optional SHA-256 integrity pin |

</details>

---

## Security & Privacy

- **Private by default** — USB devices stay bound to `127.0.0.1` with a per-launch 256-bit local token (`0600`), DNS rebinding & WebSocket origin guards, and `Share on LAN` off on every restart.
- **Phone-only with explicit consent** — every remote connection requires a **Host Accept / Reject** confirmation with a 6-digit verification code (`XXX-XXX`), never exposes your computer screen, and blocks remote app installs (`InstallApp`).
- **End-to-end encrypted WAN** — direct **mTLS 1.3 QUIC** by default (or zero-knowledge **AES-256-GCM** over an optional self-hosted relay), with lazy on-demand DHT and automatic log/PII redaction in bug reports.

Threat model, hardening checklist, and vulnerability reporting: [SECURITY.md](SECURITY.md).

---

## License

[MIT](LICENSE) · [Contributing](CONTRIBUTING.md) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md)
