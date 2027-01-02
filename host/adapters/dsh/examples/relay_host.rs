//! Local end-to-end Host harness for the DSH -> Hub -> Access relay.
//!
//! This example is a *test harness*, not a product entry point. It wires the
//! real Hub store, the DSH adapter, a durable Host identity, the Access HTTP
//! client and the WebSocket relay loop together, then prints one or more standalone
//! pairing invitations. It is intentionally environment-driven so it can be
//! started against a disposable Access + S3 stack without putting
//! credentials, tokens or pairing secrets in a file.
//!
//! ```text
//! WHALEREIN_HUB_STATE_DIR=/tmp/wr-host \
//! WHALEREIN_HUB_HOST_ID=hub-local \
//! WHALEREIN_HUB_HOST_KEY_HEX="$(cat host-key.hex)" \
//! WHALEREIN_HUB_ENROLL_URI="$(whalerein-access enroll-host)" \
//! WHALEREIN_HUB_INVITATION_DIR=/tmp/wr-invitations \
//! WHALEREIN_DSH_HOME=/tmp/wr-dsh-home \
//! WHALEREIN_DSH_BUNDLE=/path/to/repo/host/plugins/dsh-app-server \
//! cargo run -p whalerein-hub-dsh --example relay_host -- --invitations 2
//! ```
//!
//! Required environment:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `WHALEREIN_HUB_STATE_DIR` | Durable Hub state root (created if absent). |
//! | `WHALEREIN_HUB_HOST_ID` | Host identity used by transport channels and pairing. |
//! | `WHALEREIN_DSH_HOME` | Isolated DSH home containing the installed App Server package. |
//! | `WHALEREIN_DSH_BUNDLE` | Path to `host/plugins/dsh-app-server`. |
//! | `WHALEREIN_HUB_INVITATION_DIR` | Existing private output directory for one-time invitation files. |
//! | `WHALEREIN_HUB_ENROLL_URI` | One-time `whalerein://enroll?v=1&access=...&token=...` code minted by `whalerein-access enroll-host`. |
//!
//! Standalone self-enrollment replaces the shared provisioning token. When
//! `WHALEREIN_HUB_ENROLL_URI` is set the example signs the documented
//! `standalone-host-enroll-v1` transcript with its Host identity, redeems the
//! code at `POST {access_origin}/v1/standalone/hosts/enroll`, and then presents
//! the returned `host:<hostId>` plus `relayCredential` to `/v1/ws`. The raw
//! token and the relay credential are never printed or persisted.
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `WHALEREIN_HUB_WS_URL` | Explicit WebSocket endpoint override; defaults to the enrolled `wsUrl`. |
//! | `WHALEREIN_HUB_WS_CA` | PEM bundle trusted for the enrollment request and a TLS transport fixture. Optional. |
//! | `WHALEREIN_HUB_ACCESS` | Access public base URL for invitations; defaults to the enrolled `accessOrigin`. |
//! | `WHALEREIN_HUB_DISPLAY_NAME` | Display name submitted at enrollment. Optional. |
//! | `WHALEREIN_HUB_OS` | OS family submitted at enrollment. Optional; defaults to this platform. |
//!
//! Optional environment:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `WHALEREIN_HUB_HOST_KEY_HEX` | 32-byte Host private key as hex; generated when absent. |
//!
//! Legacy environment, only used when no enrollment URI is supplied: the Host
//! presents `WHALEREIN_HUB_WS_URL` and `WHALEREIN_HUB_WS_PASSWORD` directly. A
//! shared `host_provisioning_token` no longer authenticates a Standalone Host;
//! Access requires a per-Host credential issued by enrollment.
//!
//! Output is deliberately line-oriented for scripts:
//!
//! ```text
//! HOST_ID=hub-local
//! FINGERPRINT=<hex>
//! ATTACHED_INSTANCE=<opaque id>
//! EXPIRES_AT_0=<unix ms>
//! RELAY_READY=1
//! ```
//! A successful enrollment adds one `ENROLLED=1` line; it never carries the
//! enrollment token or the relay credential.
//!
//! The process runs until SIGINT/SIGTERM. Delete the private invitation
//! files with the rest of the test stack.

