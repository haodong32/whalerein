//! Routed-source contract tests owned by the client layer.
//!
//! These cover the behaviour Core can prove by itself: negotiation, instance
//! selection, origin metadata, cache identity and the public approval guard.
//! Host-side sharing, inventory completeness and native guards are asserted by
//! the Host suites, not here.

use super::test_support::{core, key};
use super::*;
use crate::api::test_support::FakeAccess;
use crate::api::{PairingDecision, SourceAvailability};

fn proto_instance(
    id: &str,
    availability: whalerein_proto::SourceAvailability,
    checked: bool,
) -> whalerein_proto::SourceInstance {
    whalerein_proto::SourceInstance {
        agent_id: id.into(),
        product: "codex".into(),
        name: format!("{id} label"),
        availability: availability as i32,
        capabilities: Some(whalerein_proto::SourceCapabilities {
            history: true,
            live_text: true,
            approvals: true,
            model_selection: true,
            session_fork: true,
            ..Default::default()
        }),
        checked,
        store_scope: "isolated".into(),
        ..Default::default()
    }
}

fn online(id: &str) -> whalerein_proto::SourceInstance {
    proto_instance(id, whalerein_proto::SourceAvailability::SourceOnline, true)
}

fn proto_session(id: &str, instance: &str, title: &str) -> whalerein_proto::SessionSummary {
    whalerein_proto::SessionSummary {
        session_id: id.into(),
        title: title.into(),
        cwd: "/work".into(),
        updated_at_unix_ms: 10,
        running: true,
        agent_available: true,
        instance_id: instance.into(),
        source_capabilities: Some(whalerein_proto::SourceCapabilities {
            model_selection: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn routed(
    access: &FakeAccess,
    dir: &tempfile::TempDir,
    version: u32,
    sources: Vec<whalerein_proto::SourceInstance>,
) -> Core {
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = version;
        host.sources = sources;
        host.session_create_supported = true;
    }
    let (client, _) = core(dir.path());
    client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    client
}

fn routed_approval(
    approval_id: &str,
    session_id: &str,
    instance_id: &str,
    version: i64,
    expires_at_unix_ms: i64,
) -> (whalerein_proto::Approval, Vec<u8>) {
    let digest = crate::security::approval_digest(
        approval_id,
        session_id,
        "bash",
        "call-1",
        "fixture",
        "",
        "",
        "",
        "unavailable",
        version,
        expires_at_unix_ms,
    );
    (
        whalerein_proto::Approval {
            approval_id: approval_id.into(),
            session_id: session_id.into(),
            tool_name: "bash".into(),
            call_id: "call-1".into(),
            reason: "fixture".into(),
            digest: digest.to_vec(),
            version,
            expires_at_unix_ms,
            state: whalerein_proto::ApprovalState::Pending as i32,
            instance_id: instance_id.into(),
            ..Default::default()
        },
        digest.to_vec(),
    )
}

// AC-12.protocol-mismatch-rejected
#[tokio::test]
async fn a_legacy_host_serves_base_operations_and_is_refused_routed_ones() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 0, Vec::new()).await;

    // Base session operations do not need the routed contract and still work.
    // The hello advertised this client's routed version.
    assert_eq!(client.sessions("host-1").await.unwrap().sessions.len(), 1);
    assert_eq!(client.routing_version("host-1"), 0);
    assert_eq!(access.host.lock().unwrap().last_hello_routing_version, 1);
    assert!(matches!(
        client
            .create_session("host-1", CreateSessionInput::default())
            .await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert_eq!(access.host.lock().unwrap().create_calls, 0);

    // A routed catalog or selector cannot be served without the contract.
    assert!(matches!(
        client.list_sources("host-1").await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(matches!(
        client
            .create_session_in("host-1", CreateSessionInput::default(), Some("inst-a"))
            .await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(matches!(
        client.list_models_in("host-1", Some("inst-a")).await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(matches!(
        client.sessions_for("host-1", Some("inst-a")).await,
        Err(CoreError::ProtocolIncompatible)
    ));
    // A decision needs the routed approval read and the public digest, so a
    // legacy peer is refused before any approval is read or sent.
    assert!(matches!(
        client.approve("host-1", "approval-1", &[0xab; 32], 3).await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(access.host.lock().unwrap().approval_queries.is_empty());
    // None of the refused routed operations dispatched a source call.
    assert_eq!(access.host.lock().unwrap().create_calls, 0);
    assert_eq!(access.host.lock().unwrap().list_sources_calls, 0);
}

// AC-12.protocol-mismatch-rejected
#[tokio::test]
async fn a_newer_routed_contract_is_rejected_at_the_handshake() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 2, vec![online("inst-a")]).await;
    let error = client.sessions("host-1").await.unwrap_err();
    assert!(
        matches!(error, CoreError::ProtocolIncompatible),
        "{error:?}"
    );
    assert_eq!(error.exit_code(), 9);
}

// AC-12.zero
#[tokio::test]
async fn zero_eligible_instances_produce_an_actionable_unavailable_error() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    // Checked-but-offline and unchecked-online rows are both ineligible.
    let client = routed(
        &access,
        &dir,
        1,
        vec![
            proto_instance(
                "inst-offline",
                whalerein_proto::SourceAvailability::SourceOffline,
                true,
            ),
            proto_instance(
                "inst-unchecked",
                whalerein_proto::SourceAvailability::SourceOnline,
                false,
            ),
        ],
    )
    .await;

    for error in [
        client
            .create_session_in("host-1", CreateSessionInput::default(), None)
            .await
            .unwrap_err(),
        client.list_models_in("host-1", None).await.unwrap_err(),
    ] {
        assert!(matches!(error, CoreError::InstanceUnavailable { .. }));
        assert_eq!(error.code(), "instance_unavailable");
        assert_eq!(error.exit_code(), 8);
        assert_eq!(error.action(), "resync");
    }
    assert_eq!(access.host.lock().unwrap().create_calls, 0);
    // Listing is read-only and can show an authorized offline Agent's last
    // inventory even when the Agent cannot accept creation or model queries.
    let mut session = proto_session("offline-session", "inst-offline", "Saved on Host");
    session.agent_available = false;
    access.host.lock().unwrap().sessions = vec![session];
    let listing = client
        .sessions_for("host-1", Some("inst-offline"))
        .await
        .unwrap();
    assert_eq!(listing.sessions.len(), 1);
    assert!(!listing.sessions[0].agent_available);
}

// AC-12.one
#[tokio::test]
async fn one_eligible_instance_is_used_directly() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    {
        let mut host = access.host.lock().unwrap();
        host.sessions = vec![proto_session("session-1", "inst-a", "fixture")];
    }

    let created = client
        .create_session_in("host-1", CreateSessionInput::default(), None)
        .await
        .unwrap();
    assert_eq!(created.status, OnlineStatus::Succeeded);
    {
        let host = access.host.lock().unwrap();
        assert_eq!(host.last_create_input.as_ref().unwrap().agent_id, "inst-a");
    }
    client.list_models_in("host-1", None).await.unwrap();
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_list_models_instance
            .as_deref(),
        Some("inst-a")
    );
    let list = client.sessions_for("host-1", Some("inst-a")).await.unwrap();
    assert_eq!(list.sessions[0].instance_id, "inst-a");
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_list_sessions_instance
            .as_deref(),
        Some("inst-a")
    );
}

// AC-12.multiple
#[tokio::test]
async fn several_eligible_instances_require_an_explicit_selection() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a"), online("inst-b")]).await;

    let error = client
        .create_session_in("host-1", CreateSessionInput::default(), None)
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::SelectionRequired { .. }));
    assert_eq!(error.code(), "selection_required");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(error.action(), "fix_input");
    assert!(error.to_string().contains("inst-a"));
    assert!(error.to_string().contains("inst-b"));
    assert_eq!(access.host.lock().unwrap().create_calls, 0);

    // The named choice is honoured.
    client
        .create_session_in("host-1", CreateSessionInput::default(), Some("inst-b"))
        .await
        .unwrap();
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_create_input
            .as_ref()
            .unwrap()
            .agent_id,
        "inst-b"
    );
}

// AC-12.create-name: documented CLI selector resolves an exact display name.
#[tokio::test]
async fn session_create_resolves_an_agent_display_name_to_its_stable_id() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a"), online("inst-b")]).await;

    client
        .create_session_in(
            "host-1",
            CreateSessionInput::default(),
            Some("inst-a label"),
        )
        .await
        .expect("an exact unique Agent display name must resolve for session create");
    let host = access.host.lock().unwrap();
    assert_eq!(host.last_create_input.as_ref().unwrap().agent_id, "inst-a");
    assert_eq!(host.create_calls, 1);
}

