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
    installation_id: &str,
    diagnostics: &Arc<Diagnostics>,
    metrics: &Arc<HubMetrics>,
) -> TransportStart {
    let Some(host_id) =
        resolve_host_id(std::env::var("WHALEREIN_HUB_HOST_ID").ok(), installation_id)
    else {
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
            let Ok(broker) = std::env::var("WHALEREIN_HUB_MQTT") else {
                return TransportStart::idle();
            };
            let Some((host, port)) = broker.rsplit_once(':') else {
                return TransportStart::failed("WHALEREIN_HUB_MQTT must be host:port");
            };
            let Ok(port) = port.parse::<u16>() else {
                return TransportStart::failed("WHALEREIN_HUB_MQTT port is invalid");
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
fn resolve_host_id(env_host_id: Option<String>, installation_id: &str) -> Option<String> {
    env_host_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let installation = installation_id.trim();
            (!installation.is_empty()).then(|| installation.to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::resolve_host_id;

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