use std::io::Write as _;
use std::path::Path;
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
use whalerein_hub::{AgentAdapter, AuthorityId, Hub, HubConfig, ServiceMode};
use whalerein_hub_codex::{CodexAdapter, CodexAdapterConfig, ExternalEndpoint};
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

/// Decode the percent escapes `whalerein-access enroll-host` applies to the
/// origin. The token alphabet is unchanged by the encoding, so only `access`
/// needs it.
fn percent_decode(value: &str) -> Result<String, Box<dyn std::error::Error>> {
    fn nibble(byte: u8) -> Result<u8, Box<dyn std::error::Error>> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err("WHALEREIN_HUB_ENROLL_URI has an invalid percent escape".into()),
        }
    }
    let mut bytes = Vec::with_capacity(value.len());
    let mut encoded = value.bytes();
    while let Some(byte) = encoded.next() {
        match byte {
            b'%' => {
                let high = encoded
                    .next()
                    .ok_or("WHALEREIN_HUB_ENROLL_URI has a truncated percent escape")?;
                let low = encoded
                    .next()
                    .ok_or("WHALEREIN_HUB_ENROLL_URI has a truncated percent escape")?;
                bytes.push((nibble(high)? << 4) | nibble(low)?);
            }
            b'+' => bytes.push(b' '),
            other => bytes.push(other),
        }
    }
    Ok(String::from_utf8(bytes)?)
}

/// Parse the exact enrollment URI grammar:
/// `whalerein://enroll?v=1&access=<absolute origin>&token=<base64url 32 bytes>`.
///
/// The parser never normalizes a version it does not know and never accepts a
/// non-`http(s)` origin or a token that is not 32 bytes.
fn parse_enroll_uri(raw: &str) -> Result<(String, String), Box<dyn std::error::Error>> {
    let query = raw
        .trim()
        .strip_prefix("whalerein://enroll?")
        .ok_or("WHALEREIN_HUB_ENROLL_URI is not a whalerein://enroll URI")?;
    let mut version = None;
    let mut access = None;
    let mut token = None;
    for pair in query.split('&') {
        let (key, value) = pair
            .split_once('=')
            .ok_or("WHALEREIN_HUB_ENROLL_URI has a malformed query parameter")?;
        match key {
            "v" => version = Some(value.to_string()),
            "access" => access = Some(percent_decode(value)?),
            "token" => token = Some(value.to_string()),
            _ => {}
        }
    }
    if version.as_deref() != Some("1") {
        return Err("WHALEREIN_HUB_ENROLL_URI version is not supported".into());
    }
    let access_origin = access.ok_or("WHALEREIN_HUB_ENROLL_URI has no access origin")?;
    let rest = access_origin
        .strip_prefix("http://")
        .or_else(|| access_origin.strip_prefix("https://"));
    match rest {
        Some(host) if !host.is_empty() && !host.contains('/') && !host.contains('?') => {}
        _ => {
            return Err("WHALEREIN_HUB_ENROLL_URI access must be an absolute http(s) origin".into())
        }
    }
    let token = token.ok_or("WHALEREIN_HUB_ENROLL_URI has no token")?;
    let raw_token = URL_SAFE_NO_PAD
        .decode(token.as_bytes())
        .map_err(|_| "WHALEREIN_HUB_ENROLL_URI token is not valid")?;
    if raw_token.len() != 32 {
        return Err("WHALEREIN_HUB_ENROLL_URI token is not valid".into());
    }
    Ok((access_origin, token))
}

/// Redeem `WHALEREIN_HUB_ENROLL_URI` for this Host.
///
/// The proof is the documented `standalone-host-enroll-v1` transcript signed
/// with the durable Host identity, and the request reuses the Hub's own
/// CA-aware Standalone client. Nothing here logs the enrollment token, the
/// response credential, the key bytes or the signature: failures only surface
/// the typed, display-safe error text.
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
    Ok(outcome)
}