/// A selector that is already a stable Agent id in the cached catalog keeps the
/// single-RTT create path; only names or unknown selectors read the catalog.
#[tokio::test]
async fn session_create_keeps_one_round_trip_for_a_cached_stable_agent_id() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a"), online("inst-b")]).await;
    client.list_sources("host-1").await.unwrap();
    access.host.lock().unwrap().list_sources_calls = 0;

    client
        .create_session_in("host-1", CreateSessionInput::default(), Some("inst-a"))
        .await
        .unwrap();
    let host = access.host.lock().unwrap();
    assert_eq!(
        host.list_sources_calls, 0,
        "a cached stable Agent id must not re-read the catalog before create"
    );
    assert_eq!(host.last_create_input.as_ref().unwrap().agent_id, "inst-a");
}

// AC-12.zero (named) and AC-12.multiple
#[tokio::test]
async fn a_named_unavailable_or_unknown_instance_is_rejected_before_dispatch() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(
        &access,
        &dir,
        1,
        vec![
            online("inst-a"),
            proto_instance(
                "inst-stale",
                whalerein_proto::SourceAvailability::SourceStale,
                true,
            ),
        ],
    )
    .await;

    for selector in ["inst-stale", "inst-missing"] {
        let error = client
            .create_session_in("host-1", CreateSessionInput::default(), Some(selector))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::InstanceUnavailable { .. }));
        assert!(error.to_string().contains(selector));
    }
    assert_eq!(access.host.lock().unwrap().create_calls, 0);
}

