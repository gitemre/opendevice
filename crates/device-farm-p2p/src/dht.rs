//! Zero-server P2P rendezvous over BitTorrent Mainline DHT (BEP-44).
//!
//! Every OpenDevice installation can participate as a Mainline DHT node on
//! demand (never started automatically in the background) — no central
//! OpenDevice server is required to exchange 9-digit access codes:
//!
//! 1. Both Host and Guest derive a time-bucketed (15-minute UTC window)
//!    ephemeral Ed25519 signing key, per-code BEP-44 salt, and AES-256-GCM key
//!    from the canonical 9-digit access code — defeating static DHT salt
//!    filtering and precomputed permanent rainbow tables.
//! 2. Host publishes an encrypted [`HostOffer`] (UDP candidates + QUIC TLS 1.3
//!    cert SHA-256 fingerprint + scope + expiry).
//! 3. Guest fetches and decrypts [`HostOffer`], then publishes an encrypted
//!    [`GuestAnswer`] (matching `host_nonce` + Guest UDP candidates + Guest
//!    QUIC TLS 1.3 client cert SHA-256 fingerprint).
//! 4. Both sides display a derived 6-digit verification code (`XXX-XXX`), the
//!    Host explicitly accepts or rejects the incoming connection, and once
//!    approved both sides run authenticated UDP hole-punching and establish a
//!    mutually certificate-pinned (mTLS) QUIC [`crate::P2pLink`].
//!
//! Intermediate DHT nodes only ever see opaque AES-256-GCM ciphertexts (< 380 B)
//! and never learn IP addresses, device names, or screen contents.

use std::{
    net::Ipv4Addr,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use futures_util::StreamExt;
use mainline::{Dht, MutableItem, SigningKey, async_dht::AsyncDht};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Sentinel relay URL denoting zero-server Direct P2P discovery via Mainline DHT.
pub const SERVERLESS_P2P_URL: &str = "p2p://dht";

/// Rotate DHT Ed25519 keys, AEAD keys, and BEP-44 salts every 15 minutes so a
/// permanent rainbow table over the 9-digit space cannot be precomputed.
const TIME_BUCKET_SECS: u64 = 900;
/// Tolerate up to 60 seconds of forward clock skew near a bucket boundary.
const BUCKET_NEXT_SKEW_SECS: u64 = 60;
const ROLE_HOST: &[u8] = b"h";
const ROLE_GUEST: &[u8] = b"g";
/// BEP-44 maximum item payload size is 1000 bytes; stay comfortably below it.
const MAX_BEP44_BYTES: usize = 950;
const DHT_OP_TIMEOUT: Duration = Duration::from_secs(12);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(4);
// The first heartbeat also requires the host to discover the guest's answer.
const FIRST_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(18);
const HOST_SILENCE_TIMEOUT: Duration = Duration::from_secs(14);
const NONCE_LEN: usize = 12;

/// Returns `true` when `url` selects zero-server Direct P2P mode (empty,
/// `"p2p://dht"`, `"p2p"`, or `"dht"`).
pub fn is_serverless_p2p_url(url: &str) -> bool {
    let trimmed = url.trim().to_ascii_lowercase();
    trimmed.is_empty()
        || trimmed == SERVERLESS_P2P_URL
        || trimmed == "p2p"
        || trimmed == "dht"
        || trimmed.starts_with("p2p://")
}

/// Encrypted rendezvous offer published by the Host.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostOffer {
    /// Protocol version (`1`).
    pub v: u8,
    /// Fresh 16-hex-char random host session nonce (binds the Guest answer).
    pub n: String,
    /// Host UDP `ip:port` candidates (UPnP external, STUN reflexive, LAN).
    pub c: Vec<String>,
    /// 64-hex-char SHA-256 fingerprint of the Host's ephemeral QUIC TLS cert.
    pub fp: String,
    /// Permission scope (`"control"` or `"view"`).
    pub s: String,
    /// Human-readable device display name (truncated to stay compact).
    pub d: String,
    /// Unix epoch expiry timestamp in milliseconds.
    pub exp: u64,
    /// Older hosts never publish heartbeats. Preserve their approval window.
    #[serde(default, rename = "hb")]
    pub heartbeats: bool,
    /// UTC 15-minute time bucket under which this offer was published.
    #[serde(default)]
    pub tb: u64,
}

