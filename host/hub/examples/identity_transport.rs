//! Synthetic Agent for the Linux CLI, Access and Host identity transport case.

use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::{
    AuthorityId, DeviceId, HistoryCursor, HistoryMessage, Hub, HubConfig, NativeSessionId,
    ServiceMode, SourceEvent, StoreKind, SyntheticAdapter, SyntheticInstanceSpec,
};

#[path = "identity_transport/relay_checks.rs"]
mod relay_checks;

const HOST: &str = "host-flow";
const SOURCE: &str = "identity-transport";
const SESSION: &str = "session-flow";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let state = std::env::var("WHALEREIN_TEST_STATE_DIR")?;
    let hub = Hub::open(HubConfig::new(std::path::Path::new(&state)))?;
    hub.set_authority(AuthorityId::standalone(SOURCE)?, ServiceMode::Standalone)?;
    if let Some(case) = std::env::args().nth(1) {
        return relay_checks::run(hub, &case).await;
    }
    let spec = SyntheticInstanceSpec::new(SOURCE, "Transport fixture", SOURCE, StoreKind::Isolated)
        .with_session(whalerein_hub::synthetic::session(
            SESSION,
            "Transport session",
            true,
            true,
            None,
        ));
    let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
    hub.register_adapter(adapter.clone())?;
    let candidate = adapter.candidate(SOURCE).expect("fixture Agent");
    let instance = hub.attach_candidate("synthetic", &candidate).await?;
    hub.set_checked(&instance.public_id, true)?;
    hub.refresh_inventory(&instance.public_id).await?;

    let identity = HostIdentity::generate();
    let access = AccessClient::new(std::env::var("WHALEREIN_ACCESS_URL")?);
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        HOST,
        identity.clone(),
    ));
    router.set_access(access.clone());
    let broker = std::env::var("WHALEREIN_TEST_MQTT_URL")?;
    let address = broker
        .split_once("://")
        .ok_or("missing broker URL scheme")?
        .1;
    let (broker_host, broker_port) = address.rsplit_once(':').ok_or("missing broker port")?;
    let config = MqttConfig {
        host: broker_host.into(),
        port: broker_port.parse()?,
        client_id: format!("whalerein-host-{HOST}"),
        username: format!("host:{HOST}"),
        password: std::env::var("WHALEREIN_TEST_HOST_PASSWORD")?,
        keep_alive: Duration::from_secs(10),
        tls: None,
    };
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let mqtt = tokio::spawn(mqtt::run(Arc::clone(&router), config, receiver));

    // The CLI polls a pending claim. Exercise the product owner decision path
    // with a disposable fixture owner rather than granting access in the test.
    let approver = Arc::clone(&router);
    let approvals = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            for request in approver.owner_snapshot(Default::default()).pairing_requests {
                let _ = approver.decide_pairing(&request.claim_id, true);
            }
        }
    });

    println!("runtime-ready");
    io::stdout().flush()?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        if let Some(device) = line.strip_prefix("peer ") {
            let peer = hub.transport_peer(&DeviceId::parse(device)?)?.is_some();
            println!("peer:{}", u8::from(peer));
        } else if line == "invite" {
            let invitation = access.create_pairing_invitation(HOST, &identity).await?;
            println!("invite:{}", invitation.pairing_uri);
        } else if line == "emit" {
            // Keep the Host publish under the isolated broker's 1 MiB limit
            // and above Access's 64 KiB packet budget for the Device hop.
            let count = adapter.emit(
                SOURCE,
                SourceEvent::HistoryBatch {
                    session: NativeSessionId(SESSION.into()),
                    from: None,
                    messages: vec![HistoryMessage {
                        origin_attempt: None,
                        authored_at_unix_ms: 0,
                        message_id: "transport-message".into(),
                        role: "assistant".into(),
                        text: "x".repeat(512 * 1024),
                        blocks: Vec::new(),
                    }],
                    cursor: HistoryCursor("transport-cursor".into()),
                },
            );
            println!("watches:{count}");
        }
        io::stdout().flush()?;
    }
    approvals.abort();
    let _ = shutdown.send(true);
    mqtt.await??;
    hub.close();
    Ok(())
}
