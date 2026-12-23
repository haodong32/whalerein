//! Relay transport composition for the Hub runtime.
//!
//! The tray never prompts for relay values: Cloud enrollment or Standalone
//! setup writes them first. This module turns the selected service and the
//! installation identity into a configured [`HostRouter`] plus an unstarted
//! WebSocket task. The runtime owns the task, so the tray state has no transport
//! fields and never parses an endpoint.

use std::sync::Arc;

use tokio::sync::watch;
use whalerein_hub::cloud::RelayCredential;
use whalerein_hub::http_url::valid_routing_host_id;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, WsConfig};
use whalerein_hub::Hub;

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
    fn idle() -> Self {
        Self {
            router: None,
            shutdown: None,
            receiver: None,
            config: None,
            error: None,
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::idle()
        }
    }
}

/// Build the relay transport for the selected service.
///
/// Missing provisioning is not an error: the Host serves local windows only
/// until Cloud enrollment or Standalone setup supplies relay values.
pub(super) fn start(
    hub: &Arc<Hub>,
    identity: &HostIdentity,
    cloud: Option<&RelayCredential>,
    standalone_relay: Option<&str>,
    installation_id: &str,
    diagnostics: &Arc<Diagnostics>,
    metrics: &Arc<HubMetrics>,
) -> TransportStart {
    let host_override = cloud
        .is_none()
        .then(|| std::env::var("WHALEREIN_HUB_HOST_ID").ok())
        .flatten();
    let invalid_override = host_override
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let Some(host_id) = resolve_host_id(host_override, installation_id) else {
        if invalid_override {
            return TransportStart::failed("WHALEREIN_HUB_HOST_ID is not a valid routable Host id");
        }
        return TransportStart::idle();
    };
    let (host, port, path, username, password, access, secure) = match cloud {
        Some(credential) => {
            let (host, port, path, secure) =
                match parse_websocket_endpoint(&credential.ws_url, "Cloud") {
                    Ok(endpoint) => endpoint,
                    Err(error) => return TransportStart::failed(error),
                };
            (
                host,
                port,
                path,
                credential.username.clone(),
                credential.password.clone(),
                Some(credential.access_origin.clone()),
                secure,
            )
        }
        None => {
            let Some(relay) = standalone_relay else {
                return TransportStart::idle();
            };
            let relay = relay.trim();
            let (host, port, path, secure) = if relay.contains("://") {
                match parse_websocket_endpoint(relay, "Standalone") {
                    Ok(endpoint) => endpoint,
                    Err(error) => return TransportStart::failed(error),
                }
            } else {
                let (host, port) = match crate::service::split_relay(relay) {
                    Ok(endpoint) => endpoint,
                    Err(error) => return TransportStart::failed(error),
                };
                // `split_relay` returns a bare host, while `WsConfig` builds
                // the dial URL by formatting the host as a URL authority.
                // IPv6 literals need their brackets restored or the dial URL
                // (`ws://::1:8443/v1/ws`) is unparseable and the relay never
                // connects even though validation accepted the address.
                let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
                    format!("[{host}]")
                } else {
                    host.to_string()
                };
                (host, port, "/v1/ws".to_string(), false)
            };
            (
                host,
                port,
                path,
                std::env::var("WHALEREIN_HUB_WS_USER")
                    .unwrap_or_else(|_| format!("host:{host_id}")),
                std::env::var("WHALEREIN_HUB_WS_PASSWORD").unwrap_or_default(),
                std::env::var("WHALEREIN_HUB_ACCESS").ok(),
                secure,
            )
        }
    };
    let ca_path = std::env::var_os("WHALEREIN_HUB_WS_CA");
    let tls = match (secure, ca_path) {
        (secure, Some(path)) => match std::fs::read(path) {
            Ok(ca) if secure => Some(ws::tls_with_ca_alpn(ca, Some(vec![b"http/1.1".to_vec()]))),
            Ok(ca) => Some(ws::tls_with_ca(ca)),
            Err(_) => return TransportStart::failed("Could not read the configured relay CA"),
        },
        (true, None) => match ws::tls_with_native_roots_alpn() {
            Ok(transport) => Some(transport),
            Err(error) => return TransportStart::failed(error),
        },
        (false, None) => None,
    };
    let router = HostRouter::new(Arc::clone(hub), &host_id, identity.clone());
    // The runtime owns the process diagnostics ring and metrics; the router
    // only reads them, so `/debug/state`, `/metrics` and the Host snapshot
    // report the same errors and Cloud counters.
    router.set_diagnostics(Arc::clone(diagnostics));
    router.set_hub_metrics(Arc::clone(metrics));
    if let Some(credential) = cloud {
        let Some(authority_key) = credential.authority_verification_key() else {
            return TransportStart::failed(
                "Cloud enrollment did not contain a valid authority key",
            );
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
    }
    if let Some(url) = access {
        router.set_access(whalerein_hub::transport::access::AccessClient::new(url));
    }
    let config = WsConfig {
        host,
        port,
        path,
        username,
        password,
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

/// Parse one `ws://` or `wss://` endpoint. A missing path uses the canonical
/// `/v1/ws`; a missing port uses the scheme default.
pub(super) fn parse_websocket_endpoint(
    value: &str,
    label: &str,
) -> Result<(String, u16, String, bool), String> {
    let parsed = whalerein_endpoint::parse_websocket_url(value)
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
fn endpoint_error(label: &str, error: whalerein_endpoint::EndpointError) -> String {
    use whalerein_endpoint::EndpointError;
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
        | EndpointError::NotAnOrigin => format!("{label} WebSocket URL is invalid"),
    }
}

/// Resolve the WebSocket Host id: an explicit environment override wins, otherwise
/// the installation id used by Cloud enrollment is the Host id.
pub(crate) fn resolve_host_id(
    env_host_id: Option<String>,
    installation_id: &str,
) -> Option<String> {
    let selected = env_host_id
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
pub(super) fn transport_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{parse_websocket_endpoint, resolve_host_id, TransportStart};
    use std::sync::Arc;

    use whalerein_hub::cloud::RelayCredential;
    use whalerein_hub::observe::metrics::HubMetrics;
    use whalerein_hub::observe::Diagnostics;
    use whalerein_hub::transport::crypto::HostIdentity;
    use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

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
            relay: Option<&str>,
            installation: &str,
        ) -> TransportStart {
            super::start(
                &self.hub,
                &self.identity,
                cloud,
                relay,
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
        // Plaintext WebSocket outside loopback is rejected like plain HTTP.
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
    fn transport_start_reports_cloud_and_relay_configuration_failures() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let mut invalid = credential();
        invalid.ws_url = "not a url".to_string();
        let start = fixture.start(Some(&invalid), None, "install");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud WebSocket URL is invalid")
        );

        std::env::set_var("WHALEREIN_HUB_WS_CA", "/nonexistent/whalerein-ca.pem");
        let missing = fixture.start(None, Some("wss://relay.example.test"), "install");
        std::env::remove_var("WHALEREIN_HUB_WS_CA");
        assert_eq!(
            missing.error.as_deref(),
            Some("Could not read the configured relay CA")
        );
    }

    #[test]
    fn transport_start_accepts_a_configured_ca_bundle() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let ca = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            ca.path(),
            b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        std::env::set_var("WHALEREIN_HUB_WS_CA", ca.path());
        let secure = fixture.start(None, Some("wss://relay.example.test"), "install");
        let plain = fixture.start(None, Some("ws://127.0.0.1:8443"), "install");
        std::env::remove_var("WHALEREIN_HUB_WS_CA");
        assert!(secure.error.is_none(), "{:?}", secure.error);
        assert!(secure.config.unwrap().tls.is_some());
        assert!(plain.error.is_none(), "{:?}", plain.error);
        assert!(plain.config.unwrap().tls.is_some());
    }

    #[test]
    fn transport_start_dials_a_bare_ipv6_relay_as_a_valid_websocket_url() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let start = fixture.start(None, Some("[::1]:8443"), "install");
        assert!(start.error.is_none(), "{:?}", start.error);
        let config = start.config.expect("bare IPv6 relay composes a transport");
        let endpoint = config.endpoint_url();
        assert_eq!(endpoint, "ws://[::1]:8443/v1/ws");
        assert!(
            whalerein_endpoint::parse_websocket_url(&endpoint).is_ok(),
            "the bare IPv6 relay must dial a parseable endpoint: {endpoint}"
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
    fn standalone_transport_is_idle_without_a_relay() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let start = fixture.start(None, None, "transport-test");
        assert!(start.router.is_none());
        assert!(start.config.is_none());
        assert!(start.error.is_none());
        // No host id and no installation id also stays idle.
        let start = fixture.start(None, None, "   ");
        assert!(start.router.is_none());
    }

    #[test]
    fn invalid_relay_and_ws_values_are_reported() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let start = fixture.start(None, Some("not-an-address"), "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Enter a relay address as hostname:port.")
        );

        let mut bad_scheme = credential();
        bad_scheme.ws_url = "http://relay".to_string();
        let start = fixture.start(Some(&bad_scheme), None, "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud WebSocket URL must be ws:// or wss://")
        );

        let mut bad_port = credential();
        bad_port.ws_url = "ws://relay:not-a-port".to_string();
        let start = fixture.start(Some(&bad_port), None, "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud WebSocket port is invalid")
        );

        let mut bad_key = credential();
        bad_key.authority_public_key = "short".to_string();
        let start = fixture.start(Some(&bad_key), None, "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud enrollment did not contain a valid authority key")
        );
    }

    #[test]
    fn standalone_transport_reads_environment_credentials() {
        let _env_guard = crate::test_support::env_lock();
        let _guard = super::transport_env_lock();
        std::env::set_var("WHALEREIN_HUB_WS_USER", "env-user");
        std::env::set_var("WHALEREIN_HUB_WS_PASSWORD", "env-password");
        std::env::set_var("WHALEREIN_HUB_ACCESS", "https://access.example.test");
        std::env::set_var("WHALEREIN_HUB_HOST_ID", "  pinned-host  ");
        let fixture = Fixture::new();
        let start = fixture.start(None, Some("127.0.0.1:8443"), "transport-test");
        std::env::remove_var("WHALEREIN_HUB_WS_USER");
        std::env::remove_var("WHALEREIN_HUB_WS_PASSWORD");
        std::env::remove_var("WHALEREIN_HUB_ACCESS");
        std::env::remove_var("WHALEREIN_HUB_HOST_ID");
        let config = start.config.expect("configured relay");
        assert_eq!(config.username, "env-user");
        assert_eq!(config.password, "env-password");
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 8443);
        assert!(config.tls.is_none());
    }

    #[test]
    fn standalone_transport_rejects_an_invalid_host_id_override() {
        let _env_guard = crate::test_support::env_lock();
        let _guard = super::transport_env_lock();
        std::env::set_var("WHALEREIN_HUB_HOST_ID", "invalid:host");
        let fixture = Fixture::new();
        let start = fixture.start(None, Some("127.0.0.1:8443"), "transport-test");
        std::env::remove_var("WHALEREIN_HUB_HOST_ID");
        assert!(
            start.config.is_none(),
            "an invalid override must not compose a transport"
        );
        assert!(
            start
                .error
                .as_deref()
                .is_some_and(|error| error.contains("WHALEREIN_HUB_HOST_ID")),
            "an invalid override must fail visibly instead of idling: {:?}",
            start.error
        );
    }

    #[test]
    fn standalone_transport_accepts_a_full_websocket_url() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let start = fixture.start(
            None,
            Some("wss://access.example.test/v1/ws"),
            "transport-test",
        );
        let config = start.config.expect("configured standalone relay");
        assert_eq!(config.host, "access.example.test");
        assert_eq!(config.port, 443);
        assert_eq!(config.path, "/v1/ws");
        assert!(
            config.tls.is_some(),
            "wss must enable TLS with the platform roots"
        );
    }

    #[test]
    fn cloud_transport_records_route_generation_and_secure_defaults() {
        let _guard = super::transport_env_lock();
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
    fn cloud_transport_reports_a_corrupt_route_generation_counter() {
        let _guard = super::transport_env_lock();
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
    fn a_missing_cloud_ca_is_reported_before_any_connection() {
        let _guard = super::transport_env_lock();
        let missing = std::env::temp_dir().join("whalerein-missing-ws-ca.pem");
        let _ = std::fs::remove_file(&missing);
        std::env::set_var("WHALEREIN_HUB_WS_CA", &missing);
        let fixture = Fixture::new();
        let mut secure = credential();
        secure.ws_url = "wss://127.0.0.1:443".to_string();
        let start = fixture.start(Some(&secure), None, "transport-test");
        std::env::remove_var("WHALEREIN_HUB_WS_CA");
        assert_eq!(
            start.error.as_deref(),
            Some("Could not read the configured relay CA")
        );
    }

    #[test]
    fn transport_host_id_falls_back_to_installation_id() {
        assert_eq!(
            resolve_host_id(Some("env-host".to_string()), "installation-host"),
            Some("env-host".to_string())
        );
        assert_eq!(
            resolve_host_id(Some(" env-host ".to_string()), "installation-host"),
            Some("env-host".to_string())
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
