//! Personalize the verified image using Apple's HTTPS TSS endpoint. Only
//! the image is cached. The nonce and ticket belong to this installation.
use super::{RsdStack, assets, client};
use anyhow::{Context, Result, ensure};
use idevice::{
    services::cryptexd::{Cryptex1Assets, CryptexInstallRequest},
    tss::TSSRequest,
};
use std::io::Read;

const TSS: &str = "https://gs.apple.com/TSS/controller?action=2";

fn request(
    image: &Cryptex1Assets,
    identifiers: &plist::Dictionary,
    nonce: &[u8],
) -> Result<Vec<u8>> {
    // idevice 0.1.68 sends over plain HTTP and logs the request. Use its
    // tag builder but serialize only the intended fields for HTTPS.
    let mut tags = TSSRequest::new();
    tags.add_cryptex1_tags(&image.build_identity, identifiers, nonce)?;
    let mut body = plist::Dictionary::new();
    for key in [
        "@HostPlatformInfo",
        "@VersionInfo",
        "@UUID",
        "@Cryptex1,Ticket",
        "Cryptex1,ChipID",
        "Cryptex1,ProductClass",
        "Cryptex1,Type",
        "Cryptex1,SubType",
        "Cryptex1,UseProductClass",
        "Cryptex1,NonceDomain",
        "Cryptex1,Version",
        "Cryptex1,PreauthorizationVersion",
        "Cryptex1,Nonce",
        "Cryptex1,ProductionMode",
        "Cryptex1,UDID",
        "Cryptex1,UniqueTagList",
        "Cryptex1,CryptexInfoPlist",
        "Cryptex1,GenericTrustCache",
        "Cryptex1,GenericVolume",
    ] {
        body.insert(
            key.into(),
            tags.remove(key)
                .with_context(|| format!("missing DDI field {key}"))?,
        );
    }
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &body)?;
    Ok(xml)
}

fn parse_ticket(bytes: &[u8]) -> Result<Vec<u8>> {
    let payload = bytes
        .strip_prefix(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=")
        .context("Apple did not approve the DDI ticket")?;
    let mut response: plist::Dictionary = plist::from_bytes(payload)?;
    response
        .remove("Cryptex1,Ticket")
        .or_else(|| response.remove("ApImg4Ticket"))
        .and_then(plist::Value::into_data)
        .filter(|data| !data.is_empty())
        .context("missing DDI ticket")
}

fn sign(xml: Vec<u8>) -> Result<Vec<u8>> {
    // gs.apple.com chains to the Apple Inc. root, not present in webpki-roots.
    // https://www.apple.com/appleca/AppleIncRootCertificate.cer
    // Scope this trust store to the fixed TSS endpoint with redirects disabled.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(
        &include_bytes!("AppleIncRootCertificate.cer")[..],
    ))?;
    crate::tls::ensure_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default().context("no TLS provider")?;
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let response = assets::https()
        .tls_config(tls.into())
        .build()
        .post(TSS)
        .set("Cache-Control", "no-cache")
        .set("Content-Type", "text/xml; charset=\"utf-8\"")
        .set("User-Agent", "InetURL/1.0")
        .send_bytes(&xml)?;
    ensure!(response.status() == 200, "unexpected Apple signing status");
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(1024 * 1024)
        .read_to_end(&mut bytes)?;
    parse_ticket(&bytes)
}

pub(super) async fn personalize(
    stack: &mut RsdStack,
    image: Cryptex1Assets,
) -> Result<CryptexInstallRequest> {
    let identifiers = client(stack)
        .await?
        .read_personalization_identifiers()
        .await?;
    let nonce = client(stack)
        .await?
        .cryptex_nonce(image.nonce_domain()?)
        .await?;
    let xml = request(&image, &identifiers, &nonce)?;
    let ticket = tokio::task::spawn_blocking(move || sign(xml)).await??;
    let properties = image.cryptex1_properties()?;
    Ok(CryptexInstallRequest::new(
        image.image,
        image.trustcache,
        ticket,
        image.info,
        image.volumehash,
        properties,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ticket_requires_success_and_nonempty_data() {
        for key in ["Cryptex1,Ticket", "ApImg4Ticket"] {
            let reply = format!(
                "STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=<plist version=\"1.0\"><dict><key>{key}</key><data>YWJj</data></dict></plist>"
            );
            assert_eq!(parse_ticket(reply.as_bytes()).unwrap(), b"abc");
            assert!(parse_ticket(reply.replace("STATUS=0", "STATUS=1").as_bytes()).is_err());
            assert!(parse_ticket(reply.replace("YWJj", "").as_bytes()).is_err());
        }
    }
}