// AC-12.source-specific-models
#[tokio::test]
async fn source_specific_model_operations_carry_the_selected_instance() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a"), online("inst-b")]).await;
    {
        let mut host = access.host.lock().unwrap();
        host.sessions = vec![proto_session("session-1", "inst-a", "fixture")];
    }

    client
        .list_models_in("host-1", Some("inst-b"))
        .await
        .unwrap();
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_list_models_instance
            .as_deref(),
        Some("inst-b")
    );

    client
        .select_session_model_in(
            &key("host-1", "session-1"),
            "provider",
            "model",
            None,
            Some("inst-a"),
        )
        .await
        .unwrap();
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_select_model_instance
            .as_deref(),
        Some("inst-a")
    );
}

// AC-12.capability-absent
#[tokio::test]
async fn an_absent_capability_is_rejected_before_invocation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    {
        let mut host = access.host.lock().unwrap();
        host.model_selection_available = false;
        host.session_create_supported = false;
        host.sessions = vec![proto_session("session-1", "inst-a", "fixture")];
    }

    assert!(matches!(
        client.list_models_in("host-1", Some("inst-a")).await,
        Err(CoreError::Unsupported)
    ));
    assert_eq!(access.host.lock().unwrap().last_list_models_instance, None);
    assert!(matches!(
        client
            .select_session_model_in(
                &key("host-1", "session-1"),
                "provider",
                "model",
                None,
                Some("inst-a"),
            )
            .await,
        Err(CoreError::Unsupported)
    ));
    assert_eq!(access.host.lock().unwrap().last_select_model_instance, None);
    assert!(matches!(
        client
            .create_session_in("host-1", CreateSessionInput::default(), Some("inst-a"))
            .await,
        Err(CoreError::Unsupported)
    ));
    assert_eq!(access.host.lock().unwrap().create_calls, 0);
}

// AC-12.catalog-read-right
#[tokio::test]
async fn the_catalog_requires_a_read_right_and_grants_no_approval_right() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    {
        let mut host = access.host.lock().unwrap();
        host.list_sources_error = Some(whalerein_proto::ErrorCode::PolicyDenied);
    }
    let error = client.list_sources("host-1").await.unwrap_err();
    assert_eq!(error.code(), "policy_denied");
    assert_eq!(error.exit_code(), 4);

    // Catalog capability discovery (which advertises approvals) does not grant
    // approval authority: the failed disclosure stops the decision and no
    // resolve command reaches the Host.
    let (approval, digest) = routed_approval("approval-1", "session-1", "inst-a", 3, 10);
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![approval];
    }
    let error = client
        .approve("host-1", "approval-1", &digest, 3)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "policy_denied");
    assert!(access.host.lock().unwrap().approval_resolutions.is_empty());
}