/// Encrypted rendezvous answer published by the Guest.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuestAnswer {
    /// Protocol version (`1`).
    pub v: u8,
    /// Echoed `HostOffer::n` so stale answers for reused codes are ignored.
    pub hn: String,
    /// Fresh 16-hex-char random guest nonce.
    pub gn: String,
    /// Guest UDP `ip:port` candidates (STUN reflexive, LAN).
    pub c: Vec<String>,
    /// 64-hex-char SHA-256 fingerprint of the Guest's ephemeral QUIC mTLS cert.
    pub fp: String,
    /// Unix epoch expiry timestamp in milliseconds.
    pub exp: u64,
    /// UTC 15-minute time bucket matching [`HostOffer::tb`].
    #[serde(default)]
    pub tb: u64,
}

/// Handle to a running local Mainline DHT node.
#[derive(Clone)]
pub struct DhtNode {
    inner: AsyncDht,
}

static GLOBAL_DHT: OnceLock<Result<DhtNode, String>> = OnceLock::new();

/// Terminal pre-connection outcomes only. Never publish raw error text or IPs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostNotice {
    Declined,
    Cancelled,
    ApprovalExpired,
    UdpTimeout,
    ConnectionFailed,
}

/// Per-attempt records bound to both nonces. Keep terminal notices separate
/// from heartbeats so an in-flight heartbeat can never overwrite a failure.
#[derive(Clone)]
pub struct NoticeChannel {
    inner: AsyncDht,
    code: String,
    bucket: u64,
    salt: [u8; 8],
    heartbeat_salt: [u8; 8],
}

impl NoticeChannel {
    /// Start a lookup to cache the closest nodes' write tokens during approval.
    /// Mainline starts the query synchronously, even if we drop the reader.
    pub fn prepare_publish(&self) {
        drop(self.lookup(&self.salt, None));
    }

    fn lookup(
        &self,
        salt: &[u8],
        after: Option<i64>,
    ) -> impl futures_util::Stream<Item = MutableItem> + Unpin {
        let key = signing_key_for_code(&self.code, self.bucket).verifying_key();
        self.inner.get_mutable(key.as_bytes(), Some(salt), after)
    }

    async fn publish(&self, reason: HostNotice) -> Result<(), String> {
        let plaintext = serde_json::to_vec(&reason).map_err(|e| e.to_string())?;
        self.put(&self.salt, now_unix_secs(), &plaintext).await
    }

    async fn put(&self, salt: &[u8], seq: i64, plaintext: &[u8]) -> Result<(), String> {
        let sealed = seal_for_code(&self.code, self.bucket, salt, plaintext)?;
        let item = MutableItem::new(
            signing_key_for_code(&self.code, self.bucket),
            &sealed,
            seq,
            Some(salt),
        );
        tokio::time::timeout(DHT_OP_TIMEOUT, self.inner.put_mutable(item, None))
            .await
            .map_err(|_| "DHT notice publish timed out".to_string())?
            .map_err(|e| format!("DHT notice publish failed: {e}"))?;
        Ok(())
    }

    /// Poll only while reviewing the request and negotiating the direct path.
    pub async fn send_heartbeats(self) -> ! {
        let mut seq = 0i64;
        let mut timer = tokio::time::interval(HEARTBEAT_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            seq += 1;
            if let Err(error) = self
                .put(&self.heartbeat_salt, seq, &seq.to_be_bytes())
                .await
            {
                tracing::debug!(%error, "P2P heartbeat publish failed");
            }
        }
    }

    /// A cached value may be returned by many replicas long after the host
    /// disappears. Only a strictly newer authenticated counter extends the
    /// deadline. The local monotonic clock works even with skewed host time.
    pub async fn wait_for_silence(&self) {
        use tokio::time::{Instant, timeout_at};
        let mut deadline = Instant::now() + FIRST_HEARTBEAT_TIMEOUT;
        let mut last = 0i64;
        loop {
            let next = Instant::now() + Duration::from_secs(2);
            let mut items = self.lookup(&self.heartbeat_salt, Some(last));
            loop {
                let item = match timeout_at(deadline, items.next()).await {
                    Ok(Some(item)) => item,
                    Ok(None) => break,
                    Err(_) => return,
                };
                if item.seq() > last
                    && let Ok(bytes) =
                        open_for_code(&self.code, self.bucket, &self.heartbeat_salt, item.value())
                    && bytes == item.seq().to_be_bytes()
                {
                    last = item.seq();
                    deadline = Instant::now() + HOST_SILENCE_TIMEOUT;
                }
            }
            tokio::time::sleep_until(next.min(deadline)).await;
            if Instant::now() >= deadline {
                return;
            }
        }
    }

    /// Do not hold up the host UI or let clearing the share cancel the write.
    pub fn notify(self, reason: HostNotice) {
        tokio::spawn(async move {
            if let Err(error) = self.publish(reason).await {
                tracing::warn!(?reason, %error, "could not notify P2P guest");
            }
        });
    }

