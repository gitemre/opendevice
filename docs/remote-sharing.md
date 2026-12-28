# Global Remote Device Sharing (E2EE & Direct P2P)

OpenDevice lets you share any USB-connected iPhone or Android phone with a teammate anywhere in the world using an **AnyDesk-style 9-digit one-time code** (`482 917 305`) backed by **end-to-end encryption** and **explicit host approval**.

OpenDevice supports two remote-sharing transports under the exact same workflow:

1. **Zero-Server Direct P2P (Default)** — requires no account, no central server, and zero setup.
2. **Self-Hosted Custom Relay Server (Optional)** — for strict corporate firewalls or symmetric NAT / CGNAT environments where direct UDP hole-punching is blocked.

---

## 1. Zero-Server Direct P2P (Default)

When you click **Share → Generate 9-Digit Code** without expanding *Custom Relay Server*, OpenDevice establishes a direct encrypted peer-to-peer connection using BitTorrent Mainline DHT (BEP-44) only for initial encrypted rendezvous.

```mermaid
sequenceDiagram
    participant Host as Host (farm-server + wall)
    participant DHT as Mainline DHT (BEP-44)
    participant Guest as Guest (farm-wall)

    Note over Host: Generate 9-digit code + ephemeral mTLS cert + UDP candidates
    Host->>DHT: Publish AES-256-GCM HostOffer (15-min rotating key & salt)
    Guest->>DHT: Fetch & decrypt HostOffer using 9-digit code
    Note over Guest: Generate ephemeral mTLS cert + UDP candidates
    Guest->>DHT: Publish AES-256-GCM GuestAnswer (includes Guest cert fingerprint)
    Host->>DHT: Poll & decrypt GuestAnswer
    Note over Host,Guest: During approval and connection setup, the host sends encrypted heartbeats through the DHT
    Note over Host: Display "Incoming Connection Request" + 6-digit verification code (XXX-XXX)
    Host-->>Host: Host clicks "Accept Connection" (or "Reject")
    alt Approved and reachable
        Host<<->>Guest: HMAC-SHA256 authenticated UDP hole-punching
        Host<<->>Guest: Mutual TLS 1.3 (mTLS) Direct QUIC (media uni-stream + control bi-stream)
    else Declined, cancelled, expired or connection failed
        Host->>DHT: Publish encrypted reason for this attempt
        Guest->>DHT: Read the reason and stop connecting
    end
```

