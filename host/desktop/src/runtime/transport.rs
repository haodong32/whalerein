//! Relay transport composition for the Hub runtime.
//!
//! The tray never prompts for relay values: Cloud enrollment writes the
//! credential file and a self-hosted enrollment writes the explicit
//! [`StandaloneServerConfig`]. This module turns the selected service profile
//! into a configured [`HostRouter`] plus an unstarted WebSocket task. The
//! runtime owns the task, so the tray state has no transport fields and never
//! parses an endpoint.
//!
//! No transport value is read from the process environment. The Cloud path
//! consumes the enrolled credential; the Standalone path consumes the persisted
//! profile through [`super::standalone_journey`].

use std::sync::Arc;

use tokio::sync::watch;
use whalerein_endpoint::{EndpointError, TransportSecurityPolicy};
use whalerein_hub::cloud::RelayCredential;
use whalerein_hub::http_url::valid_routing_host_id;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, WsConfig};
use whalerein_hub::Hub;

use crate::service::{self, StandaloneServerConfig};
use crate::state;

/// Everything the runtime needs to start the relay loop once.
pub(super) struct TransportStart {
    pub router: Option<Arc<HostRouter>>,
    pub shutdown: Option<watch::Sender<bool>>,
    pub receiver: Option<watch::Receiver<bool>>,
    pub config: Option<WsConfig>,
    pub error: Option<String>,
}

impl TransportStart {
    pub(super) fn idle() -> Self {
        Self {
            router: None,
            shutdown: None,
            receiver: None,
            config: None,
            error: None,
        }
    }

    pub(super) fn failed(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::idle()
        }
    }
}

/// Build the relay transport for the selected service.
///
/// Missing provisioning is not an error: the Host serves local windows only
/// until Cloud enrollment or a self-hosted enrollment supplies relay values.
pub(super) fn start(
    hub: &Arc<Hub>,
    identity: &HostIdentity,
    cloud: Option<&RelayCredential>,
    standalone: Option<&StandaloneServerConfig>,
    installation_id: &str,
    diagnostics: &Arc<Diagnostics>,
    metrics: &Arc<HubMetrics>,
) -> TransportStart {
    if let Some(credential) = cloud {
        return cloud_transport(
            hub,
            identity,
            credential,
            installation_id,
            diagnostics,
            metrics,
        );
    }
    match standalone {
        Some(profile) => {
            super::standalone_journey::compose(hub, identity, profile, diagnostics, metrics)
        }
        None => TransportStart::idle(),
    }
}

