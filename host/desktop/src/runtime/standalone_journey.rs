//! Explicit-profile Standalone relay lifecycle.
//!
//! The Standalone journey is driven by the persisted
//! [`StandaloneServerConfig`]: the Access origin, the WebSocket endpoint, the
//! Host id and the one-time relay credential all come from `service.json`, never
//! from process environment. This module composes that profile into the same
//! [`HostRouter`] plus WebSocket task the Cloud journey uses, and exposes the
//! bind/disconnect transitions.
//!
//! The long-lived connection itself is owned by
//! [`whalerein_hub::transport::ws::run`], which is where the 20 s heartbeat,
//! bounded exponential reconnect backoff, the 2 s revocation flush to Access and
//! the graceful shutdown drain live. Nothing in this module keeps a second copy
//! of that state, so a rebind or disconnect always fences exactly one task.
//!
//! Isolation from the Cloud journey is by construction: only this module reads a
//! self-hosted profile, it never calls `set_cloud_route`, and it installs the
//! Access client (pairing invitations and revocation sync) with the deployment
//! CA so a self-signed deployment works end to end.

use std::sync::Arc;

use tokio::sync::watch;
use whalerein_endpoint::TransportSecurityPolicy;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, WsConfig};
use whalerein_hub::Hub;

use super::transport::{parse_websocket_endpoint_with_policy, TransportStart};
use super::Runtime;
use crate::service::{self, StandaloneServerConfig};

/// The fully validated, profile-driven transport values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StandaloneEndpoint {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub secure: bool,
    pub host_id: String,
}

/// Validate one persisted profile and derive its WebSocket endpoint.
///
/// The profile is rejected (rather than silently repaired) when Access issued an
/// identity that cannot be routed, when the relay is not a WebSocket endpoint, or
/// when a secure deployment advertises a plaintext relay: the relay credential is
/// a bearer secret and must not cross a plaintext hop that the enrollment
/// selected over HTTPS.
pub(super) fn endpoint(profile: &StandaloneServerConfig) -> Result<StandaloneEndpoint, String> {
    if !whalerein_hub::authority::standalone_authority_matches(
        &profile.access_origin,
        &profile.authority_id,
    ) {
        return Err(
            "The self-hosted server configuration does not match its authority.".to_string(),
        );
    }
    if profile.relay_credential.trim().is_empty() {
        return Err("The self-hosted server configuration has no relay credential.".to_string());
    }
    if !whalerein_hub::http_url::valid_routing_host_id(&profile.host_id) {
        return Err("The self-hosted server Host id is not routable.".to_string());
    }
    let host_id = profile.host_id.clone();
    let (host, port, path, secure) = parse_websocket_endpoint_with_policy(
        &profile.ws_url,
        "Standalone",
        TransportSecurityPolicy::StandaloneFlexible,
    )?;
    if profile.access_origin.starts_with("https://") && !secure {
        return Err(
            "The self-hosted server uses HTTPS but advertised a plaintext relay.".to_string(),
        );
    }
    Ok(StandaloneEndpoint {
        host,
        port,
        path,
        secure,
        host_id,
    })
}

/// Compose the Standalone transport. The caller installs it; this function never
/// touches the live relay.
pub(super) fn compose(
    hub: &Arc<Hub>,
    identity: &HostIdentity,
    profile: &StandaloneServerConfig,
    diagnostics: &Arc<Diagnostics>,
    metrics: &Arc<HubMetrics>,
) -> TransportStart {
    let endpoint = match endpoint(profile) {
        Ok(endpoint) => endpoint,
        Err(error) => return TransportStart::failed(error),
    };
    let ca_pem = match service::read_standalone_ca(profile) {
        Ok(ca_pem) => ca_pem,
        Err(error) => return TransportStart::failed(error),
    };
    let tls = if endpoint.secure {
        match ca_pem.as_deref() {
            Some(ca) => Some(ws::tls_client_config(Some(ca), vec![b"http/1.1".to_vec()])),
            None => match ws::tls_with_native_roots_alpn() {
                Ok(transport) => Some(transport),
                Err(error) => return TransportStart::failed(error),
            },
        }
    } else {
        None
    };
    let router = HostRouter::new(Arc::clone(hub), &endpoint.host_id, identity.clone());
    // This is a composed relay for the explicitly selected Standalone service,
    // so readiness may report the Standalone service ready once it serves.
    router.select_standalone_service();
    // Desktop owns Standalone pairing admission via the Pairing window from
    // startup (never the retired manual approval queue). Installing a no-op
    // hook enables active-window-only admission immediately; `begin_pairing`
    // replaces it with the epoch-fenced hook whenever the window mints an invite.
    router.set_pairing_completion_hook(Some(Arc::new(|_| {})));
    // Access reports the Host directory from `HostReady`; the persisted profile is
    // the only source of that name for a self-hosted deployment. Clamp to the
    // directory wire budget (clamped and boundary-trimmed) so even a profile
    // written by an older build cannot report a longer name than peers accept.
    router.set_host_directory(
        service::enroll_display_name(&profile.display_name),
        service::os_family(),
    );
    router.set_diagnostics(Arc::clone(diagnostics));
    router.set_hub_metrics(Arc::clone(metrics));
    // Pairing invitation minting and generation-fenced revocation sync both run
    // over this client, so the deployment CA must be attached here as well.
    router.set_access(AccessClient::with_ca(
        &profile.access_origin,
        ca_pem.clone(),
    ));
    let config = WsConfig {
        host: endpoint.host,
        port: endpoint.port,
        path: endpoint.path,
        // ws::run sends `Authorization: Bearer {username}:{password}`, which is
        // exactly the Standalone Host bearer `host:<hostId>:<credential>`.
        username: format!("host:{}", endpoint.host_id),
        password: profile.relay_credential.clone(),
        tls,
    };
    let (shutdown, receiver) = watch::channel(false);
    TransportStart {
        router: Some(Arc::new(router)),
        shutdown: Some(shutdown),
        receiver: Some(receiver),
        config: Some(config),
        error: None,
    }
}