    /// Race against the guest's normal handshake deadline. No result on a
    /// lookup is normal while waiting for approval or talking to an old host.
    pub async fn wait(&self) -> HostNotice {
        loop {
            let next = tokio::time::Instant::now() + Duration::from_secs(1);
            let mut items = self.lookup(&self.salt, None);
            // Only one terminal outcome exists per attempt. Take the first
            // valid reply without waiting for slow DHT nodes to finish.
            while let Some(item) = items.next().await {
                if let Ok(bytes) = open_for_code(&self.code, self.bucket, &self.salt, item.value())
                    && let Ok(reason) = serde_json::from_slice(&bytes)
                {
                    tracing::info!(?reason, "host ended P2P setup");
                    return reason;
                }
            }
            tokio::time::sleep_until(next).await;
        }
    }
}

impl DhtNode {
    pub fn notices(&self, code: &str, answer: &GuestAnswer) -> Result<NoticeChannel, String> {
        let code = canonicalize_9digit(code)?;
        let attempt = derive_punch_auth_key(&code, &answer.hn, &answer.gn)?;
        let salt = |role: &[u8]| salt_for_code(&code, answer.tb, &[role, &attempt].concat());
        Ok(NoticeChannel {
            inner: self.inner.clone(),
            salt: salt(b"host-end-v1:"),
            heartbeat_salt: salt(b"host-heartbeat-v1:"),
            bucket: answer.tb,
            code,
        })
    }

    /// Returns (or lazily initializes) the process-wide Mainline DHT node.
    ///
    /// Respects optional `LDF_DHT_BOOTSTRAP` (comma-separated `host:port` list)
    /// for custom/offline DHT networks; otherwise joins the global BitTorrent
    /// Mainline DHT automatically on first explicit remote share / connect.
    pub fn global() -> Result<Self, String> {
        GLOBAL_DHT
            .get_or_init(|| {
                if let Ok(raw) = std::env::var("LDF_DHT_BOOTSTRAP") {
                    let list: Vec<String> = raw
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    if !list.is_empty() {
                        let local = list.iter().all(|addr| {
                            addr.parse::<std::net::SocketAddrV4>()
                                .is_ok_and(|addr| addr.ip().is_loopback())
                        });
                        return Self::with_bootstrap(&list, local);
                    }
                }
                let dht = Dht::builder()
                    .build()
                    .map_err(|e| format!("failed to start local Mainline DHT node: {e}"))?;
                Ok(Self {
                    inner: dht.as_async(),
                })
            })
            .clone()
    }

    /// Builds an isolated DHT node pointed at `bootstrap` (used by offline
    /// `Testnet` tests).
    pub fn with_bootstrap(bootstrap: &[String], bind_localhost: bool) -> Result<Self, String> {
        let mut builder = Dht::builder();
        builder.bootstrap(bootstrap);
        if bind_localhost {
            builder.bind_address(Ipv4Addr::LOCALHOST);
        }
        let dht = builder
            .build()
            .map_err(|e| format!("failed to build DHT node: {e}"))?;
        Ok(Self {
            inner: dht.as_async(),
        })
    }

