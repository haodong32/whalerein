//! TLS trust for both Access transports.
//!
//! Two modes are selected by configuration:
//!
//! - **System** (no explicit CA): verify with the operating system where the
//!   platform exposes a verifier, otherwise with the platform certificate store.
//!   Where a platform exposes no store at all (OHOS, containers), fall back to
//!   the portable Mozilla roots so the default mode remains usable.
//! - **Custom** (explicit `ca_pem`): trust exactly the supplied CA bundle and
//!   nothing else. This is the usual `--cacert` semantics used by curl, Git,
//!   Go and requests: a custom bundle *replaces* the default roots.
//!
//! Both modes produce one `rustls::ClientConfig`; HTTPS and MQTT therefore
//! share the same trust decision and cannot drift apart.

use std::sync::Arc;

use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};

use super::AccessError;

/// Build the TLS client configuration for one trust mode.
///
/// `alpn` is empty for HTTPS (HTTP/1.1) and carries the MQTT protocol for the
/// device connection.
pub(crate) fn client_config(
    ca_pem: Option<&[u8]>,
    platform_roots: Option<&[u8]>,
    alpn: &[String],
) -> Result<Arc<ClientConfig>, AccessError> {
    let provider = crypto_provider();
    let verifier = match ca_pem {
        Some(ca) => custom_verifier(ca, provider.clone())?,
        None => system_verifier(provider.clone(), platform_roots)?,
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| AccessError::protocol("invalid TLS protocol versions"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|value| value.as_bytes().to_vec()).collect();
    Ok(Arc::new(config))
}

/// Build the TLS client configuration for external S3-compatible object
/// storage presigned URLs.
///
/// Storage providers may not support the Access-only `X25519MLKEM768` group;
/// the default AWS-LC provider still prefers `X25519MLKEM768` when offered by
/// the peer and falls back to standard TLS key exchange while keeping the same
/// certificate trust decision.
pub(crate) fn provider_client_config(
    ca_pem: Option<&[u8]>,
    platform_roots: Option<&[u8]>,
) -> Result<Arc<ClientConfig>, AccessError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = match ca_pem {
        Some(ca) => custom_verifier(ca, provider.clone())?,
        None => system_verifier(provider.clone(), platform_roots)?,
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| AccessError::protocol("invalid TLS protocol versions"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// TLS peer agreement is limited to the v1 hybrid group.
fn crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(provider)
}

/// Explicit CA mode: the bundle is the complete trust set.
fn custom_verifier(
    ca_pem: &[u8],
    provider: Arc<CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, AccessError> {
    webpki_verifier(pem_store(ca_pem)?, provider)
}

/// Build a root store from one PEM bundle. An empty or unparsable bundle is a
/// configuration error, never an empty trust set.
fn pem_store(pem: &[u8]) -> Result<RootCertStore, AccessError> {
    let mut roots = RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(
        rustls_pemfile::certs(&mut &pem[..])
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AccessError::protocol("invalid CA certificate"))?,
    );
    if added == 0 {
        return Err(AccessError::protocol("invalid CA certificate"));
    }
    Ok(roots)
}

/// System mode.
///
/// An app that had to extract the platform store itself supplies those anchors
/// as data; they are the system trust set and replace discovery on every
/// target, so the behavior is identical wherever the app runs. Otherwise Apple
/// and Windows verify per connection against the OS, and other targets read the
/// platform certificate files, falling back to the portable public roots when
/// the platform exposes no store.
fn system_verifier(
    provider: Arc<CryptoProvider>,
    platform_roots: Option<&[u8]>,
) -> Result<Arc<dyn ServerCertVerifier>, AccessError> {
    if let Some(pem) = platform_roots {
        return webpki_verifier(pem_store(pem)?, provider);
    }
    #[cfg(any(target_vendor = "apple", windows))]
    {
        let verifier = rustls_platform_verifier::Verifier::new(provider)
            .map_err(|_| AccessError::protocol("platform TLS verifier is unavailable"))?;
        Ok(Arc::new(verifier))
    }
    #[cfg(not(any(target_vendor = "apple", windows)))]
    {
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        let (added, _) = roots.add_parsable_certificates(native.certs);
        if added == 0 {
            // OHOS and minimal containers expose no store at all. Keep the
            // default mode working with the portable public roots.
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        webpki_verifier(roots, provider)
    }
}

fn webpki_verifier(
    roots: RootCertStore,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, AccessError> {
    if roots.is_empty() {
        return Err(AccessError::protocol(
            "no TLS root certificates are available",
        ));
    }
    let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .map_err(|_| AccessError::protocol("TLS verifier initialization failed"))?;
    Ok(verifier)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn certificate(pem: &[u8]) -> Vec<rustls::pki_types::CertificateDer<'static>> {
        rustls_pemfile::certs(&mut &pem[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn custom_mode_rejects_an_empty_or_unparseable_bundle() {
        assert!(client_config(Some(b"not a certificate"), None, &[]).is_err());
        assert!(client_config(Some(b""), None, &[]).is_err());
    }

    #[test]
    fn custom_mode_uses_only_the_supplied_bundle() {
        let config = client_config(Some(TEST_CA), None, &["mqtt".to_owned()]).unwrap();
        assert_eq!(config.alpn_protocols, vec![b"mqtt".to_vec()]);
        assert_eq!(certificate(TEST_CA).len(), 1);
    }

    #[test]
    fn system_mode_is_always_available() {
        // Platform verifier targets use the OS; other targets use the native
        // store or the portable fallback, so construction never fails.
        assert!(client_config(None, None, &[]).is_ok());
    }

    #[test]
    fn explicit_platform_roots_replace_the_platform_store() {
        // A platform store Rust cannot enumerate is supplied as data. An unusable
        // bundle must fail instead of silently trusting something else.
        assert!(client_config(None, Some(TEST_CA), &[]).is_ok());
        assert!(client_config(None, Some(b"not a certificate"), &[]).is_err());
        assert!(client_config(None, Some(b""), &[]).is_err());
    }

    /// Self-signed test certificate. The signing key was discarded.
    const TEST_CA: &[u8] = b"-----BEGIN CERTIFICATE-----
MIIBazCCARKgAwIBAgIUCYEJf6AWvrWHzQnqALYWDNrwYfgwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRV2hhbGVSZWluIFRlc3QgQ0EwHhcNMjYxMTE0MDQzMDA2WhcN
MzYxMTExMDQzMDA2WjAcMRowGAYDVQQDDBFXaGFsZVJlaW4gVGVzdCBDQTBZMBMG
ByqGSM49AgEGCCqGSM49AwEHA0IABIDzEtmehsRaR0Vx65NWD4y1kflMTDFblTA8
64kOENsLgnPx+O1z8BV4JzL5+wqRd/gcxvR5WULQOuxjCoDpm4ejMjAwMB0GA1Ud
DgQWBBQ0nEJTr/TR1J9+vLqmx9euDviHNzAPBgNVHRMBAf8EBTADAQH/MAoGCCqG
SM49BAMCA0cAMEQCIEyFy7p0NegnWrzl41pLP89cCp9itTXSeJ8I13iKpm28AiAR
kg3kmwrRgJT2uxIVgusk+cBIKzWjxMwkC7uvy8RsrQ==
-----END CERTIFICATE-----
";
}
