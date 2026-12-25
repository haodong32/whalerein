//! Background session-alert detection and publication.

use super::*;

use crate::transport::router::{Outbound, SessionAlertConfig};

fn approval_request(expires_in_ms: i64) -> crate::ApprovalRequest {
    crate::ApprovalRequest {
        native_id: "approval-1".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "needs access".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + expires_in_ms,
        native_guard: "guard-1".into(),
    }
}

fn native() -> crate::NativeSessionId {
    crate::NativeSessionId("native-1".into())
}

async fn wait_for_background_watch(adapter: &SyntheticAdapter, registration: &str) {
    for _ in 0..300 {
        if adapter.watcher_count(registration) >= 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the background detector did not attach a watch");
}

async fn next_alert(
    receiver: &mut tokio::sync::mpsc::Receiver<Outbound>,
) -> whalerein_proto::SessionAlertSignal {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match receiver.recv().await {
                Some(Outbound::SessionAlert { signal }) => return signal,
                Some(_) => continue,
                None => panic!("transport outbox closed"),
            }
        }
    })
    .await
    .expect("session alert was not published")
}

async fn expect_no_alert(receiver: &mut tokio::sync::mpsc::Receiver<Outbound>, window: Duration) {
    let alert = tokio::time::timeout(window, async {
        loop {
            match receiver.recv().await {
                Some(Outbound::SessionAlert { signal }) => return signal,
                Some(_) => continue,
                None => panic!("transport outbox closed"),
            }
        }
    })
    .await;
    if let Ok(signal) = alert {
        panic!("unexpected session alert: {signal:?}");
    }
}

fn is_truncated_hex(value: &str) -> bool {
    value.len() == 32
        && value
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn fast_config(throttle: Duration) -> SessionAlertConfig {
    SessionAlertConfig {
        tick: Duration::from_millis(10),
        running_throttle: throttle,
        query_timeout: Duration::from_millis(500),
    }
}

#[tokio::test]
async fn monitor_publishes_attention_withdrawal_and_terminal_transitions() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(&hub, shared_spec("reg-alerts").with_runtime_phase("idle")).await;
    let targets = hub.alert_targets().expect("alert targets");
    assert_eq!(targets.len(), 1);
    let session_public = targets[0].session_public.clone();
    let expected_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &session_public,
    );

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-alerts").await;

    // An idle session at baseline emits nothing.
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;

    // The turn starts: one immediately published running signal.
    assert!(adapter.set_runtime_phase("reg-alerts", "running"));
    assert_eq!(
        adapter.emit(
            "reg-alerts",
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: true,
            },
        ),
        1
    );
    let running = next_alert(&mut outbox).await;
    assert_eq!(running.phase, 1, "running");
    assert_eq!(running.host_id, "host-1");
    assert_eq!(running.route_key, expected_route);
    assert_eq!(running.relay_version, RELAY_VERSION);
    assert_eq!(running.pending_count, 0);
    assert!(is_truncated_hex(&running.event_id));

    // An approval appears: attention is published immediately.
    let approval = approval_request(60_000);
    assert!(adapter.set_approvals("reg-alerts", vec![approval.clone()]));
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::ApprovalRequested(approval.clone()),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);
    assert_ne!(awaiting.event_id, running.event_id);

    // A desktop user resolves the approval. The withdrawal to running must not
    // wait for the 50 ms coalescing window.
    assert!(adapter.set_approvals("reg-alerts", Vec::new()));
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::ApprovalResolved {
            native_id: approval.native_id,
        },
    );
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(withdrawn.phase, 1, "running after resolution");
    assert_eq!(withdrawn.pending_count, 0);

    // A failed turn is terminal: the attempt did not commit.
    assert!(adapter.set_runtime_phase("reg-alerts", "idle"));
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-1".into(),
            update: crate::LiveUpdate::Ended {
                committed: false,
                committed_seq: None,
            },
        },
    );
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let failed = next_alert(&mut outbox).await;
    assert_eq!(failed.phase, 5, "failed");
    assert_eq!(failed.pending_count, 0);

    // The next turn committed: completed.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(adapter.set_runtime_phase("reg-alerts", "running"));
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: true,
        },
    );
    let next_running = next_alert(&mut outbox).await;
    assert_eq!(next_running.phase, 1);
    assert!(adapter.set_runtime_phase("reg-alerts", "idle"));
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-2".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(4),
            },
        },
    );
    adapter.emit(
        "reg-alerts",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = next_alert(&mut outbox).await;
    assert_eq!(completed.phase, 4, "completed");
}