/// Bind a freshly enrolled server: fence the previous transport, switch the Hub
/// authority to Standalone and start the profile-driven WebSocket lifecycle.
pub(crate) async fn bind(
    runtime: &Arc<Runtime>,
    installation_id: &str,
    profile: &StandaloneServerConfig,
) -> Result<(), String> {
    runtime
        .reconfigure(installation_id, None, Some(profile))
        .await
}

/// Disconnect the self-hosted server: fence the WebSocket task and leave
/// Standalone selected but un-enrolled. The profile must already be cleared from
/// the persisted configuration by the caller.
pub(crate) async fn disconnect(runtime: &Arc<Runtime>) -> Result<(), String> {
    let installation_id = runtime.installation_id();
    runtime.reconfigure(&installation_id, None, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_hub::{AuthorityId, HubConfig, ServiceMode};

    /// Public self-signed test certificate, matching the `service` tests.
    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIC+DCCAeCgAwIBAgIUVMN6tW7JM72dYWXmTs1g7G3omGMwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRV2hhbGVSZWluIFRlc3QgQ0EwHhcNMjYxMjIzMDI0NzUx
WhcNMzYxMjIwMDI0NzUxWjAcMRowGAYDVQQDDBFXaGFsZVJlaW4gVGVzdCBDQTCC
ASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBANfTmwh+SlSVYWG1Vd9OGW3G
6CCK4IsfJfZltM5Nu146oClL/+r/IA4ozedH4IYi6+1PYdftM8byfDhvOEtr5G6I
CQ6OFPb8Wpaan+D9dvz/qW2hXOH8a6CLu2TUISVVI6WqXUYkho67BqP3wc7nwjJS
OBq5WrS4BO5T7WRx3KWLSWpiUuGm1i8TemTvsPF4wa1ehWer8gK0tsbVHyT8jTSi
YYMdnteo96yB2mQbr10ctHI4UK44u2VRgwsWYRvqUIH/+MRAl/kM2FJT3Jmkr8Bn
bGxpwQiXM69Gwa4xK4Gs/GK3pGpiMgVEe0Vt1MkmXHj2oQMQ3dM4RSv9Wn+JuCEC
AwEAAaMyMDAwHQYDVR0OBBYEFP383oxuPuSwbammJ1qaKSxs0nZ4MA8GA1UdEwEB
/wQFMAMBAf8wDQYJKoZIhvcNAQELBQADggEBABcDc2WaoOuXPPMK0uILJ/vxa75q
O/gz4zZk9NgFLjt1FA2nRq0YZH8jIalNk6l2bcMzmQyhk68vZigv1Vh6GG2Tq6xQ
01cLFMykUM+MoI5POvjWIdH2rF522GxDOivkg/a+0Igxkb8pTUtSaAD1M+Txnxop
4KEaSzb4MVxcV38zaTIDDH0WilRve/YIvvbaUUaOyjIyoStyIUCV4e3e47Asym10
+rObgaSFEap7nQp8X6JCq0p+IztDEM1KrjUAbOQyw4mSjSGodi/PQVYU6xeBPjpl
OVHgG+hy6do2uQOy09l48IkmNlv6q9DNXDCkwYx9pPJmuAI3P9Mh7I5c0z4=
-----END CERTIFICATE-----
";

    struct Fixture {
        dir: tempfile::TempDir,
        hub: Arc<Hub>,
        identity: HostIdentity,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let hub = Hub::open(HubConfig::new(dir.path().join("host"))).unwrap();
            hub.set_authority(
                AuthorityId::standalone("journey-test").unwrap(),
                ServiceMode::Standalone,
            )
            .unwrap();
            Self {
                dir,
                hub,
                identity: HostIdentity::generate(),
            }
        }

        fn compose(&self, profile: &StandaloneServerConfig) -> TransportStart {
            super::compose(
                &self.hub,
                &self.identity,
                profile,
                &Arc::new(Diagnostics::new()),
                &Arc::new(HubMetrics::new()),
            )
        }
    }

    fn profile(access_origin: &str, ws_url: &str) -> StandaloneServerConfig {
        StandaloneServerConfig {
            access_origin: access_origin.to_string(),
            ws_url: ws_url.to_string(),
            host_id: "journey-host".to_string(),
            display_name: "Studio".to_string(),
            authority_id: whalerein_hub::authority::standalone_authority_id(access_origin),
            relay_credential: "relay-credential".to_string(),
            ca_pem_path: None,
        }
    }

    #[test]
    fn an_http_profile_composes_the_host_bearer_without_tls() {
        let fixture = Fixture::new();
        let start = fixture.compose(&profile(
            "http://192.168.1.20:8080",
            "ws://192.168.1.20:8080/v1/ws",
        ));
        assert!(start.error.is_none(), "{:?}", start.error);
        let config = start.config.expect("configured transport");
        assert_eq!(config.username, "host:journey-host");
        assert_eq!(config.password, "relay-credential");
        assert_eq!(config.endpoint_url(), "ws://192.168.1.20:8080/v1/ws");
        assert!(start.router.is_some());
    }

    #[test]
    fn an_https_profile_trusts_the_persisted_ca_bundle() {
        let fixture = Fixture::new();
        let ca = service::save_standalone_ca(fixture.dir.path(), TEST_CA_PEM).unwrap();
        let mut secure = profile(
            "https://access.example.test",
            "wss://access.example.test/v1/ws",
        );
        secure.ca_pem_path = Some(ca);
        let start = fixture.compose(&secure);
        assert!(start.error.is_none(), "{:?}", start.error);
        let config = start.config.expect("configured transport");
        assert_eq!(config.port, 443);
        assert!(config.tls.is_some());
    }

    #[test]
    fn an_https_deployment_never_accepts_a_plaintext_relay() {
        let fixture = Fixture::new();
        let start = fixture.compose(&profile(
            "https://access.example.test",
            "ws://access.example.test/v1/ws",
        ));
        assert_eq!(
            start.error.as_deref(),
            Some("The self-hosted server uses HTTPS but advertised a plaintext relay.")
        );
    }

    #[test]
    fn a_tampered_authority_or_missing_credential_is_refused() {
        let fixture = Fixture::new();
        let mut tampered = profile(
            "https://access.example.test",
            "wss://access.example.test/v1/ws",
        );
        tampered.authority_id =
            "0000000000000000000000000000000000000000000000000000000000000000".to_string();
        assert_eq!(
            fixture.compose(&tampered).error.as_deref(),
            Some("The self-hosted server configuration does not match its authority.")
        );

        let mut missing = profile(
            "https://access.example.test",
            "wss://access.example.test/v1/ws",
        );
        missing.relay_credential = "   ".to_string();
        assert_eq!(
            fixture.compose(&missing).error.as_deref(),
            Some("The self-hosted server configuration has no relay credential.")
        );

        let mut bad_host = profile("http://192.168.1.20:8080", "ws://192.168.1.20:8080/v1/ws");
        bad_host.host_id = "invalid:host".to_string();
        assert_eq!(
            fixture.compose(&bad_host).error.as_deref(),
            Some("The self-hosted server Host id is not routable.")
        );
    }

    #[test]
    fn endpoint_derivation_reports_the_exact_websocket_values() {
        let endpoint = endpoint(&profile(
            "http://192.168.1.20:8080",
            "ws://192.168.1.20:8080/v1/ws",
        ))
        .unwrap();
        assert_eq!(
            endpoint,
            StandaloneEndpoint {
                host: "192.168.1.20".to_string(),
                port: 8080,
                path: "/v1/ws".to_string(),
                secure: false,
                host_id: "journey-host".to_string(),
            }
        );
    }
}