/// The Cloud relay transport: one enrolled credential, strict `wss`.
fn cloud_transport(
    hub: &Arc<Hub>,
    identity: &HostIdentity,
    credential: &RelayCredential,
    installation_id: &str,
    diagnostics: &Arc<Diagnostics>,
    metrics: &Arc<HubMetrics>,
) -> TransportStart {
    let Some(host_id) = resolve_host_id(None, installation_id) else {
        return TransportStart::failed("The installation id is not a valid routable Host id");
    };
    let (host, port, path, secure) = match parse_websocket_endpoint(&credential.ws_url, "Cloud") {
        Ok(endpoint) => endpoint,
        Err(error) => return TransportStart::failed(error),
    };
    let tls = match secure {
        true => match ws::tls_with_native_roots_alpn() {
            Ok(transport) => Some(transport),
            Err(error) => return TransportStart::failed(error),
        },
        false => None,
    };
    let router = HostRouter::new(Arc::clone(hub), &host_id, identity.clone());
    // `HostReady` carries the Host-owned directory metadata that Access exposes
    // to pairing previews and the Cloud Host directory. A Cloud Hub has no
    // persisted profile name (enrollment reported `host_name()`), so report
    // this machine and OS instead of leaving the legacy environment fallback
    // empty; the Standalone composition projects its bound profile the same way.
    router.set_host_directory(service::host_name(), service::os_family());
    // The runtime owns the process diagnostics ring and metrics; the router
    // only reads them, so `/debug/state`, `/metrics` and the Host snapshot
    // report the same errors and Cloud counters.
    router.set_diagnostics(Arc::clone(diagnostics));
    router.set_hub_metrics(Arc::clone(metrics));
    let Some(authority_key) = credential.authority_verification_key() else {
        return TransportStart::failed("Cloud enrollment did not contain a valid authority key");
    };
    router.set_authority_public_key(authority_key);
    let generation = match state::next_route_generation(&hub.config().state_dir) {
        Ok(generation) => generation,
        Err(error) => {
            return TransportStart::failed(format!("Cloud route generation failed: {error}"));
        }
    };
    router.set_cloud_route(whalerein_hub::transport::router::CloudRoute {
        service: credential.service.clone(),
        environment: credential.environment.clone(),
        node_id: credential.node_id.clone(),
        incarnation: credential.incarnation.clone(),
        generation,
        workspace_id: credential.workspace_id.clone(),
        issuer: credential.issuer.clone(),
        audience: credential.access_origin.clone(),
    });
    router.set_access(whalerein_hub::transport::access::AccessClient::new(
        &credential.access_origin,
    ));
    // Cloud mode owns the remote alert loop: the Host detects managed session
    // transitions in the background and publishes desensitized signals to
    // Access even when no Device watch is open. Standalone mode never enables
    // it because it has no Cloud push gateway.
    router.enable_session_alerts();
    let config = WsConfig {
        host,
        port,
        path,
        username: credential.username.clone(),
        password: credential.password.clone(),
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

/// Parse one Cloud `ws://` or `wss://` endpoint (strict: plaintext only on
/// loopback). A missing path uses the canonical `/v1/ws`; a missing port uses
/// the scheme default.
pub(super) fn parse_websocket_endpoint(
    value: &str,
    label: &str,
) -> Result<(String, u16, String, bool), String> {
    parse_websocket_endpoint_with_policy(value, label, TransportSecurityPolicy::StrictHttps)
}

/// Parse one WebSocket endpoint under an explicit transport policy.
pub(super) fn parse_websocket_endpoint_with_policy(
    value: &str,
    label: &str,
    policy: TransportSecurityPolicy,
) -> Result<(String, u16, String, bool), String> {
    let parsed = whalerein_endpoint::parse_websocket_url_with_policy(value, policy)
        .map_err(|error| endpoint_error(label, error))?;
    let secure = parsed.scheme() == "wss";
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| format!("{label} WebSocket URL is missing a host"))?;
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if secure { 443 } else { 80 });
    let path = match parsed.path() {
        "" | "/" => "/v1/ws".to_string(),
        other => other.to_string(),
    };
    Ok((host.to_string(), port, path, secure))
}

/// Map one shared endpoint rejection into the desktop transport message.
fn endpoint_error(label: &str, error: EndpointError) -> String {
    match error {
        EndpointError::InvalidPort | EndpointError::ZeroPort => {
            format!("{label} WebSocket port is invalid")
        }
        EndpointError::Credentials => {
            format!("{label} WebSocket URL must not contain credentials")
        }
        EndpointError::UnsupportedScheme => {
            format!("{label} WebSocket URL must be ws:// or wss://")
        }
        EndpointError::MissingAuthority | EndpointError::MissingHost => {
            format!("{label} WebSocket URL is missing a host")
        }
        EndpointError::MissingScheme
        | EndpointError::Control
        | EndpointError::Invalid
        | EndpointError::Insecure
        | EndpointError::InsecureDowngrade
        | EndpointError::NotAnOrigin => format!("{label} WebSocket URL is invalid"),
    }
}

