//! Local end-to-end Host harness for the DSH -> Hub -> Access relay.
//!
//! This example is a *test harness*, not a product entry point. It wires the
//! real Hub store, the DSH adapter, a durable Host identity, the Access HTTP
//! client and the MQTT relay loop together, then prints one or more standalone
//! pairing invitations. It is intentionally environment-driven so it can be
//! started against a disposable Access + Mosquitto + S3 stack without putting
//! credentials, tokens or pairing secrets in a file.
//!
//! ```text
//! WHALEREIN_HUB_STATE_DIR=/tmp/wr-host \
//! WHALEREIN_HUB_HOST_ID=hub-local \
//! WHALEREIN_HUB_HOST_KEY_HEX="$(cat host-key.hex)" \
//! WHALEREIN_HUB_MQTT=127.0.0.1:1883 \
//! WHALEREIN_HUB_MQTT_PASSWORD="$(cat host-broker-token)" \
//! WHALEREIN_HUB_PROVISIONING_TOKEN="$(cat access-admin-token)" \
//! WHALEREIN_HUB_ACCESS=http://127.0.0.1:8080 \
//! WHALEREIN_DSH_HOME=/tmp/wr-dsh-home \
//! WHALEREIN_DSH_BUNDLE=/path/to/repo/host/adapters/dsh/plugin \
//! cargo run -p whalerein-hub-dsh --example relay_host -- --invitations 2
//! ```
//!
//! Required environment:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `WHALEREIN_HUB_STATE_DIR` | Durable Hub state root (created if absent). |
//! | `WHALEREIN_HUB_HOST_ID` | Host identity used by MQTT topics and pairing. |
//! | `WHALEREIN_HUB_MQTT` | Broker `host:port` (TLS is not used by this harness). |
//! | `WHALEREIN_HUB_MQTT_PASSWORD` | Broker credential; empty is allowed by a test broker. |
//! | `WHALEREIN_DSH_HOME` | Isolated DSH home containing the installed bridge plugin. |
//! | `WHALEREIN_DSH_BUNDLE` | Path to `host/adapters/dsh/plugin`. |
//! | `WHALEREIN_HUB_ACCESS` | Access public base URL, for example `http://127.0.0.1:8080`. |
//!
//! Optional environment:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `WHALEREIN_HUB_HOST_KEY_HEX` | 32-byte Host private key as hex; generated when absent. |
//! | `WHALEREIN_HUB_PROVISIONING_TOKEN` | Bearer used only for the Access invitation call. |
//! | `WHALEREIN_DSH_HUB_ID` | Hub id pinned into the DSH bridge; defaults to the Host id. |
//!
//! Output is deliberately line-oriented for scripts:
//!
//! ```text
//! HOST_ID=hub-local
//! FINGERPRINT=<hex>
//! ATTACHED_INSTANCE=<opaque id>
//! PAIRING_URI_0=whalerein://pair?...
//! EXPIRES_AT_0=<unix ms>
//! RELAY_READY=1
//! ```
//!
//! The process runs until SIGINT/SIGTERM. Invitations contain one-time secrets;
//! redirect this output to a private file and delete it with the test stack.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::{AgentAdapter, AuthorityId, Hub, HubConfig, ServiceMode};
use whalerein_hub_dsh::{DshAdapter, DshConfig};

/// Number of invitations to request. Defaults to two so a caller can retry a
/// failed pairing attempt without restarting the whole stack.
fn invitation_count() -> usize {
    std::env::args()
        .skip(1)
        .find_map(|argument| argument.strip_prefix("--invitations=").map(str::to_owned))
        .or_else(|| {
            let mut arguments = std::env::args().skip(1);
            while let Some(argument) = arguments.next() {
                if argument == "--invitations" {
                    return arguments.next();
                }
            }
            None
        })
        .and_then(|value| value.parse().ok())
        .filter(|count| *count > 0)
        .unwrap_or(2)
}

fn required(name: &str) -> Result<String, Box<dyn std::error::Error>> {
    std::env::var(name).map_err(|_| format!("{name} is required").into())
}

fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Load a stable Host identity from hex, or generate one for a disposable run.
///
/// A stable key is important across restarts: the Host public key and the
/// durable attachment cache are both bound to it. Generate one with
/// `openssl rand -hex 32` and keep it outside this repository.
fn host_identity() -> Result<HostIdentity, Box<dyn std::error::Error>> {
    match optional("WHALEREIN_HUB_HOST_KEY_HEX") {
        None => {
            eprintln!("WHALEREIN_HUB_HOST_KEY_HEX is unset; using an ephemeral Host identity");
            Ok(HostIdentity::generate())
        }
        Some(encoded) => {
            let bytes = hex::decode(encoded.trim())?;
            let key: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "WHALEREIN_HUB_HOST_KEY_HEX must be exactly 32 bytes")?;
            Ok(HostIdentity::from_private(key)?)
        }
    }
}

