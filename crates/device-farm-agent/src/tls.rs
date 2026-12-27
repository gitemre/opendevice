//! Process-wide rustls `CryptoProvider` installation for `wss://` connections.
//!
//! `tokio-tungstenite` enables rustls without selecting a provider feature, so
//! `rustls::ClientConfig::builder()` panics unless a process-level provider is
//! installed. The relay client installs `ring` before connecting.

/// Installs the rustls `CryptoProvider` for this process.
///
/// Idempotent: if a provider is already installed (for example by `idevice`),
/// the error is ignored and the existing provider is kept.
#[allow(deprecated)] // rustls 0.23.49 deprecates the non-PQ ring provider.
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercises the same process-default auto-detection path used by
    // tungstenite when it builds a `wss://` client configuration.
    #[allow(deprecated)]
    #[test]
    fn crypto_provider_allows_client_config_construction() {
        ensure_crypto_provider();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let _config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
    }
}