/// Resolve the WebSocket Host id: an explicit profile value wins, otherwise the
/// installation id used by Cloud enrollment is the Host id.
pub(crate) fn resolve_host_id(
    explicit_host_id: Option<String>,
    installation_id: &str,
) -> Option<String> {
    let selected = explicit_host_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let installation = installation_id.trim();
            (!installation.is_empty()).then(|| installation.to_string())
        })?;
    // Refuse an unroutable override instead of falling back to another Host
    // identity: a Host id must be accepted by Access everywhere or nowhere.
    valid_routing_host_id(&selected).then_some(selected)
}

#[cfg(test)]
mod tests {
    use super::{parse_websocket_endpoint, parse_websocket_endpoint_with_policy, resolve_host_id};
    use std::sync::Arc;

    use whalerein_endpoint::TransportSecurityPolicy;
    use whalerein_hub::cloud::RelayCredential;
    use whalerein_hub::observe::metrics::HubMetrics;
    use whalerein_hub::observe::Diagnostics;
    use whalerein_hub::transport::crypto::HostIdentity;
    use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

    use crate::service::StandaloneServerConfig;

    struct Fixture {
        _dir: tempfile::TempDir,
        hub: Arc<Hub>,
        identity: HostIdentity,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let hub = Hub::open(HubConfig::new(dir.path().join("host"))).unwrap();
            hub.set_authority(
                AuthorityId::standalone("transport-test").unwrap(),
                ServiceMode::Standalone,
            )
            .unwrap();
            Self {
                _dir: dir,
                hub,
                identity: HostIdentity::generate(),
            }
        }