    /// Waits briefly until the local DHT node has joined its routing table.
    pub async fn ensure_bootstrapped(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(8), self.inner.bootstrapped())
            .await
            .unwrap_or(false)
    }

    /// Encrypts, signs, and publishes `offer` to the DHT under `code`,
    /// returning the 15-minute UTC time bucket it was published into.
    pub async fn publish_host_offer(&self, code: &str, offer: &HostOffer) -> Result<u64, String> {
        let canonical = canonicalize_9digit(code)?;
        if !is_valid_sha256_hex(&offer.fp) {
            return Err("invalid host TLS fingerprint".to_string());
        }
        let bucket = if offer.tb > 0 {
            offer.tb
        } else {
            current_time_bucket()
        };
        let mut compact = offer.clone();
        // Keep payload well under BEP-44's 1000-byte cap.
        compact.d = compact.d.chars().take(48).collect();
        compact.c.truncate(8);
        compact.tb = bucket;
        let plaintext =
            serde_json::to_vec(&compact).map_err(|e| format!("serialize host offer: {e}"))?;
        let salt = salt_for_code(&canonical, bucket, ROLE_HOST);
        let sealed = seal_for_code(&canonical, bucket, &salt, &plaintext)?;
        if sealed.len() > MAX_BEP44_BYTES {
            return Err("host offer exceeds DHT payload limit".to_string());
        }
        let signer = signing_key_for_code(&canonical, bucket);
        let seq = now_unix_secs();
        let item = MutableItem::new(signer, &sealed, seq, Some(&salt));
        tokio::time::timeout(DHT_OP_TIMEOUT, self.inner.put_mutable(item, None))
            .await
            .map_err(|_| "DHT publish timed out (check UDP internet access)".to_string())?
            .map_err(|e| format!("DHT publish failed: {e}"))?;
        Ok(bucket)
    }

    /// Fetches and decrypts the Host's offer for `code` from the DHT, checking
    /// the current 15-minute bucket first and boundary-adjacent buckets on miss.
    pub async fn fetch_host_offer(&self, code: &str) -> Result<Option<HostOffer>, String> {
        let canonical = canonicalize_9digit(code)?;
        for bucket in candidate_buckets() {
            let pubkey = signing_key_for_code(&canonical, bucket)
                .verifying_key()
                .to_bytes();
            let salt = salt_for_code(&canonical, bucket, ROLE_HOST);
            let item = tokio::time::timeout(
                DHT_OP_TIMEOUT,
                self.inner.get_mutable_most_recent(&pubkey, Some(&salt)),
            )
            .await
            .map_err(|_| "DHT lookup timed out".to_string())?;
            let Some(item) = item else {
                continue;
            };
            let Ok(plaintext) = open_for_code(&canonical, bucket, &salt, item.value()) else {
                continue;
            };
            let Ok(mut offer) = serde_json::from_slice::<HostOffer>(&plaintext) else {
                continue;
            };
            if offer.v != 1
                || !is_valid_sha256_hex(&offer.fp)
                || offer.c.is_empty()
                || offer.exp <= now_millis()
            {
                continue;
            }
            offer.tb = bucket;
            return Ok(Some(offer));
        }
        Ok(None)
    }

    /// Encrypts, signs, and publishes `answer` to the DHT under `code`.
    pub async fn publish_guest_answer(
        &self,
        code: &str,
        answer: &GuestAnswer,
    ) -> Result<(), String> {
        let canonical = canonicalize_9digit(code)?;
        if !is_valid_sha256_hex(&answer.fp) {
            return Err("invalid guest TLS fingerprint".to_string());
        }
        let bucket = if answer.tb > 0 {
            answer.tb
        } else {
            current_time_bucket()
        };
        let mut compact = answer.clone();
        compact.c.truncate(8);
        compact.tb = bucket;
        let plaintext =
            serde_json::to_vec(&compact).map_err(|e| format!("serialize guest answer: {e}"))?;
        let salt = salt_for_code(&canonical, bucket, ROLE_GUEST);
        let sealed = seal_for_code(&canonical, bucket, &salt, &plaintext)?;
        if sealed.len() > MAX_BEP44_BYTES {
            return Err("guest answer exceeds DHT payload limit".to_string());
        }
        let signer = signing_key_for_code(&canonical, bucket);
        let seq = now_unix_secs();
        let item = MutableItem::new(signer, &sealed, seq, Some(&salt));
        tokio::time::timeout(DHT_OP_TIMEOUT, self.inner.put_mutable(item, None))
            .await
            .map_err(|_| "DHT answer publish timed out".to_string())?
            .map_err(|e| format!("DHT answer publish failed: {e}"))?;
        Ok(())
    }

    /// Fetches and decrypts the Guest's answer matching `expected_host_nonce`.
    /// When `bucket` is `Some`, only that exact 15-minute bucket is queried.
    pub async fn fetch_guest_answer(
        &self,
        code: &str,
        expected_host_nonce: &str,
        bucket: Option<u64>,
    ) -> Result<Option<GuestAnswer>, String> {
        let canonical = canonicalize_9digit(code)?;
        let buckets = match bucket {
            Some(b) if b > 0 => vec![b],
            _ => candidate_buckets(),
        };
        for b in buckets {
            let pubkey = signing_key_for_code(&canonical, b)
                .verifying_key()
                .to_bytes();
            let salt = salt_for_code(&canonical, b, ROLE_GUEST);
            let item = tokio::time::timeout(
                DHT_OP_TIMEOUT,
                self.inner.get_mutable_most_recent(&pubkey, Some(&salt)),
            )
            .await
            .map_err(|_| "DHT poll timed out".to_string())?;
            let Some(item) = item else {
                continue;
            };
            let Ok(plaintext) = open_for_code(&canonical, b, &salt, item.value()) else {
                continue;
            };
            let Ok(answer) = serde_json::from_slice::<GuestAnswer>(&plaintext) else {
                continue;
            };
            if answer.v != 1
                || answer.hn != expected_host_nonce
                || !is_valid_sha256_hex(&answer.fp)
                || answer.c.is_empty()
                || answer.exp <= now_millis()
            {
                continue;
            }
            return Ok(Some(answer));
        }
        Ok(None)
    }
}

