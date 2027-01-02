//! Run the Host relay against a real Access WebSocket server for local end-to-end checks.
//!
//! A Standalone Access node authorizes only enrolled Hosts, so mint a one-time
//! enrollment code and hand it over once:
//!
//! ```text
//! WHALEREIN_HUB_STATE_DIR=/tmp/wr-relay \
//! WHALEREIN_HUB_HOST_ID=host-local \
//! WHALEREIN_HUB_ENROLL_URI="$(whalerein-access enroll-host)" \
//! WHALEREIN_HUB_ACCESS=http://127.0.0.1:8080 \
//! cargo run -p whalerein-hub --example relay
//! ```
//!
//! With `WHALEREIN_HUB_ENROLL_URI` set the example signs the documented
//! `standalone-host-enroll-v1` transcript with its Host identity, redeems the
//! code at `POST {access_origin}/v1/standalone/hosts/enroll`, and then presents
//! `host:<hostId>` plus the returned `relayCredential` to `/v1/ws`. The raw
//! token and the credential are never printed.
//!
//! When `WHALEREIN_HUB_ENROLL_URI` is unset the example falls back to the legacy
//! `WHALEREIN_HUB_WS_PASSWORD` credential with a warning: a fail-closed
//! Standalone node rejects an unenrolled/legacy Host credential, so only a node
//! that still has an explicit Host enrollment accepts that path.
//!
//! Optional environment: `WHALEREIN_HUB_WS_URL` (defaults to the enrolled
//! `wsUrl`), `WHALEREIN_HUB_WS_CA` (PEM bundle trusted for enrollment),
//! `WHALEREIN_HUB_HOST_KEY_HEX` (stable 32-byte Host key), and
//! `WHALEREIN_HUB_DISPLAY_NAME` / `WHALEREIN_HUB_OS` for the enrollment
//! directory metadata.

use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::standalone::{
    StandaloneClient, StandaloneEnrollOutcome, StandaloneEnrollRequest,
};
use whalerein_hub::transport::ws::{self, WsConfig};
use whalerein_hub::{
    AuthorityId, Hub, HubConfig, ServiceMode, StoreKind, SyntheticAdapter, SyntheticInstanceSpec,
};

/// Read one optional environment variable, treating empty as unset.
fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Parse `whalerein://enroll?v=1&access=<origin>&token=<base64url 32 bytes>`.
///
/// Rejects an unknown version, a non-`http(s)` non-origin access value and a
/// token that is not 32 bytes. The token is returned raw and never logged.
fn parse_enroll_uri(raw: &str) -> Result<(String, String), Box<dyn std::error::Error>> {
    let uri = reqwest::Url::parse(raw.trim())
        .map_err(|_| "WHALEREIN_HUB_ENROLL_URI is not a valid URI")?;
    if uri.scheme() != "whalerein" || uri.host_str() != Some("enroll") {
        return Err("WHALEREIN_HUB_ENROLL_URI is not a whalerein://enroll URI".into());
    }
    let mut version = None;
    let mut access = None;
    let mut token = None;
    for (key, value) in uri.query_pairs() {
        match key.as_ref() {
            "v" => version = Some(value.into_owned()),
            "access" => access = Some(value.into_owned()),
            "token" => token = Some(value.into_owned()),
            _ => {}
        }
    }
    if version.as_deref() != Some("1") {
        return Err("WHALEREIN_HUB_ENROLL_URI version is not supported".into());
    }
    let access = access.ok_or("WHALEREIN_HUB_ENROLL_URI has no access origin")?;
    let parsed = reqwest::Url::parse(&access)
        .map_err(|_| "WHALEREIN_HUB_ENROLL_URI access is not an absolute http(s) origin")?;
    if (parsed.scheme() != "http" && parsed.scheme() != "https")
        || parsed.host_str().is_none()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.username() != ""
        || parsed.password().is_some()
    {
        return Err("WHALEREIN_HUB_ENROLL_URI access is not an absolute http(s) origin".into());
    }
    let token = token.ok_or("WHALEREIN_HUB_ENROLL_URI has no token")?;
    let raw_token = URL_SAFE_NO_PAD
        .decode(token.as_bytes())
        .map_err(|_| "WHALEREIN_HUB_ENROLL_URI token is not valid")?;
    if raw_token.len() != 32 {
        return Err("WHALEREIN_HUB_ENROLL_URI token is not valid".into());
    }
    Ok((parsed.origin().ascii_serialization(), token))
}

/// Parse a WebSocket endpoint. Both an absolute `ws(s)://host:port/v1/ws` URL
/// (the enrolled shape) and the legacy `host:port` form are accepted.
fn ws_endpoint(value: &str) -> Result<(String, u16), Box<dyn std::error::Error>> {
    let value = value.trim();
    if value.contains("://") {
        let parsed = whalerein_endpoint::parse_websocket_url_with_policy(
            value,
            whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
        )
        .map_err(|_| "WHALEREIN_HUB_WS_URL must be an absolute ws:// or wss:// URL")?;
        let host = parsed
            .host_str()
            .ok_or("WHALEREIN_HUB_WS_URL host is empty")?
            .to_string();
        let port = parsed
            .port_or_known_default()
            .ok_or("WHALEREIN_HUB_WS_URL has no port")?;
        return Ok((host, port));
    }
    let (host, port) = value
        .rsplit_once(':')
        .ok_or("WHALEREIN_HUB_WS_URL must be host:port or an absolute ws(s):// URL")?;
    Ok((host.to_string(), port.parse()?))
}