#[tokio::test]
async fn monitor_coalesces_running_and_keeps_attention_baseline_silent() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    // The session is already waiting for an approval before the detector opens
    // its watch. That historical state is a baseline, not a transition.
    let mut spec = shared_spec("reg-attention").with_runtime_phase("running");
    spec = spec.with_approval(approval_request(60_000));
    let adapter = attach_spec(&hub, spec).await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(150)));
    wait_for_background_watch(&adapter, "reg-attention").await;
    expect_no_alert(&mut outbox, Duration::from_millis(100)).await;

    // Baseline attention resolves to running: an immediate withdrawal.
    assert!(adapter.set_approvals("reg-attention", Vec::new()));
    adapter.emit(
        "reg-attention",
        crate::SourceEvent::ApprovalResolved {
            native_id: "approval-1".into(),
        },
    );
    let withdrawal = next_alert(&mut outbox).await;
    assert_eq!(withdrawal.phase, 1, "running withdrawal");
    assert_eq!(withdrawal.pending_count, 0);

    // A completed turn is always published, even inside the window.
    adapter.emit(
        "reg-attention",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-1".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(1),
            },
        },
    );
    adapter.emit(
        "reg-attention",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = next_alert(&mut outbox).await;
    assert_eq!(completed.phase, 4, "completed");

    // A rapid new turn inside the running window is coalesced away.
    adapter.emit(
        "reg-attention",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: true,
        },
    );
    expect_no_alert(&mut outbox, Duration::from_millis(120)).await;

    // Past the window the next running transition is published again.
    tokio::time::sleep(Duration::from_millis(180)).await;
    adapter.emit(
        "reg-attention",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let _ = next_alert(&mut outbox).await;
    adapter.emit(
        "reg-attention",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: true,
        },
    );
    let resumed = next_alert(&mut outbox).await;
    assert_eq!(resumed.phase, 1, "running after the window");
}

#[tokio::test]
async fn alert_targets_track_live_checked_sessions_only() {
    let (hub, _router, _device) = fixture().await;
    let adapter = attach_spec(&hub, shared_spec("reg-targets")).await;
    let targets = hub.alert_targets().expect("targets");
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].session_native, "native-1");
    let instance = targets[0].instance.clone();

    hub.set_checked(&instance, false).expect("uncheck");
    assert!(hub.alert_targets().expect("targets").is_empty());

    hub.set_checked(&instance, true).expect("check");
    hub.refresh_inventory(&instance).await.expect("inventory");
    assert_eq!(hub.alert_targets().expect("targets").len(), 1);
    let _ = adapter;
}

#[tokio::test]
async fn alert_targets_skip_offline_instances_and_require_an_authority() {
    let (hub, _router, _device) = fixture().await;
    let _adapter = attach_spec(&hub, shared_spec("reg-offline-target")).await;
    let targets = hub.alert_targets().expect("targets");
    assert_eq!(targets.len(), 1);
    let instance = targets[0].instance.clone();
    hub.mark_offline(&instance).expect("offline");
    assert!(hub.alert_targets().expect("targets").is_empty());
    // A fenced watch for an offline instance is refused with the same class a
    // Device watch would see.
    match hub.alert_attached(&targets[0]) {
        Err(crate::HubError::Offline) => {}
        Err(other) => panic!("offline fence error = {other:?}"),
        Ok(_) => panic!("an offline instance must not resolve an attached connection"),
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let no_authority = Hub::open(HubConfig::new(dir.path().join("hub"))).expect("hub");
    assert!(no_authority.alert_targets().expect("targets").is_empty());
}

#[tokio::test]
async fn alert_attached_rejects_a_target_from_another_authority() {
    let (hub, _router, _device) = fixture().await;
    let _adapter = attach_spec(&hub, shared_spec("reg-authority")).await;
    let mut target = hub.alert_targets().expect("targets").remove(0);
    target.authority = "cloud:other:workspace".into();
    match hub.alert_attached(&target) {
        Err(crate::HubError::StaleTarget) => {}
        Err(other) => panic!("foreign authority error = {other:?}"),
        Ok(_) => panic!("a foreign-authority target must be refused"),
    }
}

#[tokio::test]
async fn monitor_does_not_publish_without_a_transport_outbox() {
    let (hub, router, _device) = fixture().await;
    let _adapter = attach_spec(
        &hub,
        shared_spec("reg-offline").with_runtime_phase("running"),
    )
    .await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(5)));
    assert!(router
        .session_alerts_started
        .load(std::sync::atomic::Ordering::SeqCst));
    // A second enable is a no-op and must not panic or spawn a second monitor.
    router.enable_session_alerts();
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn idle_run_phase_false_does_not_emit_spurious_completed() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-idle-false").with_runtime_phase("idle"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-idle-false").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    // Repeated running: false while already idle must not emit a completed alert.
    assert_eq!(
        adapter.emit(
            "reg-idle-false",
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: false,
            },
        ),
        1
    );
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
}

#[tokio::test]
async fn approval_update_is_not_dropped_when_read_running_blocks() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-state-blocked").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(10),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(80),
    });
    wait_for_background_watch(&adapter, "reg-state-blocked").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    // Block read_state so read_running would time out; approval updates only
    // query attention counts and must still be published immediately.
    let gate = crate::synthetic::Gate::new();
    assert!(adapter.arm_state_gate("reg-state-blocked", gate.clone()));

    let approval = approval_request(60_000);
    assert!(adapter.set_approvals("reg-state-blocked", vec![approval.clone()]));
    adapter.emit(
        "reg-state-blocked",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);
    gate.release();
}