// AC-12.unclassified-denied
#[tokio::test]
async fn an_unclassified_operation_is_denied_before_dispatch() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    let error = client
        .query("host-1", RequestPayload { payload: None })
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::Unsupported));
    assert_eq!(error.exit_code(), 9);
    assert_eq!(access.host.lock().unwrap().query_attempts, 0);
}

// AC-11.cache-watch-isolation and AC-12.one
#[tokio::test]
async fn session_origin_metadata_never_replaces_the_public_cache_identity() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a"), online("inst-b")]).await;
    {
        let mut host = access.host.lock().unwrap();
        // Two instances expose sessions with the same display label and cwd.
        // The Hub issues distinct public session ids; the client caches and
        // addresses only those public identities.
        host.sessions = vec![
            proto_session("public-a", "inst-a", "same label"),
            proto_session("public-b", "inst-b", "same label"),
        ];
    }

    let list = client.sessions("host-1").await.unwrap();
    assert_eq!(list.sessions.len(), 2);
    let origins: Vec<_> = list
        .sessions
        .iter()
        .map(|session| (session.session_id.as_str(), session.instance_id.as_str()))
        .collect();
    assert!(origins.contains(&("public-a", "inst-a")));
    assert!(origins.contains(&("public-b", "inst-b")));

    // The cache keeps both rows and keys them by the public identity only.
    let cached = client.cached_sessions("host-1").unwrap();
    assert_eq!(cached.len(), 2);
    assert!(cached
        .iter()
        .any(|row| row.session_id == "public-a" && row.instance_id == "inst-a"));
    assert!(cached
        .iter()
        .any(|row| row.session_id == "public-b" && row.instance_id == "inst-b"));
    assert_eq!(
        client
            .get_session(&key("host-1", "public-a"))
            .await
            .unwrap()
            .instance_id,
        "inst-a"
    );

    let filtered = client.sessions_for("host-1", Some("inst-b")).await.unwrap();
    assert_eq!(filtered.sessions.len(), 1);
    assert_eq!(filtered.sessions[0].session_id, "public-b");
    assert_eq!(client.cached_sessions("host-1").unwrap().len(), 2);
    {
        let mut host = access.host.lock().unwrap();
        assert_eq!(host.last_list_sessions_instance.as_deref(), Some("inst-b"));
        host.sessions
            .retain(|session| session.instance_id != "inst-b");
    }
    assert!(client
        .sessions_for("host-1", Some("inst-b"))
        .await
        .unwrap()
        .sessions
        .is_empty());
    let cached = client.cached_sessions("host-1").unwrap();
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].session_id, "public-a");
    let offline = client
        .cached_session_inventory(
            &crate::api::SessionListRequest {
                instance_id: Some("inst-a".into()),
                ..crate::api::SessionListRequest::first_page("host-1")
            },
            CoreError::HostOffline,
        )
        .unwrap();
    assert_eq!(offline.sessions[0].instance_id, "inst-a");
    assert_eq!(offline.source, "cache");
    // The Host cache exists but this Agent has no cached rows. That is an
    // empty Agent inventory, not a transport failure.
    let empty_agent = client
        .cached_session_inventory(
            &crate::api::SessionListRequest {
                instance_id: Some("inst-b".into()),
                ..crate::api::SessionListRequest::first_page("host-1")
            },
            CoreError::HostOffline,
        )
        .unwrap();
    assert!(empty_agent.sessions.is_empty());
    assert_eq!(empty_agent.source, "cache");
}

