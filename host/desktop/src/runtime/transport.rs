//! Relay transport composition for the Hub runtime.
//!
//! The tray never prompts for broker values: Cloud enrollment or Standalone
//! setup writes them first. This module turns the selected service and the
//! installation identity into a configured [`HostRouter`] plus an unstarted
//! MQTT task. The runtime owns the task, so the tray state has no transport
//! fields and never parses an endpoint.

use std::sync::Arc;

use tokio::sync::watch;
use whalerein_hub::cloud::BrokerCredential;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::Hub;

use crate::state;

/// Everything the runtime needs to start the relay loop once.
pub(super) struct TransportStart {
    pub router: Option<Arc<HostRouter>>,
    pub shutdown: Option<watch::Sender<bool>>,
    pub receiver: Option<watch::Receiver<bool>>,
    pub config: Option<MqttConfig>,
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
/// until Cloud enrollment or Standalone setup supplies broker values.
pub(super) fn start(
    hub: &Arc<Hub>,
    identity: &HostIdentity,
    cloud: Option<&BrokerCredential>,
    standalone_relay: Option<&str>,
    installation_id: &str,
    diagnostics: &Arc<Diagnostics>,
    metrics: &Arc<HubMetrics>,
) -> TransportStart {
    let host_override = cloud
        .is_none()
        .then(|| std::env::var("WHALEREIN_HUB_HOST_ID").ok())
        .flatten();
    let Some(host_id) = resolve_host_id(host_override, installation_id) else {
        return TransportStart::idle();
    };
    let (host, port, username, password, access, secure) = match cloud {
        Some(credential) => {
            let (secure, rest) = if let Some(rest) = credential.mqtt_url.strip_prefix("mqtts://") {
                (true, rest)
            } else if let Some(rest) = credential.mqtt_url.strip_prefix("mqtt://") {
                (false, rest)
            } else {
                return TransportStart::failed("Cloud MQTT URL must be mqtt:// or mqtts://");
            };
            let authority = rest.trim_end_matches('/');
            let (host, port) = match authority.rsplit_once(':') {
                Some((host, port)) => match port.parse::<u16>() {
                    Ok(port) => (host.to_string(), port),
                    Err(_) => return TransportStart::failed("Cloud MQTT port is invalid"),
                },
                None => (authority.to_string(), if secure { 8883 } else { 1883 }),
            };
            (
                host,
                port,
                credential.username.clone(),
                credential.password.clone(),
                Some(credential.access_origin.clone()),
                secure,
            )
        }
        None => {
            let Some(broker) = standalone_relay else {
                return TransportStart::idle();
            };
            let (host, port) = match crate::service::split_relay(broker) {
                Ok(endpoint) => endpoint,
                Err(error) => return TransportStart::failed(error),
            };
            (
                host.to_string(),
                port,
                std::env::var("WHALEREIN_HUB_MQTT_USER")
                    .unwrap_or_else(|_| format!("host:{host_id}")),
                std::env::var("WHALEREIN_HUB_MQTT_PASSWORD").unwrap_or_default(),
                std::env::var("WHALEREIN_HUB_ACCESS").ok(),
                false,
            )
        }
    };
    let ca_path = std::env::var_os("WHALEREIN_HUB_MQTT_CA");
    let tls = match (secure, ca_path) {
        (secure, Some(path)) => match std::fs::read(path) {
            Ok(ca) if secure => Some(mqtt::tls_with_ca_alpn(ca, Some(vec![b"mqtt".to_vec()]))),
            Ok(ca) => Some(mqtt::tls_with_ca(ca)),
            Err(_) => return TransportStart::failed("Could not read the configured MQTT CA"),
        },
        (true, None) => match mqtt::tls_with_native_roots_alpn() {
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
                return TransportStart::failed(format!("Cloud route generation failed: {error}"))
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
    let config = MqttConfig {
        host,
        port,
        client_id: format!("whalerein-host-{host_id}"),
        username,
        password,
        keep_alive: std::time::Duration::from_secs(30),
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

/// Resolve the MQTT Host id: an explicit environment override wins, otherwise
/// the installation id used by Cloud enrollment is the Host id.
pub(crate) fn resolve_host_id(
    env_host_id: Option<String>,
    installation_id: &str,
) -> Option<String> {
    env_host_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let installation = installation_id.trim();
            (!installation.is_empty()).then(|| installation.to_string())
        })
}

#[cfg(test)]
pub(super) fn transport_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{resolve_host_id, TransportStart};
    use std::sync::Arc;

    use whalerein_hub::cloud::BrokerCredential;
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
            cloud: Option<&BrokerCredential>,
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

    fn credential() -> BrokerCredential {
        BrokerCredential {
            mqtt_url: "mqtt://127.0.0.1:1883".to_string(),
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
    fn invalid_relay_and_mqtt_values_are_reported() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let start = fixture.start(None, Some("not-an-address"), "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Enter a relay address as hostname:port.")
        );

        let mut bad_scheme = credential();
        bad_scheme.mqtt_url = "http://broker".to_string();
        let start = fixture.start(Some(&bad_scheme), None, "transport-test");
        assert_eq!(
            start.error.as_deref(),
            Some("Cloud MQTT URL must be mqtt:// or mqtts://")
        );

        let mut bad_port = credential();
        bad_port.mqtt_url = "mqtt://broker:not-a-port".to_string();
        let start = fixture.start(Some(&bad_port), None, "transport-test");
        assert_eq!(start.error.as_deref(), Some("Cloud MQTT port is invalid"));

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
        std::env::set_var("WHALEREIN_HUB_MQTT_USER", "env-user");
        std::env::set_var("WHALEREIN_HUB_MQTT_PASSWORD", "env-password");
        std::env::set_var("WHALEREIN_HUB_ACCESS", "https://access.example.test");
        std::env::set_var("WHALEREIN_HUB_HOST_ID", "  pinned-host  ");
        let fixture = Fixture::new();
        let start = fixture.start(None, Some("127.0.0.1:1883"), "transport-test");
        std::env::remove_var("WHALEREIN_HUB_MQTT_USER");
        std::env::remove_var("WHALEREIN_HUB_MQTT_PASSWORD");
        std::env::remove_var("WHALEREIN_HUB_ACCESS");
        std::env::remove_var("WHALEREIN_HUB_HOST_ID");
        let config = start.config.expect("configured relay");
        assert_eq!(config.username, "env-user");
        assert_eq!(config.password, "env-password");
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 1883);
        assert_eq!(config.client_id, "whalerein-host-pinned-host");
        assert!(config.tls.is_none());
    }

    #[test]
    fn cloud_transport_records_route_generation_and_secure_defaults() {
        let _guard = super::transport_env_lock();
        let fixture = Fixture::new();
        let start = fixture.start(Some(&credential()), None, "transport-test");
        let config = start.config.expect("configured cloud relay");
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 1883);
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

        // A secure URL without an explicit port uses 8883 and native roots.
        let mut secure = credential();
        secure.mqtt_url = "mqtts://127.0.0.1".to_string();
        let start = fixture.start(Some(&secure), None, "transport-test");
        let config = start.config.expect("secure relay");
        assert_eq!(config.port, 8883);
        assert!(config.tls.is_some());
    }

    #[test]
    fn a_missing_cloud_ca_is_reported_before_any_connection() {
        let _guard = super::transport_env_lock();
        let missing = std::env::temp_dir().join("whalerein-missing-mqtt-ca.pem");
        let _ = std::fs::remove_file(&missing);
        std::env::set_var("WHALEREIN_HUB_MQTT_CA", &missing);
        let fixture = Fixture::new();
        let mut secure = credential();
        secure.mqtt_url = "mqtts://127.0.0.1:8883".to_string();
        let start = fixture.start(Some(&secure), None, "transport-test");
        std::env::remove_var("WHALEREIN_HUB_MQTT_CA");
        assert_eq!(
            start.error.as_deref(),
            Some("Could not read the configured MQTT CA")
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
    }
}