/// Redeem `WHALEREIN_HUB_ENROLL_URI` for this Host and return the one-time
/// relay credential. Failures surface only typed, display-safe text.
async fn enroll_host(
    raw_uri: &str,
    host_id: &str,
    identity: &HostIdentity,
) -> Result<StandaloneEnrollOutcome, Box<dyn std::error::Error>> {
    let (access_origin, token) = parse_enroll_uri(raw_uri)?;
    let ca_pem = optional("WHALEREIN_HUB_WS_CA")
        .map(std::fs::read)
        .transpose()?;
    let client = StandaloneClient::new(access_origin, ca_pem)?;
    let request = StandaloneEnrollRequest {
        token,
        host_id: host_id.to_string(),
        display_name: optional("WHALEREIN_HUB_DISPLAY_NAME")
            .unwrap_or_else(|| format!("WhaleRein Host {host_id}")),
        os_family: optional("WHALEREIN_HUB_OS").unwrap_or_else(|| std::env::consts::OS.to_string()),
    };
    let outcome = client.enroll(&request, identity).await?;
    if outcome.host_id != host_id {
        return Err(format!(
            "enrollment registered Host {} instead of {host_id}",
            outcome.host_id
        )
        .into());
    }
    // One redacted success line: no token and no credential is printable.
    eprintln!("enroll: ok host_id={host_id}");
    Ok(outcome)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let state = std::env::var("WHALEREIN_HUB_STATE_DIR").unwrap_or_else(|_| "/tmp/wr-relay".into());
    let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")?;
    let hub = Hub::open(HubConfig::new(std::path::Path::new(&state).join("host")))?;
    if hub.authority().is_none() {
        hub.set_authority(
            AuthorityId::standalone("relay-example")?,
            ServiceMode::Standalone,
        )?;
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
                        origin_attempt: None,
                        authored_at_unix_ms: 0,
                        message_id: format!("m{index}"),
                        delivery_id: None,
                        role: if index % 2 == 0 { "user" } else { "assistant" }.into(),
                        text: format!("history line {index} {}", "x".repeat(400)),
                        blocks: Vec::new(),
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
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: "live-1".into(),
                    delivery_id: None,
                    role: "assistant".into(),
                    text: "live event".into(),
                    blocks: Vec::new(),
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
    // Standalone self-enrollment is optional. A fail-closed Standalone node
    // only admits a Host whose enrollment row exists and whose bearer hashes to
    // the credential issued at enrollment, so a legacy shared password is kept
    // only as an explicit fallback.
    let enrollment = match optional("WHALEREIN_HUB_ENROLL_URI") {
        Some(uri) => Some(enroll_host(&uri, &host_id, &identity).await?),
        None => {
            eprintln!(
                "WHALEREIN_HUB_ENROLL_URI is unset; using the legacy WHALEREIN_HUB_WS_PASSWORD credential, which a fail-closed Standalone node rejects unless the Host is already enrolled"
            );
            None
        }
    };
    let relay = optional("WHALEREIN_HUB_WS_URL")
        .or_else(|| enrollment.as_ref().map(|outcome| outcome.ws_url.clone()))
        .ok_or("WHALEREIN_HUB_WS_URL is required when WHALEREIN_HUB_ENROLL_URI is unset")?;
    let (relay_host, relay_port) = ws_endpoint(&relay)?;
    let access_url = optional("WHALEREIN_HUB_ACCESS").or_else(|| {
        enrollment
            .as_ref()
            .map(|outcome| outcome.access_origin.clone())
    });
    let access = access_url.as_deref().map(AccessClient::new);
    let password = match &enrollment {
        Some(outcome) => outcome.relay_credential.clone(),
        None => std::env::var("WHALEREIN_HUB_WS_PASSWORD").unwrap_or_default(),
    };
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        &host_id,
        identity.clone(),
    ));
    // The embedded example composes a Standalone relay explicitly, so its
    // readiness probe may report the Standalone service ready.
    router.select_standalone_service();
    if let Some(access) = &access {
        router.set_access(access.clone());
    }
    // The example is the Host runtime here, so it owns the loopback listener.
    // Unset WHALEREIN_HUB_METRICS_ADDR leaves it off; an invalid or public
    // address fails startup instead of silently ignoring the variable.
    let metrics = Arc::new(HubMetrics::new());
    let _metrics_server = router.start_metrics_server(metrics).await?;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let config = WsConfig {
        host: relay_host,
        port: relay_port,
        path: String::new(),
        username: format!("host:{host_id}"),
        password,
        tls: None,
    };
    tokio::spawn(ws::run(router, config, receiver));
    tokio::time::sleep(Duration::from_secs(1)).await;

    if let Some(access) = &access {
        match access.create_pairing_invitation(&host_id, &identity).await {
            Ok(invitation) => {
                println!("PAIRING_URI={}", invitation.pairing_uri);
                println!("EXPIRES_AT={}", invitation.expires_at_unix_ms);
            }
            Err(error) => eprintln!("invitation failed: {error}"),
        }
    }
    eprintln!("relay running");
    let _ = tokio::signal::ctrl_c().await;
    let _ = shutdown.send(true);
    hub.close();
    Ok(())
}