/// Parse the transport endpoint. Only `ws` and `wss` are accepted; the path is
/// fixed to `/v1/ws`, so any other explicit path is a configuration error.
fn ws_endpoint(value: &str) -> Result<(String, u16), Box<dyn std::error::Error>> {
    let value = value.trim();
    let (scheme, rest) = value
        .split_once("://")
        .ok_or("WHALEREIN_HUB_WS_URL must be an absolute ws:// or wss:// URL")?;
    let default_port = match scheme {
        "ws" => 80,
        "wss" => 443,
        other => {
            return Err(format!("WHALEREIN_HUB_WS_URL has unsupported scheme {other:?}").into())
        }
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, tail)) => (authority, format!("/{tail}")),
        None => (rest, String::new()),
    };
    if !path.is_empty() && path != "/v1/ws" {
        return Err("WHALEREIN_HUB_WS_URL path must be /v1/ws".into());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>()?),
        None => (authority, default_port),
    };
    if host.is_empty() {
        return Err("WHALEREIN_HUB_WS_URL host is empty".into());
    }
    Ok((host.to_string(), port))
}

/// Ask Access for an invitation until the Host is visible to it.
///
/// Access creates the Host row on the first authenticated relay CONNECT, so a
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

type RelayTask = (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<Result<(), ws::WsError>>,
);

fn start_relay(router: &Arc<HostRouter>, config: &WsConfig) -> RelayTask {
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(ws::run(Arc::clone(router), config.clone(), receiver));
    (shutdown, task)
}