#[tokio::test]
async fn an_offline_named_agent_listing_falls_back_to_cached_rows_after_restart() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.sources = vec![online("inst-a"), online("inst-b")];
        host.sessions = vec![
            proto_session("public-a", "inst-a", "a"),
            proto_session("public-b", "inst-b", "b"),
        ];
    }
    let (client, secrets) = core(dir.path());
    client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // Warm the filtered cache and its per-Agent membership while online.
    let live = client.sessions_for("host-1", Some("inst-b")).await.unwrap();
    assert_eq!(live.sessions.len(), 1);
    assert_eq!(live.sessions[0].session_id, "public-b");
    drop(client);

    access.host.lock().unwrap().host_online = false;
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    // A fresh process has no cached channel or catalog, so routing
    // negotiation cannot run; the named-Agent listing must still serve the
    // cached filtered inventory.
    let offline = reopened
        .sessions_for("host-1", Some("inst-b"))
        .await
        .unwrap();
    assert_eq!(offline.source, "cache");
    assert!(!offline.complete);
    assert_eq!(offline.sessions.len(), 1);
    assert_eq!(offline.sessions[0].session_id, "public-b");
    assert_eq!(offline.sessions[0].instance_id, "inst-b");
}

// AC-12/AC-13 scoped catalog state
#[tokio::test]
async fn catalog_cache_advances_only_with_the_visibility_generation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    {
        let mut host = access.host.lock().unwrap();
        host.visibility_generation = 5;
    }
    let first = client.list_sources("host-1").await.unwrap();
    assert_eq!(first.visibility_generation, 5);
    assert_eq!(first.instances.len(), 1);

    // A delayed response from an older generation cannot roll the view back.
    {
        let mut host = access.host.lock().unwrap();
        host.visibility_generation = 4;
        host.sources = vec![online("inst-old")];
    }
    let stale = client.list_sources("host-1").await.unwrap();
    assert_eq!(stale.visibility_generation, 5);
    assert_eq!(stale.instances[0].agent_id, "inst-a");
    assert_eq!(
        client.cached_sources("host-1").unwrap().instances[0].agent_id,
        "inst-a"
    );

    // A newer generation replaces the cached scope.
    {
        let mut host = access.host.lock().unwrap();
        host.visibility_generation = 6;
        host.sources = vec![online("inst-b")];
    }
    let fresh = client.list_sources("host-1").await.unwrap();
    assert_eq!(fresh.visibility_generation, 6);
    assert_eq!(fresh.instances[0].agent_id, "inst-b");
    assert!(fresh.instances[0].capabilities.history);
}

// AC-26.public-digest-vectors, AC-26.review-changed, AC-26.stale-native-guard
#[tokio::test]
async fn routed_approvals_verify_the_public_v2_digest_before_dispatch() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    let (approval, digest) = routed_approval("approval-1", "session-1", "inst-a", 3, 10);
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![approval];
    }

    // The public digest (over public ids and reviewed facts) is accepted.
    client
        .approve("host-1", "approval-1", &digest, 3)
        .await
        .unwrap();
    {
        let host = access.host.lock().unwrap();
        assert_eq!(host.approval_resolutions.len(), 1);
        assert_eq!(host.approval_resolutions[0].1, "approval-1");
    }

    // A forged public digest is refused without a decision.
    let error = client
        .approve("host-1", "approval-1", &[0x11; 32], 3)
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::ApprovalDigestMismatch));
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert_eq!(error.exit_code(), 8);

    // A stale version is refused without a decision.
    let error = client
        .approve("host-1", "approval-1", &digest, 4)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "approval_version_mismatch");

    // A digest from the retired seven-field reviewed-facts contract can never
    // resolve a routed approval, even when the ids and version match. That
    // contract was removed when the review facts were folded into the routed
    // v2 digest; reconstruct its canonical value here so the test still proves
    // an old-form digest is not accepted. (Calling `approval_digest` with empty
    // review facts would now produce the *current* digest, not the legacy one.)
    let legacy =
        crate::util::sha256(b"whalerein/v2/approval|approval-1|session-1|bash|call-1|fixture|3|10");
    assert_ne!(legacy.as_slice(), digest.as_slice());
    let error = client
        .approve("host-1", "approval-1", &legacy, 3)
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::ApprovalDigestMismatch));
    assert_eq!(access.host.lock().unwrap().approval_resolutions.len(), 1);
}

