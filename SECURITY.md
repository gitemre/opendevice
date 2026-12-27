# Security Policy

## Security Model at a Glance

OpenDevice operates across four network boundaries with explicit, defense-in-depth protections:

| Mode | Default | Encryption | Authentication & Consent | Privilege Boundaries |
| --- | --- | --- | --- | --- |
| **Local USB (`farm`)** | Enabled (`127.0.0.1`) | Loopback only | Per-launch 256-bit `local_token` (`0600`) | `Host` DNS-rebinding check, WebSocket `Origin` block, `/ws/devices` rejects all browser origins |
| **Company LAN (`Share on LAN`)** | **Off** on every launch | Plaintext LAN (or VPN); optional `FARM_AUTH_TOKEN` | Opt-in toggle; HMAC-SHA256 verified UDP beacons when `FARM_AUTH_TOKEN` is set | Non-loopback `/ws/devices` and `/install` blocked unless `FARM_AUTH_TOKEN` or explicit opt-in is set |
| **Zero-Server Direct P2P** | On-demand only | AES-256-GCM DHT rendezvous + **mTLS 1.3 QUIC** | 15-min time-bucketed keys/salts + **Host Accept/Reject** + 6-digit verification code | Strict WAN frame allowlist (drops `InstallAppRequest`, `Acquire`, `Release`, `Register`) |
| **Self-Hosted Custom Relay** | Optional | **Ed25519 + P-256 ECDH + AES-256-GCM** (+ mTLS QUIC upgrade) | Enrollment token + multi-layer rate limits + **Host Accept/Reject** | Zero-knowledge relay (opaque ciphertext only); same strict WAN frame allowlist |

---

## Security Architecture Details

### 1. Zero-Server Direct P2P Mode (Mainline DHT + mTLS QUIC)
- **No unsolicited background P2P traffic**: OpenDevice never joins the BitTorrent Mainline DHT at startup. The local DHT node initializes lazily only when a user explicitly starts or joins a remote share.
- **Time-bucketed encrypted rendezvous**: 9-digit one-time codes (`482 917 305`, valid up to 5 minutes) derive rotating Ed25519 signing keys, per-code BEP-44 salts, and AES-256-GCM encryption keys tied to 15-minute UTC windows — preventing static DHT salt filtering and permanent precomputed rainbow tables.
- **Mandatory Host Accept / Reject confirmation**: Because a 9-digit code has ~30 bits of entropy (`10^9` combinations), OpenDevice always pauses incoming connections in `pending_approval`, presenting the guest's origin hint, requested scope (`Control` / `View Only`), and a derived 6-digit verification code (`XXX-XXX`) bound to both peers' keys. No hole-punching, video streaming, or input forwarding starts until the Host clicks **Accept Connection**.
- **Mutual TLS 1.3 (mTLS) over QUIC**: Both Host and Guest generate fresh ephemeral TLS 1.3 certificates per session and mutually pin each other's SHA-256 fingerprints (`ServerCertVerifier` + mandatory `ClientCertVerifier`), defeating MITM attacks and unsolicited UDP/QUIC connections.
- **Host-only UPnP IGD**: Automatic UDP port mapping runs only on the Host side with a 5-minute lease, is released automatically on disconnect/drop, and can be disabled entirely with `LDF_UPNP=0`.
- **Strict WAN frame allowlist**: Remote guests can never inject privileged host-local control messages (`InstallAppRequest`, `Acquire`, `Release`, `Register`). This allowlist is enforced independently in both `farm-server` and `device-farm-agent`.