/// Parse the harness' `host:port` broker endpoint without accepting an empty
/// host or a missing port.
fn broker_endpoint(value: &str) -> Result<(String, u16), Box<dyn std::error::Error>> {
    let (host, port) = value
        .rsplit_once(':')
        .ok_or("WHALEREIN_HUB_MQTT must be host:port")?;
    if host.is_empty() {
        return Err("WHALEREIN_HUB_MQTT host is empty".into());
    }
    Ok((host.to_string(), port.parse()?))
}

/// Ask Access for an invitation until the Host is visible to it.
///
/// Access creates the Host row on the first authenticated broker CONNECT, so a
/// freshly started stack can briefly answer `404`. Retrying here keeps the
/// harness deterministic without a fixed sleep.
async fn create_invitation(
    access: &AccessClient,
    host_id: &str,
    identity: &HostIdentity,
) -> Result<whalerein_hub::transport::access::Invitation, Box<dyn std::error::Error>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match access.create_pairing_invitation(host_id, identity).await {
            Ok(invitation) => return Ok(invitation),
            Err(error) if tokio::time::Instant::now() < deadline => {
                eprintln!("invitation not ready yet: {error}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let state = std::env::var("WHALEREIN_HUB_STATE_DIR")
        .unwrap_or_else(|_| "/tmp/whalerein-relay-host".into());
    let host_id = required("WHALEREIN_HUB_HOST_ID")?;
    let (broker_host, broker_port) = broker_endpoint(&required("WHALEREIN_HUB_MQTT")?)?;
    let dsh_home = required("WHALEREIN_DSH_HOME")?;
    let bundle = required("WHALEREIN_DSH_BUNDLE")?;
    let access_url = required("WHALEREIN_HUB_ACCESS")?;
    let dsh_hub_id = std::env::var("WHALEREIN_DSH_HUB_ID").unwrap_or_else(|_| host_id.clone());

    // One Hub owns one authority. A disposable stack is Standalone.
    let hub = Hub::open(HubConfig::new(Path::new(&state).join("host")))?;
    if hub.authority().is_none() {
        hub.set_authority(
            AuthorityId::standalone("relay-example")?,
            ServiceMode::Standalone,
        )?;
    }

    let adapter = Arc::new(DshAdapter::new(
        DshConfig::new(&dsh_hub_id, &bundle).with_dsh_home(&dsh_home),
    )?);
    let candidates = adapter.discover().await?;
    eprintln!("discovered {} DSH candidate(s)", candidates.len());
    for candidate in &candidates {
        eprintln!(
            "  label={:?} live={} install={:?}",
            candidate.label, candidate.live, candidate.install
        );
    }
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.live)
        .ok_or("no live DSH bridge announcement")?
        .clone();

    hub.register_adapter(adapter.clone())?;
    let instance = hub.attach_candidate("dsh", &candidate).await?;
    hub.set_checked(&instance.public_id, true)?;
    let refresh = hub.refresh_inventory(&instance.public_id).await?;
    eprintln!("inventory refreshed: {refresh:?}");

    let identity = host_identity()?;
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        &host_id,
        identity.clone(),
    ));
    let access = AccessClient::new(&access_url);
    router.set_access(access.clone());
    // The harness is the Host runtime here, so it owns the loopback listener.
    // Unset WHALEREIN_HUB_METRICS_ADDR leaves it off; an invalid or public
    // address fails startup instead of silently ignoring the variable.
    let metrics = Arc::new(HubMetrics::new());
    let _metrics_server = router.start_metrics_server(metrics).await?;
    println!("HOST_ID={host_id}");
    println!("FINGERPRINT={}", identity.fingerprint());
    println!("ATTACHED_INSTANCE={}", instance.public_id);

    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let config = MqttConfig {
        host: broker_host,
        port: broker_port,
        client_id: format!("whalerein-host-{host_id}"),
        username: format!("host:{host_id}"),
        password: std::env::var("WHALEREIN_HUB_MQTT_PASSWORD").unwrap_or_default(),
        keep_alive: Duration::from_secs(30),
        tls: None,
    };
    let mqtt_task = tokio::spawn(mqtt::run(router, config, receiver));
    // The MQTT loop connects asynchronously. Invitations retry until Access has
    // observed the Host, so no fixed startup delay is needed here.

    for index in 0..invitation_count() {
        let invitation = create_invitation(&access, &host_id, &identity).await?;
        println!("PAIRING_URI_{index}={}", invitation.pairing_uri);
        println!("EXPIRES_AT_{index}={}", invitation.expires_at_unix_ms);
    }
    println!("RELAY_READY=1");

    wait_for_shutdown().await?;
    let _ = shutdown.send(true);
    // Give the MQTT loop a moment to publish its closing HostReady frame.
    let _ = tokio::time::timeout(Duration::from_secs(2), mqtt_task).await;
    hub.close();
    Ok(())
}

/// Wait for Ctrl-C or, on Unix, SIGTERM (the e2e script uses SIGTERM).
async fn wait_for_shutdown() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }
    Ok(())
}