// AC-26.review-changed (facts bound by the routed v2 vector)
#[tokio::test]
async fn a_changed_reviewed_fact_invalidates_the_public_digest() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    let (mut approval, reviewed_digest) =
        routed_approval("approval-1", "session-1", "inst-a", 3, 10);
    // The Host now reports a different reason and its matching public digest.
    let changed = crate::security::approval_digest(
        "approval-1",
        "session-1",
        "bash",
        "call-1",
        "changed after review",
        "",
        "",
        "",
        "unavailable",
        3,
        10,
    );
    approval.reason = "changed after review".into();
    approval.digest = changed.to_vec();
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![approval];
    }
    let error = client
        .approve("host-1", "approval-1", &reviewed_digest, 3)
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::ApprovalDigestMismatch));
    assert!(access.host.lock().unwrap().approval_resolutions.is_empty());
}

// AC-26.same-id-two-instances and AC-26.session-collision
#[tokio::test]
async fn colliding_native_approval_ids_stay_distinct_public_approvals() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a"), online("inst-b")]).await;
    let (first, first_digest) = routed_approval("approval-a", "session-a", "inst-a", 3, 10);
    let (second, second_digest) = routed_approval("approval-b", "session-b", "inst-b", 3, 10);
    {
        let mut host = access.host.lock().unwrap();
        // Same native call identity in two instances.
        host.approvals = vec![first, second];
    }
    client
        .approve("host-1", "approval-b", &second_digest, 3)
        .await
        .unwrap();
    assert_eq!(
        access.host.lock().unwrap().approval_resolutions[0].1,
        "approval-b"
    );
    // The other public identity still only accepts its own digest.
    let error = client
        .approve("host-1", "approval-a", &first_digest, 4)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "approval_version_mismatch");
}

// AC-26.unshared-hidden
#[tokio::test]
async fn an_unshared_routed_approval_is_unavailable_before_dispatch() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    let (approval, digest) = routed_approval("approval-1", "session-1", "inst-gone", 3, 10);
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![approval];
    }
    let error = client
        .approve("host-1", "approval-1", &digest, 3)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unavailable", "{error:?}");
    assert!(access.host.lock().unwrap().approval_resolutions.is_empty());
}

#[tokio::test]
async fn resolve_approval_awaits_terminal_settlement_and_leaves_zero_pending_commands() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    let (approval, digest) = routed_approval("approval-1", "session-1", "inst-a", 3, 10);
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![approval];
        host.pending_result_polls = 1;
    }
    let handle = client
        .approve("host-1", "approval-1", &digest, 3)
        .await
        .expect("approval should await terminal settlement");
    assert_eq!(handle.status, OnlineStatus::Succeeded);
    let report = client.doctor().unwrap();
    assert_eq!(
        report.commands.non_terminal, 0,
        "resolved approval must not leave a stuck host_accepted row in local SQLite"
    );
}

#[tokio::test]
async fn resolve_approval_maps_async_terminal_payload_digest_mismatch() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = routed(&access, &dir, 1, vec![online("inst-a")]).await;
    let (approval, _digest) = routed_approval("approval-1", "session-1", "inst-a", 3, 10);
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![approval];
        host.pending_result_polls = 1;
    }
    let error = client
        .approve("host-1", "approval-1", &[0x11; 32], 3)
        .await
        .unwrap_err();
    assert!(
        matches!(error, CoreError::ApprovalDigestMismatch),
        "async terminal payload_digest_mismatch must map to ApprovalDigestMismatch, got {error:?}"
    );
}

// AC-12.origin metadata survives serialization for CLI/mobile JSON.
#[test]
fn source_catalog_and_session_origin_serialize_without_native_ids() {
    let catalog = SourceCatalog::from(whalerein_proto::SourceCatalog {
        visibility_generation: 7,
        instances: vec![online("inst-a")],
        routing_version: 1,
    });
    let json = serde_json::to_value(&catalog).unwrap();
    assert_eq!(json["instances"][0]["agent_id"], "inst-a");
    assert_eq!(json["instances"][0]["availability"], "online");
    assert_eq!(json["routing_version"], 1);

    let summary = SessionSummary::from(proto_session("public-a", "inst-a", "title"));
    assert_eq!(summary.instance_id, "inst-a");
    assert!(SourceAvailability::Online.as_str() == "online");
}