        fn start(
            &self,
            cloud: Option<&RelayCredential>,
            standalone: Option<&StandaloneServerConfig>,
            installation: &str,
        ) -> super::TransportStart {
            super::start(
                &self.hub,
                &self.identity,
                cloud,
                standalone,
                installation,
                &Arc::new(Diagnostics::new()),
                &Arc::new(HubMetrics::new()),
            )
        }
    }

    /// Thirty-two zero bytes in standard base64.
    const VALID_AUTHORITY_KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    #[test]
    fn websocket_endpoint_rejects_embedded_credentials() {
        for value in [
            "ws://fixture-user:fixture-password@relay.example.test/v1/ws",
            "wss://fixture-user@relay.example.test/v1/ws",
        ] {
            assert!(
                parse_websocket_endpoint(value, "Cloud").is_err(),
                "embedded credentials must be rejected: {value}"
            );
        }
        let (host, port, path, secure) =
            parse_websocket_endpoint("wss://relay.example.test/v1/ws", "Cloud").unwrap();
        assert_eq!(
            (host.as_str(), port, path.as_str(), secure),
            ("relay.example.test", 443, "/v1/ws", true)
        );
    }

    #[test]
    fn websocket_endpoint_rejects_unusable_urls_and_defaults_ports() {
        assert_eq!(
            parse_websocket_endpoint("not a url", "Cloud").unwrap_err(),
            "Cloud WebSocket URL is invalid"
        );
        assert_eq!(
            parse_websocket_endpoint("https://relay.example.test", "Cloud").unwrap_err(),
            "Cloud WebSocket URL must be ws:// or wss://"
        );
        assert_eq!(
            parse_websocket_endpoint("wss://relay.example.test:65536", "Cloud").unwrap_err(),
            "Cloud WebSocket port is invalid"
        );
        assert_eq!(
            parse_websocket_endpoint("ws://127.0.0.1", "Standalone").unwrap(),
            ("127.0.0.1".to_string(), 80, "/v1/ws".to_string(), false)
        );
        // Plaintext WebSocket outside loopback is rejected for Cloud.
        assert_eq!(
            parse_websocket_endpoint("ws://relay.example.test", "Standalone").unwrap_err(),
            "Standalone WebSocket URL is invalid"
        );
        assert_eq!(
            parse_websocket_endpoint("wss://relay.example.test", "Standalone").unwrap(),
            (
                "relay.example.test".to_string(),
                443,
                "/v1/ws".to_string(),
                true
            )
        );
    }

    #[test]
    fn standalone_policy_accepts_lan_plaintext_websockets() {
        assert_eq!(
            parse_websocket_endpoint_with_policy(
                "ws://192.168.1.20:8080/v1/ws",
                "Standalone",
                TransportSecurityPolicy::StandaloneFlexible
            )
            .unwrap(),
            (
                "192.168.1.20".to_string(),
                8080,
                "/v1/ws".to_string(),
                false
            )
        );
        assert!(parse_websocket_endpoint_with_policy(
            "wss://access.example.test",
            "Standalone",
            TransportSecurityPolicy::StandaloneFlexible
        )
        .is_ok());
    }

    #[test]
    fn transport_start_reports_cloud_configuration_failures() {
        let fixture = Fixture::new();
        let mut invalid = credential();
        invalid.ws_url = "not a url".to_string();
        let start = fixture.start(Some(&invalid), None, "install");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud WebSocket URL is invalid")
        );

        let mut bad_scheme = credential();
        bad_scheme.ws_url = "http://relay".to_string();
        let start = fixture.start(Some(&bad_scheme), None, "install");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud WebSocket URL must be ws:// or wss://")
        );

        let mut bad_port = credential();
        bad_port.ws_url = "ws://relay:not-a-port".to_string();
        let start = fixture.start(Some(&bad_port), None, "install");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud WebSocket port is invalid")
        );

        let mut bad_key = credential();
        bad_key.authority_public_key = "short".to_string();
        let start = fixture.start(Some(&bad_key), None, "install");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud enrollment did not contain a valid authority key")
        );
    }

    #[test]
    fn transport_start_dials_an_ipv6_standalone_relay_as_a_valid_websocket_url() {
        let fixture = Fixture::new();
        let profile = crate::test_support::standalone_profile("ws://[::1]:8443/v1/ws");
        let start = fixture.start(None, Some(&profile), "install");
        assert!(start.error.is_none(), "{:?}", start.error);
        let config = start
            .config
            .expect("IPv6 standalone profile composes a transport");
        let endpoint = config.endpoint_url();
        assert_eq!(endpoint, "ws://[::1]:8443/v1/ws");
        assert!(
            whalerein_endpoint::parse_websocket_url(&endpoint).is_ok(),
            "the IPv6 standalone relay must dial a parseable endpoint: {endpoint}"
        );
    }

    #[test]
    fn websocket_endpoint_rejects_zero_port() {
        assert_eq!(
            parse_websocket_endpoint("wss://relay.example.test:0/v1/ws", "Cloud").unwrap_err(),
            "Cloud WebSocket port is invalid"
        );
        assert_eq!(
            parse_websocket_endpoint("ws://relay.example.test:0", "Standalone").unwrap_err(),
            "Standalone WebSocket port is invalid"
        );
    }

    #[test]
    fn websocket_endpoint_requires_an_explicit_authority() {
        for value in [
            "ws:///relay.example.test/v1/ws",
            "wss:///relay.example.test",
        ] {
            assert_eq!(
                parse_websocket_endpoint(value, "Cloud").unwrap_err(),
                "Cloud WebSocket URL is missing a host",
                "hostless URL was accepted: {value}"
            );
        }
        for value in [
            "ws://\\relay.example.test/v1/ws",
            "ws://relay.example.test\\v1/ws",
        ] {
            assert_eq!(
                parse_websocket_endpoint(value, "Standalone").unwrap_err(),
                "Standalone WebSocket URL is missing a host",
                "backslash authority was accepted: {value}"
            );
        }
    }

    fn credential() -> RelayCredential {
        RelayCredential {
            ws_url: "ws://127.0.0.1:8443".to_string(),
            username: "host".to_string(),
            password: "secret".to_string(),
            node_id: "node".to_string(),
            incarnation: "inc-1".to_string(),
            authority_public_key: VALID_AUTHORITY_KEY.to_string(),
            access_origin: "https://access.example.test".to_string(),
            issuer: "https://login.example.test/oidc".to_string(),
            workspace_id: "workspace".to_string(),
            region: "test".to_string(),
            service: "official-production".to_string(),
            environment: "production".to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "operation".to_string(),
        }
    }

    #[test]
    fn standalone_transport_is_idle_without_a_profile() {
        let fixture = Fixture::new();
        let start = fixture.start(None, None, "transport-test");
        assert!(start.router.is_none());
        assert!(start.config.is_none());
        assert!(start.error.is_none());
    }

    #[test]
    fn a_standalone_profile_composes_the_explicit_host_bearer_and_plaintext_endpoint() {
        let fixture = Fixture::new();
        let profile = crate::test_support::standalone_profile("ws://192.168.1.20:8080/v1/ws");
        let start = fixture.start(None, Some(&profile), "transport-test");
        assert!(start.error.is_none(), "{:?}", start.error);
        let config = start.config.expect("configured standalone relay");
        assert_eq!(config.host, "192.168.1.20");
        assert_eq!(config.port, 8080);
        assert_eq!(config.path, "/v1/ws");
        assert_eq!(config.username, "host:test-installation");
        assert_eq!(config.password, "test-relay-credential");
        assert!(config.tls.is_none(), "ws:// never enables TLS");
        assert!(start.router.is_some());
    }

    #[test]
    fn a_standalone_profile_uses_its_ca_bundle() {
        let fixture = Fixture::new();
        let secure = crate::test_support::standalone_profile("wss://access.example.test/v1/ws");
        let start = fixture.start(None, Some(&secure), "transport-test");
        let config = start.config.expect("configured secure relay");
        assert_eq!(config.port, 443);
        assert!(config.tls.is_some());
    }

    #[test]
    fn a_missing_standalone_ca_is_reported_before_any_connection() {
        let fixture = Fixture::new();
        let mut secure = crate::test_support::standalone_profile("wss://access.example.test/v1/ws");
        secure.ca_pem_path = Some(std::path::PathBuf::from("/nonexistent/whalerein-ca.pem"));
        let start = fixture.start(None, Some(&secure), "transport-test");
        assert!(start.config.is_none());
        assert_eq!(
            start.error.as_deref(),
            Some("Could not read the configured self-hosted CA.")
        );
    }

    #[test]
    fn an_invalid_standalone_profile_fails_visibly() {
        let fixture = Fixture::new();
        let mut invalid_host =
            crate::test_support::standalone_profile("ws://192.168.1.20:8080/v1/ws");
        invalid_host.host_id = "invalid:host".to_string();
        let start = fixture.start(None, Some(&invalid_host), "transport-test");
        assert!(start.config.is_none());
        assert!(
            start
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not routable")),
            "{:?}",
            start.error
        );

        let mut invalid_ws =
            crate::test_support::standalone_profile("ws://192.168.1.20:8080/v1/ws");
        invalid_ws.ws_url = "not a websocket".to_string();
        let start = fixture.start(None, Some(&invalid_ws), "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Standalone WebSocket URL is invalid")
        );

        let mut http_ws = crate::test_support::standalone_profile("ws://192.168.1.20:8080/v1/ws");
        http_ws.ws_url = "https://192.168.1.20:8080/v1/ws".to_string();
        let start = fixture.start(None, Some(&http_ws), "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Standalone WebSocket URL must be ws:// or wss://")
        );
    }

    #[test]
    fn cloud_transport_records_route_generation_and_secure_defaults() {
        let fixture = Fixture::new();
        let start = fixture.start(Some(&credential()), None, "transport-test");
        let config = start.config.expect("configured cloud relay");
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 8443);
        assert!(start.router.is_some());
        let generation = std::fs::read_to_string(
            fixture
                ._dir
                .path()
                .join("host")
                .join("cloud-route-generation"),
        )
        .unwrap();
        assert_eq!(generation, "1\n");
        let _ = fixture.start(Some(&credential()), None, "transport-test");
        let generation = std::fs::read_to_string(
            fixture
                ._dir
                .path()
                .join("host")
                .join("cloud-route-generation"),
        )
        .unwrap();
        assert_eq!(generation, "2\n");

        // A secure URL without an explicit port uses 443 and native roots.
        let mut secure = credential();
        secure.ws_url = "wss://127.0.0.1".to_string();
        let start = fixture.start(Some(&secure), None, "transport-test");
        let config = start.config.expect("secure relay");
        assert_eq!(config.port, 443);
        assert_eq!(config.path, "/v1/ws");
        assert!(config.tls.is_some());

        // Production Access credentials include the /v1/ws path with no port.
        let mut with_path = credential();
        with_path.ws_url = "wss://access.example.test/v1/ws".to_string();
        let start = fixture.start(Some(&with_path), None, "transport-test");
        let config = start.config.expect("secure relay with path");
        assert_eq!(config.host, "access.example.test");
        assert_eq!(config.port, 443);
        assert_eq!(config.path, "/v1/ws");
        assert_eq!(config.endpoint_url(), "wss://access.example.test:443/v1/ws");
    }

    #[test]
    fn cloud_transport_reports_the_local_host_directory() {
        let fixture = Fixture::new();
        let start = fixture.start(Some(&credential()), None, "transport-test");
        let router = start.router.expect("configured cloud relay");
        assert_eq!(
            router.host_directory(),
            (
                crate::service::host_name(),
                crate::service::os_family().to_string()
            ),
            "a Cloud Hub must report this machine's name and OS to the Access directory"
        );
    }

    #[test]
    fn cloud_transport_reports_a_corrupt_route_generation_counter() {
        let fixture = Fixture::new();
        let counter = fixture
            ._dir
            .path()
            .join("host")
            .join("cloud-route-generation");
        std::fs::write(&counter, b"not-a-number").unwrap();
        let start = fixture.start(Some(&credential()), None, "transport-test");
        assert!(start.router.is_none());
        assert!(start.config.is_none());
        assert!(
            start
                .error
                .as_deref()
                .is_some_and(|error| error.contains("route generation")),
            "a corrupt counter must surface a configuration error: {:?}",
            start.error
        );
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap(),
            "not-a-number",
            "a failed transport start must not rewrite the corrupt counter"
        );
    }

    #[test]
    fn transport_host_id_falls_back_to_installation_id() {
        assert_eq!(
            resolve_host_id(Some("profile-host".to_string()), "installation-host"),
            Some("profile-host".to_string())
        );
        assert_eq!(
            resolve_host_id(Some(" profile-host ".to_string()), "installation-host"),
            Some("profile-host".to_string())
        );
        assert_eq!(
            resolve_host_id(Some("   ".to_string()), "installation-host"),
            Some("installation-host".to_string())
        );
        assert_eq!(
            resolve_host_id(None, "installation-host"),
            Some("installation-host".to_string())
        );
        assert_eq!(resolve_host_id(None, "   "), None);
        for invalid in [".", "..", r"a\b", "team:mac", "host+1"] {
            assert_eq!(
                resolve_host_id(Some(invalid.to_string()), "installation-host"),
                None,
                "unroutable override accepted: {invalid:?}"
            );
        }
        assert_eq!(resolve_host_id(None, ".."), None);
        for valid in [
            "studio.example",
            "team?mac",
            "team%20mac",
            "team&mac",
            "team;mac",
        ] {
            assert_eq!(
                resolve_host_id(Some(valid.to_string()), "installation-host"),
                Some(valid.to_string()),
                "routable Host id rejected: {valid:?}"
            );
        }
    }
}