/// Generates a fresh 16-hex-char random session nonce.
pub fn random_nonce_hex() -> String {
    let mut bytes = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Derives the 32-byte authenticated UDP hole-punching key shared by Host and
/// Guest from the canonical 9-digit code and both random nonces.
pub fn derive_punch_auth_key(
    code: &str,
    host_nonce: &str,
    guest_nonce: &str,
) -> Result<[u8; 32], String> {
    let canonical = canonicalize_9digit(code)?;
    let mut h = Sha256::new();
    h.update(b"opendevice-dht-punch-v1:");
    h.update(canonical.as_bytes());
    h.update(b":");
    h.update(host_nonce.as_bytes());
    h.update(b":");
    h.update(guest_nonce.as_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Derives a human-readable 6-digit verification code (`XXX-XXX`) bound to the
/// 9-digit rendezvous code, both session nonces, and both Host & Guest mTLS
/// certificate fingerprints so Host and Guest can confirm they are talking to
/// each other before the Host clicks Accept.
pub fn derive_verification_code(
    code: &str,
    host_nonce: &str,
    guest_nonce: &str,
    host_fp: &str,
    guest_fp: &str,
) -> Result<String, String> {
    let canonical = canonicalize_9digit(code)?;
    let mut h = Sha256::new();
    h.update(b"opendevice-sas-v1:");
    h.update(canonical.as_bytes());
    h.update(b":");
    h.update(host_nonce.as_bytes());
    h.update(b":");
    h.update(guest_nonce.as_bytes());
    h.update(b":");
    h.update(host_fp.trim().to_ascii_lowercase().as_bytes());
    h.update(b":");
    h.update(guest_fp.trim().to_ascii_lowercase().as_bytes());
    let digest = h.finalize();
    Ok(format_sas_digits(&digest))
}

/// Derives a 6-digit verification code (`XXX-XXX`) from a shared E2EE session
/// secret (e.g. relay `p2p_auth_key`).
pub fn derive_session_verification_code(session_secret: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"opendevice-session-sas-v1:");
    h.update(session_secret);
    let digest = h.finalize();
    format_sas_digits(&digest)
}

fn format_sas_digits(digest: &[u8]) -> String {
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{:03}-{:03}", n / 1_000, n % 1_000)
}

fn is_valid_sha256_hex(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_hexdigit())
}

fn current_time_bucket() -> u64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs / TIME_BUCKET_SECS
}

fn candidate_buckets() -> Vec<u64> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cur = secs / TIME_BUCKET_SECS;
    let offset = secs % TIME_BUCKET_SECS;
    let mut out = vec![cur];
    if cur > 0 {
        out.push(cur - 1);
    }
    if offset >= TIME_BUCKET_SECS - BUCKET_NEXT_SKEW_SECS {
        out.push(cur + 1);
    }
    out
}

fn canonicalize_9digit(raw: &str) -> Result<String, String> {
    let digits: String = raw
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .collect();
    if digits.len() == 9 && digits.bytes().all(|b| b.is_ascii_digit()) {
        Ok(digits)
    } else {
        Err("access code must be 9 digits (e.g. 482 910 374)".to_string())
    }
}

fn signing_key_for_code(canonical_code: &str, bucket: u64) -> SigningKey {
    let mut h = Sha256::new();
    h.update(b"opendevice-dht-keypair-v2:");
    h.update(bucket.to_be_bytes());
    h.update(b":");
    h.update(canonical_code.as_bytes());
    let seed: [u8; 32] = h.finalize().into();
    SigningKey::from_bytes(&seed)
}