async fn stop_relay(relay: RelayTask) {
    let (shutdown, mut task) = relay;
    let _ = shutdown.send(true);
    if tokio::time::timeout(Duration::from_secs(2), &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum OwnerCommand {
    Snapshot,
    #[cfg(all(feature = "fixture-hooks", target_os = "linux"))]
    BenchmarkPreviewClock,
    #[cfg(all(feature = "fixture-hooks", target_os = "linux"))]
    DrainBenchmarkPreview,
    Invite,
    RefreshInventory,
    ResolveSession {
        native_id: String,
    },
    Decide {
        claim_id: String,
        approve: bool,
    },
    DisconnectAndApprove {
        claim_id: String,
    },
    ResumeRelay,
    HoldRevocations,
    ReleaseRevocations,
    #[cfg(feature = "fixture-hooks")]
    ActiveWaits,
    #[cfg(feature = "fixture-hooks")]
    ActiveWatchHeads,
    #[cfg(feature = "fixture-hooks")]
    CloseWaitChannel,
    #[cfg(feature = "fixture-hooks")]
    ExpireWaitResult,
    #[cfg(feature = "fixture-hooks")]
    LimitWaitSlices {
        timeout_ms: u64,
    },
    #[cfg(feature = "fixture-hooks")]
    LimitAnswerDeadline {
        timeout_ms: u64,
    },
    #[cfg(feature = "fixture-hooks")]
    DropCommandReply {
        command_id: String,
    },
    #[cfg(feature = "fixture-hooks")]
    DroppedCommandReplies,
    #[cfg(feature = "fixture-hooks")]
    DropAssistantHistory {
        session: String,
    },
    #[cfg(feature = "fixture-hooks")]
    DroppedAssistantHistory,
    #[cfg(feature = "fixture-hooks")]
    DropLiveDelta {
        session: String,
    },
    #[cfg(feature = "fixture-hooks")]
    DroppedLiveDeltas,
    #[cfg(feature = "fixture-hooks")]
    SetPairCommitReplyDrop {
        enabled: bool,
    },
    #[cfg(feature = "fixture-hooks")]
    DroppedPairCommitReplies,
    #[cfg(feature = "fixture-hooks")]
    SetPairCommitReplyHold {
        enabled: bool,
    },
    #[cfg(feature = "fixture-hooks")]
    HeldPairCommitReplies,
    Revoke {
        device_id: String,
    },
}

async fn fixture_command(
    router: &Arc<HostRouter>,
    access: &AccessClient,
    config: &WsConfig,
    relay: &mut Option<RelayTask>,
    command: OwnerCommand,
    host: (&str, &HostIdentity),
    agent: (&Hub, &str),
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    use OwnerCommand::*;
    match command {
        Snapshot => {
            return Ok(serde_json::to_value(
                router.owner_snapshot(Default::default()),
            )?)
        }
        #[cfg(all(feature = "fixture-hooks", target_os = "linux"))]
        BenchmarkPreviewClock => return Ok(router.fixture_preview_clock_ns().into()),
        #[cfg(all(feature = "fixture-hooks", target_os = "linux"))]
        DrainBenchmarkPreview => {
            return router
                .drain_fixture_preview_trace()
                .ok_or_else(|| "fixture preview trace is disabled".into());
        }
        Invite => {
            let invitation = create_invitation(access, host.0, host.1).await?;
            return Ok(serde_json::json!({
                "pairingUri": invitation.pairing_uri,
                "token": invitation.token,
                "expiresAtUnixMs": invitation.expires_at_unix_ms,
            }));
        }
        RefreshInventory => {
            let refresh = agent.0.refresh_inventory(agent.1).await?;
            return Ok(serde_json::json!({
                "complete": refresh.complete,
                "replaced_membership": refresh.replaced_membership,
            }));
        }
        ResolveSession { native_id } => {
            // Benchmarks and the simulator seed through DSH, then need the
            // public alias issued by the same Host that serves remote readers.
            let (hub, instance) = agent;
            hub.refresh_inventory(instance).await?;
            let session_id = hub.owner_session_for_native(instance, &native_id)?;
            return Ok(serde_json::json!({ "session_id": session_id.as_str() }));
        }
        Decide { claim_id, approve } => router.decide_pairing(&claim_id, approve)?,
        DisconnectAndApprove { claim_id } => {
            stop_relay(relay.take().ok_or("fixture relay is stopped")?).await;
            router.decide_pairing(&claim_id, true)?;
        }
        ResumeRelay => {
            if relay.is_some() {
                return Err("fixture relay is running".into());
            }
            *relay = Some(start_relay(router, config));
        }
        HoldRevocations => router.set_access(AccessClient::new("http://127.0.0.1:0")),
        ReleaseRevocations => router.set_access(access.clone()),
        #[cfg(feature = "fixture-hooks")]
        ActiveWaits => return Ok(serde_json::to_value(router.fixture_active_waits())?),
        #[cfg(feature = "fixture-hooks")]
        ActiveWatchHeads => return Ok(serde_json::to_value(router.fixture_active_watch_heads())?),
        #[cfg(feature = "fixture-hooks")]
        CloseWaitChannel => router.fixture_close_wait_channel()?,
        #[cfg(feature = "fixture-hooks")]
        ExpireWaitResult => router.fixture_expire_wait_result()?,
        #[cfg(feature = "fixture-hooks")]
        LimitWaitSlices { timeout_ms } => router.fixture_limit_wait_slices(timeout_ms)?,
        #[cfg(feature = "fixture-hooks")]
        LimitAnswerDeadline { timeout_ms } => router.fixture_limit_answer_deadline(timeout_ms)?,
        #[cfg(feature = "fixture-hooks")]
        DropCommandReply { command_id } => router.fixture_drop_command_reply(command_id),
        #[cfg(feature = "fixture-hooks")]
        DroppedCommandReplies => return Ok(router.fixture_dropped_command_replies().into()),
        #[cfg(feature = "fixture-hooks")]
        DropAssistantHistory { session } => router.fixture_drop_assistant_history(session),
        #[cfg(feature = "fixture-hooks")]
        DroppedAssistantHistory => return Ok(router.fixture_dropped_assistant_history().into()),
        #[cfg(feature = "fixture-hooks")]
        DropLiveDelta { session } => router.fixture_drop_live_delta(session),
        #[cfg(feature = "fixture-hooks")]
        DroppedLiveDeltas => return Ok(router.fixture_dropped_live_deltas().into()),
        #[cfg(feature = "fixture-hooks")]
        SetPairCommitReplyDrop { enabled } => router.fixture_set_pair_commit_reply_drop(enabled),
        #[cfg(feature = "fixture-hooks")]
        DroppedPairCommitReplies => return Ok(router.fixture_dropped_pair_commit_replies().into()),
        #[cfg(feature = "fixture-hooks")]
        SetPairCommitReplyHold { enabled } => router.fixture_set_pair_commit_reply_hold(enabled),
        #[cfg(feature = "fixture-hooks")]
        HeldPairCommitReplies => return Ok(router.fixture_held_pair_commit_replies().into()),
        Revoke { device_id } => router.revoke_device(&device_id)?,
    }
    Ok(serde_json::Value::Null)
}

async fn run_owner_fixture(
    directory: &Path,
    router: &Arc<HostRouter>,
    access: &AccessClient,
    config: &WsConfig,
    relay: &mut Option<RelayTask>,
    host: (&str, &HostIdentity),
    agent: (&Hub, &str),
) -> std::io::Result<()> {
    use std::fs;
    let command = directory.join("owner-command.json");
    let reply = directory.join("owner-reply.json");
    let temporary_reply = directory.join("owner-reply.tmp");
    let mut checks = tokio::time::interval(Duration::from_millis(100));
    loop {
        checks.tick().await;
        let bytes = match fs::read(&command) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        fs::remove_file(&command)?;
        let result = match serde_json::from_slice(&bytes) {
            Ok(command) => {
                fixture_command(router, access, config, relay, command, host, agent).await
            }
            Err(error) => Err(error.into()),
        };
        let answer = match result {
            Ok(data) => serde_json::json!({ "ok": true, "data": data }),
            Err(error) => serde_json::json!({ "ok": false, "error": error.to_string() }),
        };
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options
            .open(&temporary_reply)?
            .write_all(&serde_json::to_vec(&answer)?)?;
        fs::rename(&temporary_reply, &reply)?;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let state = std::env::var("WHALEREIN_HUB_STATE_DIR")
        .unwrap_or_else(|_| "/tmp/whalerein-relay-host".into());
    let host_id = required("WHALEREIN_HUB_HOST_ID")?;
    let dsh_home = required("WHALEREIN_DSH_HOME")?;
    let bundle = required("WHALEREIN_DSH_BUNDLE")?;
    let invitation_dir = required("WHALEREIN_HUB_INVITATION_DIR")?;

    // One Hub owns one authority. A disposable stack is Standalone.
    let hub = Hub::open(HubConfig::new(Path::new(&state).join("host")))?;
    if hub.authority().is_none() {
        hub.set_authority(
            AuthorityId::standalone("relay-example")?,
            ServiceMode::Standalone,
        )?;
    }

    let adapter = Arc::new(DshAdapter::new(
        DshConfig::new(&bundle).with_dsh_home(&dsh_home),
    )?);
    let codex_fixture = optional("WHALEREIN_E2E_CODEX_FIXTURE");
    let profiles: &[&str] = if codex_fixture.is_some() {
        &["web", "studio"]
    } else {
        &["web"]
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let candidates = loop {
        let discovered = adapter.discover().await?;
        let candidates = profiles
            .iter()
            .map(|profile| {
                discovered
                    .iter()
                    .find(|candidate| candidate.live && candidate.profile == *profile)
                    .cloned()
            })
            .collect::<Option<Vec<_>>>();
        if let Some(candidates) = candidates {
            break candidates;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the required live DSH App Server endpoints did not appear".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };

    hub.register_adapter(adapter.clone())?;
    let mut instances = Vec::new();
    for candidate in &candidates {
        let instance = hub.attach_candidate("dsh", candidate).await?;
        hub.set_checked(&instance.public_id, true)?;
        hub.refresh_inventory(&instance.public_id).await?;
        instances.push(instance);
    }
    let instance = &instances[0];

    if let Some(fixture) = codex_fixture {
        let data_root = Path::new(&state).join("codex");
        std::fs::create_dir_all(&data_root)?;
        let descriptor = format!("stdio:{fixture}");
        let fixture_store = "agent-identity-fixture";
        let codex = Arc::new(CodexAdapter::new(CodexAdapterConfig {
            binary: Some(fixture.into()),
            codex_home: Some(data_root.clone()),
            externals: vec![ExternalEndpoint {
                descriptor: descriptor.clone(),
                data_root,
                label: "Studio Mac".into(),
                opt_in: true,
                expected_account: Some("apiKey".into()),
                store_id: Some(fixture_store.into()),
            }],
            ..CodexAdapterConfig::default()
        }));
        let candidate = codex
            .discover()
            .await?
            .into_iter()
            .find(|candidate| candidate.endpoint.descriptor == descriptor)
            .ok_or("the Codex fixture candidate did not appear")?;
        hub.register_adapter(codex)?;
        let codex_instance = hub.attach_candidate("codex", &candidate).await?;
        // The owner enables read visibility only for this disposable external
        // App Server store. Device access alone never enables shared reads.
        hub.set_store_consent(fixture_store, true)?;
        hub.set_checked(&codex_instance.public_id, true)?;
        hub.refresh_inventory(&codex_instance.public_id).await?;
    }

    let identity = host_identity()?;
    // Standalone self-enrollment is optional: a fixture with a real Access
    // admin plane supplies a one-time code, while a caller that already holds a
    // Host credential keeps the legacy direct-endpoint path. Enrollment happens
    // before the relay starts and before the first invitation, because Access
    // only authorizes a Host that its Host whitelist already knows.
    let enrollment = match optional("WHALEREIN_HUB_ENROLL_URI") {
        Some(uri) => Some(enroll_host(&uri, &host_id, &identity).await?),
        None => None,
    };
    let access_url = optional("WHALEREIN_HUB_ACCESS")
        .or_else(|| {
            enrollment
                .as_ref()
                .map(|outcome| outcome.access_origin.clone())
        })
        .ok_or("WHALEREIN_HUB_ACCESS is required when WHALEREIN_HUB_ENROLL_URI is unset")?;
    let ws_url = optional("WHALEREIN_HUB_WS_URL")
        .or_else(|| enrollment.as_ref().map(|outcome| outcome.ws_url.clone()))
        .ok_or("WHALEREIN_HUB_WS_URL is required when WHALEREIN_HUB_ENROLL_URI is unset")?;
    let (ws_host, ws_port) = ws_endpoint(&ws_url)?;
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        &host_id,
        identity.clone(),
    ));
    // The embedded harness composes a Standalone relay explicitly, so its
    // readiness probe may report the Standalone service ready.
    router.select_standalone_service();
    #[cfg(all(feature = "fixture-hooks", target_os = "linux"))]
    if optional("WHALEREIN_BENCH_MODE").as_deref() == Some("trace") {
        let key = hex::decode(required("WHALEREIN_BENCH_CAPTURE_KEY")?)
            .ok()
            .and_then(|decoded| decoded.try_into().ok())
            .ok_or("benchmark trace capture key must be 32 bytes in hex")?;
        router.enable_fixture_preview_trace(key);
    }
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
    // One redacted success line: neither the enrollment token nor the relay
    // credential is printable, but scripts can still wait for enrollment.
    if enrollment.is_some() {
        println!("ENROLLED=1");
    }

    let config = WsConfig {
        host: ws_host,
        port: ws_port,
        path: String::new(),
        username: format!("host:{host_id}"),
        password: match &enrollment {
            Some(outcome) => outcome.relay_credential.clone(),
            None => std::env::var("WHALEREIN_HUB_WS_PASSWORD").unwrap_or_default(),
        },
        tls: optional("WHALEREIN_HUB_WS_CA")
            .map(std::fs::read)
            .transpose()?
            .map(ws::tls_with_ca),
    };
    let mut relay = Some(start_relay(&router, &config));
    // The WebSocket loop connects asynchronously. Invitations retry until Access has
    // observed the Host, so no fixed startup delay is needed here.

    for index in 0..invitation_count() {
        let invitation = create_invitation(&access, &host_id, &identity).await?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file =
            options.open(Path::new(&invitation_dir).join(format!("invitation-{index}.txt")))?;
        writeln!(file, "{}", invitation.pairing_uri)?;
        println!("EXPIRES_AT_{index}={}", invitation.expires_at_unix_ms);
    }
    println!("RELAY_READY=1");

    let fixture_approves = std::env::args().any(|argument| argument == "--approve-fixture-claims");
    let owner_directory = optional("WHALEREIN_HUB_FIXTURE_OWNER_DIR");
    if fixture_approves && owner_directory.is_some() {
        return Err("fixture approval mode is mutually exclusive".into());
    }
    tokio::select! {
        signal = wait_for_shutdown() => signal?,
        _ = async {
            let mut checks = tokio::time::interval(Duration::from_millis(150));
            loop {
                checks.tick().await;
                for request in router.owner_snapshot(Default::default()).pairing_requests {
                    let _ = router.decide_pairing(&request.claim_id, true);
                }
            }
        }, if fixture_approves => {}
        result = async {
            if let Some(directory) = owner_directory.as_deref() {
                run_owner_fixture(
                    Path::new(directory),
                    &router,
                    &access,
                    &config,
                    &mut relay,
                    (&host_id, &identity),
                    (&hub, &instance.public_id),
                ).await?;
            }
            Ok::<_, std::io::Error>(())
        }, if owner_directory.is_some() => result?,
    }
    if let Some(relay) = relay {
        stop_relay(relay).await;
    }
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
