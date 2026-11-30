//! Run the Host relay against a real broker for local end-to-end checks.

use std::sync::Arc;
use std::time::Duration;

use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::{
    AuthorityId, Hub, HubConfig, ServiceMode, StoreKind, SyntheticAdapter, SyntheticInstanceSpec,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let state = std::env::var("WHALEREIN_HUB_STATE_DIR").unwrap_or_else(|_| "/tmp/wr-relay".into());
    let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")?;
    let cloud = std::env::var("WHALEREIN_HUB_CLOUD_CREDENTIAL")
        .ok()
        .map(std::fs::read)
        .transpose()?
        .map(|bytes| serde_json::from_slice::<whalerein_hub::cloud::BrokerCredential>(&bytes))
        .transpose()?;
    let broker = match &cloud {
        Some(credential) => credential.mqtt_url.clone(),
        None => std::env::var("WHALEREIN_HUB_MQTT")?,
    };
    let broker = broker
        .trim_start_matches("mqtts://")
        .trim_start_matches("mqtt://")
        .trim_end_matches('/');
    let (broker_host, broker_port) = broker.rsplit_once(':').expect("host:port");
    let hub = Hub::open(HubConfig::new(std::path::Path::new(&state).join("host")))?;
    if hub.authority().is_none() {
        let authority = match &cloud {
            Some(credential) => AuthorityId::parse(format!(
                "cloud:{}:{}",
                credential.workspace_id, credential.region
            ))?,
            None => AuthorityId::standalone("relay-example")?,
        };
        let mode = if cloud.is_some() {
            ServiceMode::Cloud
        } else {
            ServiceMode::Standalone
        };
        hub.set_authority(authority, mode)?;
    }
    let approval = whalerein_hub::ApprovalRequest {
        native_id: "approval-live-1".into(),
        session: whalerein_hub::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-live-1".into(),
        reason: "list the workspace".into(),
        version: 1,
        expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 600_000,
        native_guard: "guard".into(),
    };
    let question = whalerein_hub::QuestionRequest {
        native_id: "question-live-1".into(),
        session: whalerein_hub::NativeSessionId("native-1".into()),
        turn: None,
        prompt: "Choose a color".into(),
        options: vec![
            whalerein_hub::QuestionOption {
                id: "red".into(),
                label: "Red".into(),
            },
            whalerein_hub::QuestionOption {
                id: "blue".into(),
                label: "Blue".into(),
            },
        ],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 600_000,
        native_guard: "guard".into(),
    };
    let mut spec =
        SyntheticInstanceSpec::new("example", "Example source", "example", StoreKind::Isolated)
            .with_send()
            .with_create()
            .with_models()
            .with_approval(approval.clone())
            .with_question(question.clone())
            .with_send()
            .with_history(
                (0..120)
                    .map(|index| whalerein_hub::HistoryMessage {
                        message_id: format!("m{index}"),
                        role: if index % 2 == 0 { "user" } else { "assistant" }.into(),
                        text: format!("history line {index} {}", "x".repeat(400)),
                    })
                    .collect(),
            )
            .with_session(whalerein_hub::synthetic::session(
                "native-1",
                "Example session",
                true,
                true,
                None,
            ));
    if std::env::var("WHALEREIN_HUB_DISCONNECT_AFTER_ADMIT").is_ok() {
        spec = spec.disconnect_after_admit();
    }
    let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
    hub.register_adapter(adapter.clone())?;
    let emitter = adapter.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        emitter.emit(
            "example",
            whalerein_hub::SourceEvent::ApprovalRequested(approval),
        );
        emitter.emit(
            "example",
            whalerein_hub::SourceEvent::QuestionRequested(question),
        );
        emitter.emit(
            "example",
            whalerein_hub::SourceEvent::HistoryBatch {
                session: whalerein_hub::NativeSessionId("native-1".into()),
                from: Some(whalerein_hub::HistoryCursor("history-end".into())),
                messages: vec![whalerein_hub::HistoryMessage {
                    message_id: "live-1".into(),
                    role: "assistant".into(),
                    text: "live event".into(),
                }],
                cursor: whalerein_hub::HistoryCursor("cursor-live-1".into()),
            },
        );
    });
    let candidate = adapter.candidate("example").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await?;
    hub.set_checked(&instance.public_id, true)?;
    hub.refresh_inventory(&instance.public_id).await?;

    let identity = match std::env::var("WHALEREIN_HUB_HOST_KEY_HEX") {
        Ok(hex) => {
            let bytes = hex::decode(hex)?;
            let key: [u8; 32] = bytes.try_into().map_err(|_| "key length")?;
            HostIdentity::from_private(key)?
        }
        Err(_) => HostIdentity::generate(),
    };
    eprintln!("host_id={host_id}");
    eprintln!("fingerprint={}", identity.fingerprint());
    let router = HostRouter::new(Arc::clone(&hub), &host_id, identity.clone());
    if let Ok(url) = std::env::var("WHALEREIN_HUB_ACCESS") {
        router.set_access(AccessClient::new(url));
    }
    if let Some(credential) = &cloud {
        router.set_cloud_route(whalerein_hub::transport::router::CloudRoute {
            service: credential.service.clone(),
            environment: credential.environment.clone(),
            node_id: credential.node_id.clone(),
            incarnation: credential.incarnation.clone(),
            generation: std::env::var("WHALEREIN_HUB_ROUTE_GENERATION")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(1),
        });
    }
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let config = MqttConfig {
        host: broker_host.to_string(),
        port: broker_port.parse()?,
        client_id: format!("whalerein-host-{host_id}"),
        username: cloud
            .as_ref()
            .map(|credential| credential.username.clone())
            .unwrap_or_else(|| format!("host:{host_id}")),
        password: cloud
            .as_ref()
            .map(|credential| credential.password.clone())
            .unwrap_or_else(|| std::env::var("WHALEREIN_HUB_MQTT_PASSWORD").unwrap_or_default()),
        keep_alive: Duration::from_secs(30),
        tls: std::env::var("WHALEREIN_HUB_MQTT_CA")
            .ok()
            .and_then(|path| {
                std::fs::read(path).ok().map(|ca| {
                    if cloud.is_some() {
                        mqtt::tls_with_ca_alpn(ca, Some(vec![b"mqtt".to_vec()]))
                    } else {
                        mqtt::tls_with_ca(ca)
                    }
                })
            }),
    };
    tokio::spawn(mqtt::run(router, config, receiver));
    tokio::time::sleep(Duration::from_secs(1)).await;

    if cloud.is_none() {
        if let Ok(access) = std::env::var("WHALEREIN_HUB_ACCESS") {
            match AccessClient::new(access)
                .create_pairing_invitation(&host_id, &identity)
                .await
            {
                Ok(invitation) => {
                    println!("PAIRING_URI={}", invitation.pairing_uri);
                    println!("EXPIRES_AT={}", invitation.expires_at_unix_ms);
                }
                Err(error) => eprintln!("invitation failed: {error}"),
            }
        }
    }
    eprintln!("relay running");
    let _ = tokio::signal::ctrl_c().await;
    let _ = shutdown.send(true);
    hub.close();
    Ok(())
}