### How It Protects You
- **Lazy, on-demand DHT**: OpenDevice does **not** join the Mainline DHT at startup. The local DHT node starts only when you explicitly generate a code or connect to a remote code.
- **Time-bucketed encrypted rendezvous**: Ed25519 signing keys, per-code BEP-44 salts, and AES-256-GCM keys rotate every 15 minutes (UTC), eliminating static DHT tag filtering and precomputed rainbow tables. Intermediate DHT nodes only ever see `< 380 B` of opaque ciphertext.
- **Explicit Host Accept / Reject**: Because a 9-digit code is easy to type (`~30 bits` of entropy), the Host must **always** click **Accept Connection** in the pop-up confirmation card (showing the guest's IP hint, requested scope, and a derived 6-digit verification code `XXX-XXX`) before UDP hole-punching or streaming begins.
- **Mutual TLS 1.3 (mTLS) over QUIC**: Both Host and Guest pin each other's ephemeral per-session TLS certificate SHA-256 fingerprints. Neither a network MITM nor a third party probing an open UDP port can establish a session.
- **Host-only UPnP**: Automatic UPnP IGD UDP port forwarding runs only on the Host side (5-minute lease, automatically released on disconnect/drop) so Guests behind symmetric NAT can still connect directly. Disable with `LDF_UPNP=0`.

### Host Steps (Direct P2P)
1. Plug your iPhone or Android device into your computer and launch `farm`.
2. Select the device and click **Share** (globe icon) in the top bar.
3. Choose **Control** or **View Only** and click **Generate 9-Digit Code**.
4. Send the 9-digit code (e.g. `482 917 305`, valid 5 minutes) to your colleague.
5. When your colleague connects, confirm the **Incoming Connection Request** dialog and click **Accept Connection**.
6. You retain full local control of the device and can click **Disconnect Guest** at any time.

### Guest Steps (Direct P2P)
1. Launch `farm` on any macOS, Windows, or Linux computer.
2. Click **`+` (Connect Remote)** in the left sidebar.
3. Enter the **9-digit code** and press **Enter** / **Connect**.
4. Wait a moment for the Host to click **Accept Connection** — the phone appears under **Remote** streaming directly over **Direct P2P (QUIC)**.

### If Accept is followed by a UDP timeout

A request can reach the host through the DHT even when the two networks cannot establish a direct UDP path. **Connecting…** means the host accepted the request and is setting up the connection. The host allows 12 seconds for UDP hole-punching. QUIC setup can take additional time.

While connecting, the guest also watches the DHT for a terminal notice. The host publishes an encrypted reason if it declines or cancels a request, lets approval expire, or fails to connect. Both session nonces identify the attempt. The notice contains no addresses or raw error text. The guest stops connecting on the first valid notice and stops watching once connected.

### If the host loses connectivity

Update both computers to enable heartbeat monitoring. Once the host receives a request, it publishes a small encrypted counter every four seconds during approval and direct connection setup. The guest allows 18 seconds for the first heartbeat after publishing its answer. Code lookup and answer publication take additional time. After the first heartbeat, the guest stops waiting when 14 seconds pass without a newer counter. Cached copies of the same counter do not extend this deadline.

The guest reports **Lost contact with the host**. A DHT outage on either network can also cause this message. The normal 60-second approval window still applies while heartbeats arrive. Hosts that predate heartbeat support keep the previous guest timeout of up to 87 seconds. Once QUIC connects, both peers stop using DHT heartbeats and QUIC handles disconnects.

1. If permitted, test with VPN or Cloudflare WARP paused, or try another network. Generate a **new code** after changing networks so both sides advertise fresh addresses.
2. If the timeout persists, set up **Custom Relay Server** and use that relay on both computers. A direct-only code has no relay fallback. UPnP is optional.
3. Check `opendevice.log` on both computers (macOS: `~/Library/Logs/OpenDevice/`). Look for `UDP hole-punching timed out` and `Direct P2P UDP negotiation failed`. The local logs include IP addresses and ports, packet counts and the last send error. Redact addresses before sharing logs publicly.

---

## 2. Self-Hosted Custom Relay Server (Strict Firewalls / CGNAT)

When either network blocks direct UDP, run your own lightweight, zero-knowledge `farm-relay` server.

### How Relay Mode Works
1. **Zero-Knowledge E2EE Tunnel**: Host and Guest connect outbound over `wss://` (TCP 443) and run an **Ed25519 + P-256 ECDH** handshake bound to the one-time code, deriving **AES-256-GCM** session keys. `farm-relay` forwards opaque ciphertext only and cannot read video or inject input.
2. **Host Approval Before Streaming**: Just like Direct P2P, the Host sees the **Incoming Connection Request** modal with a 6-digit verification code and must click **Accept Connection** before any video or input flows.
3. **Automatic Make-Before-Break Direct P2P Upgrade**: Once active, Host and Guest exchange UDP candidates and ephemeral mTLS certificate fingerprints *inside* the encrypted relay channel and silently upgrade to **Direct QUIC** if UDP succeeds — falling back seamlessly to the open E2EE WebSocket if UDP is blocked or drops mid-session.

### Option A — Docker Compose + Automatic HTTPS (Caddy)

On any Linux VPS with a DNS `A`/`AAAA` record pointing to the server:

```bash
cd deploy/relay
cp .env.example .env
# Set RELAY_DOMAIN and a random LDF_ENROLLMENT_TOKEN (openssl rand -hex 24)
docker compose up -d --build
```

The included [Caddyfile](../deploy/relay/Caddyfile) automatically provisions TLS certificates, sets `X-Real-IP`, and strips any client-supplied `CF-Connecting-IP` header so per-IP rate limits cannot be spoofed. [docker-compose.yml](../deploy/relay/docker-compose.yml) also enables `LDF_STUN_BIND=0.0.0.0:3478` so your relay doubles as your private STUN responder.

### Option B — Single Binary

```bash
cargo build --release -p farm-app
LDF_ENROLLMENT_TOKEN="$(openssl rand -hex 24)" \
  ./target/release/farm relay \
    --bind 127.0.0.1:8080 \
    --trust-proxy \
    --trust-proxy-header x-real-ip \
    --stun-bind 0.0.0.0:3478
```

Place TCP `127.0.0.1:8080` behind Caddy, nginx, HAProxy, or Cloudflare Tunnel:
- Default `--trust-proxy-header x-real-ip` reads `X-Real-IP` (falling back to rightmost `X-Forwarded-For`) and ignores `CF-Connecting-IP`.
- If running strictly behind Cloudflare Proxy/Tunnel with origin IP lockdown, pass `--trust-proxy-header cf-connecting-ip`.
- Proxy headers are honored **only** when the direct TCP peer is a loopback or RFC1918/ULA/link-local proxy address.

### Using Your Custom Relay in OpenDevice
- **Host**: click **Share** → expand **`▸ Custom Relay Server`** → enter your `wss://relay.example.com` URL and **Enrollment Token** → click **Generate 9-Digit Code**.
- **Guest**: click **`+` (Connect Remote)** → expand **`▸ Custom Relay Server`** (URL is remembered after first use) → enter the 9-digit code → click **Connect**.

---

## 3. Tuning & Environment Variables

| Variable | Effect |
| --- | --- |
| `LDF_P2P=0` | Disable Direct P2P QUIC upgrade and stay strictly on the E2EE WebSocket relay |
| `LDF_UPNP=0` | Disable automatic Host-side UPnP IGD UDP port forwarding in zero-server Direct P2P mode |
| `LDF_P2P_STUN_ONLY=1` | Advertise only the STUN address, skipping UPnP and LAN addresses. Use on both peers for diagnostics. Discovery can fail if STUN is unreachable. |
| `LDF_STUN_SERVERS=host:3478,...` | Override the STUN server list (set empty to skip STUN and probe LAN candidates only) |
| `LDF_STUN_BIND=0.0.0.0:3478` | Enable `farm-relay`'s built-in stateless RFC 5389 UDP STUN responder |
| `LDF_DHT_BOOTSTRAP=host:port,...` | Point zero-server P2P at a private/isolated DHT bootstrap node instead of public Mainline DHT |
| `LDF_TRUST_PROXY=1` | Trust reverse-proxy client IP headers from private/loopback proxy peers on `farm-relay` |
| `LDF_TRUST_PROXY_HEADER=x-real-ip` | Header mode when `LDF_TRUST_PROXY=1`: `x-real-ip` (default), `cf-connecting-ip`, or `x-forwarded-for` |

## 4. Single-computer P2P lab

From a source checkout with the desktop build prerequisites installed, run `cargo p2p-lab`. This starts a private four-node DHT, local STUN responder, two simulated UDP mappings and a temporary local relay for the relay cases. All test traffic stays on this computer. It uses no phone, public DHT, UPnP or VPS. The test processes exit automatically.

The real `farm-server` host and `farm-wall` guest pair using a fresh code. Each scenario runs in its own process. A synthetic device feeds the server a recorded H.264 sample. The guest decodes it and sends a tap back to the device command channel. The simulator advertises only its mapped ports to prevent a direct LAN shortcut.

| Profile | What must happen |
| --- | --- |
| `direct` | Both peers send UDP traffic before the simulated filters open. QUIC carries video and input. |
| `late-accept` | The host refreshes its mapping and accepts after 15 seconds. |
| `loss` | QUIC succeeds with 35 ms of added delay per direction and the first eligible punch and QUIC datagrams dropped. |
| `remapped` | The guest sends from a different port than STUN reported. A permissive host replies to the observed port. |
| `stun-down` | Discovery fails without advertising a local address in STUN-only mode. |
| `view` | The guest decodes video and drops the tap. |
| `reject`, `cancel` | The guest receives the corresponding reason and stops connecting before QUIC starts. |
| `blocked` | DHT and STUN work, peer UDP is blocked and the host reports a timeout after 12 seconds. The guest must receive the host's timeout notice within eight more seconds in the lab. |
| `approval-expired` (optional) | The host waits the full 60 seconds without approving. The guest receives the expiry notice. |
| `offline-before-request` | The host exits after publishing the code. The guest reads the cached offer and detects the missing first heartbeat. |
| `offline-pending`, `offline-connecting` | A separate host process exits without a terminal notice during approval or UDP negotiation. The guest must report lost contact within 20 seconds of host exit. |
| `disconnect` | Blocking UDP after a successful stream ends the direct-only session. |
| `relay-blocked` | The encrypted relay carries video and input when peer UDP is blocked from the outset. |
| `relay-fallback` | After a successful direct upgrade, losing UDP returns both peers to the encrypted relay and video and input work again. |

The command prints successful scenarios and writes `target/p2p-lab.json`. Compare `passed` with `expected`. A failed check also makes the command exit unsuccessfully. Timings use milliseconds except for `tap_us` (microseconds). In the blocked scenario, `udp_timeout_ms` and `guest_end_ms` start at Accept. `guest_notice_ms` measures the delay from observing the host error to receiving the guest's end event. The UDP drop count includes packets filtered while waiting for approval. To include the full approval expiry test, run `OD_LAB_WAIT_GUEST=1 cargo p2p-lab` on macOS or Linux.

For the three offline cases, `offline_to_end_ms` measures the delay from host exit to the guest error. If the host already exited before the guest started, this measurement starts with the guest request and includes discovery. `request_to_end_ms` always includes the whole guest request.

### Check the current internet connection

Run `cargo p2p-check` separately. This contacts the configured STUN servers and joins the configured DHT, using public services by default. It prints timings and compares observed mappings without printing IP addresses, publishing a pairing offer or requesting a router port mapping. It exits unsuccessfully if DHT bootstrap fails or no STUN server replies.

A successful discovery check does not guarantee a working path across two networks. The local lab models selected packet and port behaviors. It cannot reproduce a specific carrier, WARP policy or router. For a real WAN check, pair two computers on independent connections, such as home broadband and a mobile hotspot.