fn salt_for_code(canonical_code: &str, bucket: u64, role: &[u8]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(b"opendevice-dht-salt-v2:");
    h.update(role);
    h.update(b":");
    h.update(bucket.to_be_bytes());
    h.update(b":");
    h.update(canonical_code.as_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

fn aead_key_for_code(canonical_code: &str, bucket: u64, salt: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"opendevice-dht-aead-v2:");
    h.update(bucket.to_be_bytes());
    h.update(b":");
    h.update(canonical_code.as_bytes());
    h.update(b":");
    h.update(salt);
    h.finalize().into()
}

fn seal_for_code(
    canonical_code: &str,
    bucket: u64,
    salt: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let key = aead_key_for_code(canonical_code, bucket, salt);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("aead init: {e}"))?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
        .map_err(|_| "aead encrypt failed".to_string())?;
    let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

fn open_for_code(
    canonical_code: &str,
    bucket: u64,
    salt: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, String> {
    if sealed.len() <= NONCE_LEN {
        return Err("ciphertext too short".to_string());
    }
    let key = aead_key_for_code(canonical_code, bucket, salt);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("aead init: {e}"))?;
    cipher
        .decrypt(
            Nonce::from_slice(&sealed[..NONCE_LEN]),
            &sealed[NONCE_LEN..],
        )
        .map_err(|_| "aead decrypt failed".to_string())
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::P2pSession;
    use device_farm_protocol::{Frame, InputKind, frame::VideoNal};

    #[test]
    fn seal_and_open_roundtrip_rotates_with_bucket_and_rejects_wrong_code() {
        let bucket = 1_900_000u64;
        let salt_h = salt_for_code("482910374", bucket, ROLE_HOST);
        let salt_g = salt_for_code("482910374", bucket, ROLE_GUEST);
        let salt_next = salt_for_code("482910374", bucket + 1, ROLE_HOST);
        assert_ne!(salt_h, salt_g);
        assert_ne!(salt_h, salt_next);

        let ct = seal_for_code("482910374", bucket, &salt_h, b"hello p2p").expect("seal");
        let pt = open_for_code("482910374", bucket, &salt_h, &ct).expect("open");
        assert_eq!(pt, b"hello p2p");
        assert!(open_for_code("999999999", bucket, &salt_h, &ct).is_err());
        assert!(open_for_code("482910374", bucket, &salt_g, &ct).is_err());
        assert!(open_for_code("482910374", bucket + 1, &salt_h, &ct).is_err());

        // Signing key must also rotate per time bucket.
        let k1 = signing_key_for_code("482910374", bucket)
            .verifying_key()
            .to_bytes();
        let k2 = signing_key_for_code("482910374", bucket + 1)
            .verifying_key()
            .to_bytes();
        assert_ne!(k1, k2);
    }

    #[test]
    fn verification_code_binds_both_cert_fingerprints() {
        let host_fp = "a".repeat(64);
        let guest_fp = "b".repeat(64);
        let alt_fp = "c".repeat(64);
        let c1 = derive_verification_code("482 910 374", "hn1", "gn1", &host_fp, &guest_fp)
            .expect("sas");
        let c2 = derive_verification_code("482910374", "hn1", "gn1", &host_fp, &guest_fp)
            .expect("sas canonical");
        let c3 = derive_verification_code("482910374", "hn1", "gn1", &host_fp, &alt_fp)
            .expect("sas alt");
        assert_eq!(c1.len(), 7);
        assert_eq!(&c1[3..4], "-");
        assert_eq!(c1, c2);
        assert_ne!(c1, c3);
    }

    #[tokio::test]
    async fn host_notice_only_ends_the_matching_guest_attempt() {
        let net = mainline::Testnet::builder(4).build().unwrap();
        let host = DhtNode::with_bootstrap(&net.bootstrap, true).unwrap();
        let guest = DhtNode::with_bootstrap(&net.bootstrap, true).unwrap();
        let answer = GuestAnswer {
            v: 1,
            hn: random_nonce_hex(),
            gn: random_nonce_hex(),
            fp: "c".repeat(64),
            c: vec!["127.0.0.1:1234".into()],
            exp: now_millis() + 120_000,
            tb: current_time_bucket(),
        };
        let publisher = host.notices("482 910 374", &answer).unwrap();
        let listener = guest.notices("482910374", &answer).unwrap();
        assert_eq!(publisher.heartbeat_salt, listener.heartbeat_salt);
        assert_ne!(listener.salt, listener.heartbeat_salt);
        let mut retry = answer.clone();
        retry.gn = random_nonce_hex();
        let other = guest.notices("482910374", &retry).unwrap();
        assert_ne!(other.salt, listener.salt);
        assert_ne!(other.heartbeat_salt, listener.heartbeat_salt);
        retry = answer.clone();
        retry.hn = random_nonce_hex();
        assert_ne!(
            guest.notices("482910374", &retry).unwrap().salt,
            listener.salt
        );

        publisher
            .publish(HostNotice::ConnectionFailed)
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(8), listener.wait())
            .await
            .unwrap();
        assert_eq!(received, HostNotice::ConnectionFailed);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), other.wait())
                .await
                .is_err()
        );
    }

    #[test]
    fn old_offers_do_not_require_heartbeats() {
        let legacy = serde_json::json!({
            "v": 1, "n": "host", "fp": "a".repeat(64), "c": ["127.0.0.1:1234"],
            "s": "view", "d": "Test device", "exp": now_millis() + 60_000
        });
        let offer: HostOffer = serde_json::from_value(legacy).unwrap();
        assert!(!offer.heartbeats);
    }

    #[tokio::test]
    async fn full_serverless_9digit_dht_handshake_and_quic_stream_on_local_testnet() {
        // Spin up a 4-node in-process Mainline DHT testnet (zero external network).
        let testnet = mainline::Testnet::builder(4).build().expect("dht testnet");
        let host_dht = DhtNode::with_bootstrap(&testnet.bootstrap, true).expect("host dht");
        let guest_dht = DhtNode::with_bootstrap(&testnet.bootstrap, true).expect("guest dht");
        assert!(host_dht.ensure_bootstrapped().await);
        assert!(guest_dht.ensure_bootstrapped().await);

        let code = "482 910 374";
        let host_nonce = random_nonce_hex();
        let guest_nonce = random_nonce_hex();
        let exp = now_millis() + 120_000;

        // Prepare Host and Guest P2P sessions (loopback enabled via local relay hint).
        let host_session = P2pSession::prepare(Some("ws://127.0.0.1:8080"), true)
            .await
            .expect("prepare host");
        let guest_session = P2pSession::prepare(Some("ws://127.0.0.1:8080"), false)
            .await
            .expect("prepare guest");

        // 1. Host publishes encrypted HostOffer to DHT.
        let offer = HostOffer {
            v: 1,
            n: host_nonce.clone(),
            c: host_session.candidates().to_vec(),
            fp: host_session.cert_sha256().to_string(),
            s: "control".to_string(),
            d: "Redmi Note 12 Pro".to_string(),
            heartbeats: false,
            exp,
            tb: 0,
        };
        let bucket = host_dht
            .publish_host_offer(code, &offer)
            .await
            .expect("publish host offer");

        // 2. Guest fetches & decrypts HostOffer using only the 9-digit code.
        let fetched_offer = guest_dht
            .fetch_host_offer(code)
            .await
            .expect("fetch offer")
            .expect("offer present");
        assert_eq!(fetched_offer.d, "Redmi Note 12 Pro");
        assert_eq!(fetched_offer.fp, host_session.cert_sha256());
        assert_eq!(fetched_offer.tb, bucket);

        // 3. Guest publishes encrypted GuestAnswer with its mTLS cert fingerprint.
        let answer = GuestAnswer {
            v: 1,
            hn: fetched_offer.n.clone(),
            gn: guest_nonce.clone(),
            c: guest_session.candidates().to_vec(),
            fp: guest_session.cert_sha256().to_string(),
            exp,
            tb: fetched_offer.tb,
        };
        guest_dht
            .publish_guest_answer(code, &answer)
            .await
            .expect("publish guest answer");

        // 4. Host polls & decrypts GuestAnswer.
        let fetched_answer = host_dht
            .fetch_guest_answer(code, &host_nonce, Some(bucket))
            .await
            .expect("fetch answer")
            .expect("answer present");
        assert_eq!(fetched_answer.gn, guest_nonce);
        assert_eq!(fetched_answer.fp, guest_session.cert_sha256());

        // 5. Both derive the exact same punch_auth_key and punch directly to mTLS QUIC!
        let host_auth = derive_punch_auth_key(code, &host_nonce, &fetched_answer.gn).unwrap();
        let guest_auth = derive_punch_auth_key(code, &fetched_offer.n, &guest_nonce).unwrap();
        assert_eq!(host_auth, guest_auth);

        let (host_res, guest_res) = tokio::join!(
            host_session.upgrade_as_host(&fetched_answer.c, &fetched_answer.fp, host_auth),
            guest_session.upgrade_as_guest(&fetched_offer.c, &fetched_offer.fp, guest_auth),
        );
        let mut host_link = host_res.expect("host direct QUIC");
        let mut guest_link = guest_res.expect("guest direct QUIC");

        // 6. Verify real video + touch frames flow directly over QUIC (zero server!).
        let video = Frame::VideoNal(VideoNal {
            pts_us: 1000,
            is_keyframe: true,
            data: vec![0x65, 1, 2, 3, 4],
        });
        host_link.send_media(&video).await.expect("send media");
        let got_video = guest_link.recv().await.expect("recv media");
        assert_eq!(got_video.encode(), video.encode());

        let tap = Frame::input(0.5, 0.5, InputKind::Tap);
        guest_link.send_control(&tap).await.expect("send tap");
        let got_tap = host_link.recv().await.expect("recv tap");
        assert!(matches!(got_tap, Frame::InputEvent(e) if e.kind == InputKind::Tap));

        host_link.close();
        guest_link.close();
    }

    /// Live smoke test against the real public global BitTorrent Mainline DHT
    /// + real public STUN + local UPnP + Direct QUIC (run with `--ignored`).
    #[tokio::test]
    #[ignore]
    async fn live_global_mainnet_dht_9digit_p2p_roundtrip() {
        let t0 = std::time::Instant::now();
        let host_dht = DhtNode {
            inner: Dht::builder().build().expect("host mainnet dht").as_async(),
        };
        let guest_dht = DhtNode {
            inner: Dht::builder()
                .build()
                .expect("guest mainnet dht")
                .as_async(),
        };
        assert!(host_dht.ensure_bootstrapped().await, "host dht bootstrap");
        assert!(guest_dht.ensure_bootstrapped().await, "guest dht bootstrap");
        eprintln!("Mainline DHT bootstrapped in {:?}", t0.elapsed());

        // Generate a random 9-digit code so repeated runs never collide.
        let mut r = [0u8; 4];
        rand::rngs::OsRng.fill_bytes(&mut r);
        let code_num = 100_000_000 + (u32::from_le_bytes(r) % 900_000_000);
        let code = format!("{code_num:09}");
        let host_nonce = random_nonce_hex();
        let guest_nonce = random_nonce_hex();
        let exp = now_millis() + 120_000;

        let t1 = std::time::Instant::now();
        let host_session = P2pSession::prepare_serverless(true)
            .await
            .expect("host prepare_serverless");
        let guest_session = P2pSession::prepare_serverless(false)
            .await
            .expect("guest prepare_serverless");
        eprintln!(
            "Serverless P2P prep in {:?}: host={:?} guest={:?}",
            t1.elapsed(),
            host_session.candidates(),
            guest_session.candidates()
        );

        let t2 = std::time::Instant::now();
        let offer = HostOffer {
            v: 1,
            n: host_nonce.clone(),
            c: host_session.candidates().to_vec(),
            fp: host_session.cert_sha256().to_string(),
            s: "control".to_string(),
            d: "Live Global DHT Device".to_string(),
            heartbeats: false,
            exp,
            tb: 0,
        };
        let bucket = host_dht
            .publish_host_offer(&code, &offer)
            .await
            .expect("publish offer to global mainnet DHT");
        eprintln!("Published HostOffer to global DHT in {:?}", t2.elapsed());

        let t3 = std::time::Instant::now();
        let fetched_offer = guest_dht
            .fetch_host_offer(&code)
            .await
            .expect("fetch offer")
            .expect("offer found on global mainnet DHT");
        eprintln!("Fetched HostOffer from global DHT in {:?}", t3.elapsed());
        assert_eq!(fetched_offer.n, host_nonce);

        let t4 = std::time::Instant::now();
        let answer = GuestAnswer {
            v: 1,
            hn: fetched_offer.n.clone(),
            gn: guest_nonce.clone(),
            c: guest_session.candidates().to_vec(),
            fp: guest_session.cert_sha256().to_string(),
            exp,
            tb: fetched_offer.tb,
        };
        guest_dht
            .publish_guest_answer(&code, &answer)
            .await
            .expect("publish answer to global mainnet DHT");
        let fetched_answer = host_dht
            .fetch_guest_answer(&code, &host_nonce, Some(bucket))
            .await
            .expect("fetch answer")
            .expect("answer found on global mainnet DHT");
        eprintln!("GuestAnswer roundtrip on global DHT in {:?}", t4.elapsed());

        let t5 = std::time::Instant::now();
        let auth = derive_punch_auth_key(&code, &host_nonce, &fetched_answer.gn).unwrap();
        let (h_res, g_res) = tokio::join!(
            host_session.upgrade_as_host_with_timeout(
                &fetched_answer.c,
                &fetched_answer.fp,
                auth,
                crate::SERVERLESS_PUNCH_TIMEOUT
            ),
            guest_session.upgrade_as_guest_with_timeout(
                &fetched_offer.c,
                &fetched_offer.fp,
                auth,
                crate::SERVERLESS_PUNCH_TIMEOUT
            ),
        );
        let mut h_link = h_res.expect("host direct QUIC");
        let mut g_link = g_res.expect("guest direct QUIC");
        eprintln!(
            "Direct QUIC connected in {:?}! peer={}",
            t5.elapsed(),
            h_link.peer_addr()
        );

        let video = Frame::VideoNal(VideoNal {
            pts_us: 12345,
            is_keyframe: true,
            data: vec![0x65, 42, 43, 44],
        });
        h_link.send_media(&video).await.expect("send video");
        let got = g_link.recv().await.expect("recv video");
        assert_eq!(got.encode(), video.encode());
        h_link.close();
        g_link.close();
    }
}