### 2. Self-Hosted WAN Relay Mode (`farm-relay` + `device-farm-agent` + `farm-wall`/`farm-cli`)
- All video, logs, telemetry, and device input are end-to-end encrypted with **AES-256-GCM** using ephemeral **P-256 ECDH** session keys bound to the device's **Ed25519** identity key and a single-use pairing code (9-digit short code for interactive Host-approved shares, or 16-character 80-bit codes via `device-farm-agent admin`).
- `farm-relay` forwards opaque ciphertext only and enforces per-IP, per-device (including a dedicated short-code bucket), and global claim rate limits.
- Device private keys are stored in the OS secret store (macOS Keychain, Windows Credential Manager, Linux Secret Service) with a `0600` file keystore fallback.
- When deployed behind a reverse proxy (Caddy, nginx, Cloudflare), enable `--trust-proxy` (`LDF_TRUST_PROXY=1`) and choose `--trust-proxy-header` (`x-real-ip` default, `cf-connecting-ip`, or `x-forwarded-for`). Proxy headers are only honored when the direct TCP peer is a loopback or private proxy IP; default `x-real-ip` mode ignores spoofed `CF-Connecting-IP` headers.

### 3. Local & LAN Mode (`farm` all-in-one / `farm-server` + `device-farm-agent` + `farm-wall`)
- **Safe defaults**: Standalone `farm server` binds to `127.0.0.1:8080` by default. All-in-one `farm` starts with `Share on LAN` **off** on every launch (never persisted across restarts unless `FARM_SHARE_LAN=1` is explicitly set).
- **DNS rebinding & CSWSH defense**: `farm-server` validates HTTP `Host` headers (rejecting external domains), enforces WebSocket `Origin` checks (rejecting cross-origin pages and all browser origins on `/ws/devices`), and generates a per-launch 256-bit `local_token` stored in a `0600` per-port session file so same-machine browser tabs cannot access the loopback API.
- **Authenticated team LANs**: Setting `FARM_AUTH_TOKEN` enforces constant-time Bearer authentication across all REST/WS endpoints and stamps an HMAC-SHA256 `auth_tag` onto UDP discovery beacons. `farm-wall` verifies this tag before sending `FARM_AUTH_TOKEN` to any discovered LAN server.
- **Hardened app installation & remote agents**: Non-loopback LAN peers cannot register agents on `/ws/devices` or upload packages to `/api/devices/{id}/install` unless `FARM_AUTH_TOKEN` is configured or explicitly opted in via `FARM_ALLOW_REMOTE_AGENTS=1` / `FARM_ALLOW_LAN_INSTALL=1`. Staged `.apk`/`.ipa` files are written with `0700`/`0600` permissions inside a dedicated staging directory, capped at 512 MiB and 2 concurrent installs, cleaned up via RAII guards, and canonicalized + path-verified by `device-farm-agent` before execution.
- **Diagnostic privacy & CLI hygiene**: Diagnostic exports automatically redact home directories, Bearer/admin/query/enrollment tokens, pairing codes, P2P candidate lists, non-loopback IPv4 addresses, and Apple UDIDs. Prefer `LDF_ADMIN_TOKEN` in the environment instead of passing `--token` on the command line.

---

## Hardening Checklist for Shared Team Deployments

1. Set a high-entropy `FARM_AUTH_TOKEN` (`openssl rand -hex 24`) across all LAN hosts and viewers.
2. Pin `SCRCPY_SERVER_SHA256` on managed Android lab hosts.
3. Set `LDF_UPNP=0` on corporate networks where router UPnP mapping is undesired.
4. Keep `farm-relay` bound to `127.0.0.1:8080` behind TLS termination (Caddy/nginx) with `LDF_TRUST_PROXY=1` and `LDF_TRUST_PROXY_HEADER=x-real-ip` (stripping `CF-Connecting-IP` at the proxy as in `deploy/relay/Caddyfile`).
5. Use `LDF_ADMIN_TOKEN` instead of `--token` when automating `device-farm-agent admin`.

---

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

---

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report security issues privately via **GitHub Security Advisories** (`Security` → `Report a vulnerability` on this repository), including:

- Affected component(s) and version
- Clear description and impact assessment
- Minimal reproduction steps or proof-of-concept
- Suggested remediation (if any)

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.
