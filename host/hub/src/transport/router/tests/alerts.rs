//! Background session-alert detection and publication.

use super::*;

use crate::transport::router::{Outbound, OverflowSignal, SessionAlertConfig};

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

fn approval_named(native_id: &str, expires_in_ms: i64) -> crate::ApprovalRequest {
    let mut request = approval_request(expires_in_ms);
    request.native_id = native_id.to_owned();
    request.native_guard = format!("guard-{native_id}");
    request
}

fn question_named(native_id: &str, expires_in_ms: i64) -> crate::QuestionRequest {
    crate::QuestionRequest {
        native_id: native_id.into(),
        session: native(),
        turn: None,
        prompt: "Pick one".into(),
        options: vec![crate::QuestionOption {
            id: "a".into(),
            label: "Alpha".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + expires_in_ms,
        native_guard: format!("guard-{native_id}"),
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

async fn wait_for_approval_inventory_attempt(adapter: &SyntheticAdapter, registration: &str) {
    for _ in 0..300 {
        if adapter.approval_list_reads(registration) >= 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the background detector did not attempt an approval inventory read");
}

/// Wait for a baseline retry to sample the run phase. Returns `false` when the
/// detector never retried so a regression still fails on its user-visible
/// assertion instead of timing out in test setup.
async fn wait_for_baseline_retry(adapter: &SyntheticAdapter, registration: &str) -> bool {
    wait_for_state_reads(adapter, registration, 1).await
}

/// Wait until the detector has sampled the run phase `expected` times. Returns
/// `false` instead of panicking so a missing retry fails on the contract
/// assertion that names the missing behaviour.
async fn wait_for_state_reads(
    adapter: &SyntheticAdapter,
    registration: &str,
    expected: usize,
) -> bool {
    for _ in 0..100 {
        if adapter.state_reads(registration) >= expected {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

/// Wait until the detector has attempted an approval inventory read `expected`
/// times. Returns `false` on timeout for the same reason as
/// [`wait_for_state_reads`].
async fn wait_for_approval_inventory_reads(
    adapter: &SyntheticAdapter,
    registration: &str,
    expected: usize,
) -> bool {
    for _ in 0..100 {
        if adapter.approval_list_reads(registration) >= expected {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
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
        ..Default::default()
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
async fn fallback_monitor_does_not_mark_a_running_turn_idle_on_attempt_end() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let registration = "reg-attempt-ended";
    let adapter = attach_spec(&hub, shared_spec(registration).with_runtime_phase("idle")).await;
    let targets = hub.alert_targets().expect("alert targets");
    let target = targets[0].clone();

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, registration).await;

    assert!(adapter.set_runtime_phase(registration, "running"));
    assert_eq!(
        adapter.emit(
            registration,
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: true,
            },
        ),
        1
    );
    let running = next_alert(&mut outbox).await;
    assert_eq!(running.phase, 1, "running");
    let before = hub
        .store()
        .session_by_public(&target.authority, &target.session_public)
        .expect("read session")
        .expect("session row");
    assert!(before.running);

    // A settled native attempt is not the turn boundary. The fallback monitor
    // must keep the session running until the adapter reports the turn phase.
    assert!(
        adapter.emit(
            registration,
            crate::SourceEvent::Live {
                session: native(),
                attempt: "attempt-step".into(),
                update: crate::LiveUpdate::Ended {
                    committed: true,
                    committed_seq: Some(1),
                },
            },
        ) >= 1
    );
    // SessionWithdrawn ends the watch after every preceding event has been
    // consumed, giving the test a deterministic completion barrier.
    for _ in 0..1000 {
        adapter.emit(
            registration,
            crate::SourceEvent::SessionWithdrawn {
                native_id: native(),
            },
        );
        if adapter.watcher_count(registration) == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(adapter.watcher_count(registration), 0);
    let after = hub
        .store()
        .session_by_public(&target.authority, &target.session_public)
        .expect("read session after attempt end")
        .expect("session row after attempt end");
    assert!(
        after.running,
        "an attempt-level Live Ended must not mark the running turn idle"
    );
    assert_eq!(
        after.updated_at_unix_ms, before.updated_at_unix_ms,
        "an attempt-level Live Ended must not advance the turn completion watermark"
    );
}

/// A continuously running turn stops changing phase, so the monitor refreshes
/// the announced `running` phase with a low-frequency keepalive on the existing
/// tick. A keepalive is best effort and must never enter the retained-transition
/// buffer.
#[tokio::test]
async fn monitor_publishes_running_heartbeats_without_retaining_them() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-heartbeat").with_runtime_phase("running"),
    )
    .await;
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(10),
        running_throttle: Duration::from_millis(20),
        running_heartbeat: Duration::from_millis(120),
        ..Default::default()
    });
    wait_for_background_watch(&adapter, "reg-heartbeat").await;

    // The state that already existed when the watch opened is a silent
    // baseline, so attaching must not emit a keepalive immediately.
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    let first = tokio::time::timeout(Duration::from_secs(2), next_alert(&mut outbox))
        .await
        .expect("a continuously running turn must emit a keepalive");
    assert_eq!(first.phase, 1, "running keepalive");
    assert_eq!(
        first.host_id, "host-1",
        "a keepalive is stamped with the publishing Host identity like every \
         other transition signal, because Access validates it"
    );
    assert_eq!(first.pending_count, 0);
    assert!(is_truncated_hex(&first.event_id));

    let second = tokio::time::timeout(Duration::from_secs(2), next_alert(&mut outbox))
        .await
        .expect("the keepalive must repeat while the turn keeps running");
    assert_eq!(second.phase, 1, "running keepalive");
    assert_eq!(second.host_id, "host-1");
    assert_ne!(
        first.event_id, second.event_id,
        "each keepalive must carry a fresh transition id"
    );
    assert_eq!(
        router.retained_session_alert_count(),
        0,
        "keepalives are delivered directly and never retained for replay"
    );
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
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-offline").with_runtime_phase("running"),
    )
    .await;
    // A lost WebSocket detaches the transport outbox; there is nowhere to
    // forward a transition, so the monitor must stay idle and open no watch.
    router.note_cloud_lost();
    let detached = matches!(
        tokio::time::timeout(Duration::from_millis(200), outbox.recv()).await,
        Ok(None)
    );
    assert!(detached, "the lost connection's outbox must be detached");

    router.enable_session_alerts_with(fast_config(Duration::from_millis(5)));
    assert!(router
        .session_alerts_started
        .load(std::sync::atomic::Ordering::SeqCst));
    // A second enable is a no-op and must not panic or spawn a second monitor.
    router.enable_session_alerts();
    // Several monitor ticks pass without an outbox. Watching and then dropping
    // transitions would still add a watcher, so assert the watch set stays
    // empty rather than only checking the started flag.
    for _ in 0..40 {
        assert_eq!(
            adapter.watcher_count("reg-offline"),
            0,
            "the detector must not watch sessions while the transport outbox is detached"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A transition emitted while disconnected is never consumed by a watch.
    assert_eq!(
        adapter.emit(
            "reg-offline",
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: true,
            },
        ),
        0
    );

    // Installing a replacement connection re-arms detection: the monitor
    // opens its watch and forwards transitions from the new baseline.
    let (replacement_tx, mut replacement) = tokio::sync::mpsc::channel(16);
    router.set_outbox(replacement_tx, std::sync::Arc::new(OverflowSignal::new()));
    wait_for_background_watch(&adapter, "reg-offline").await;
    expect_no_alert(&mut replacement, Duration::from_millis(60)).await;
    assert_eq!(
        adapter.emit(
            "reg-offline",
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: false,
            },
        ),
        1
    );
    let completed = next_alert(&mut replacement).await;
    assert_eq!(
        completed.phase, 4,
        "a transition after a replacement connection re-baselines"
    );
}

/// A failed opening-inventory read must not leave the tracker permanently
/// believing an active session is idle. Once the source recovers, the retried
/// baseline must restore the running state so the turn's `completed`
/// transition is still published.
#[tokio::test]
async fn failed_baseline_read_is_retried_so_a_later_completion_is_published() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-baseline-running")
            .with_runtime_phase("running")
            .with_approval_list_error(|| {
                crate::AdapterError::Transport("inventory unavailable".into())
            }),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-baseline-running").await;
    wait_for_approval_inventory_attempt(&adapter, "reg-baseline-running").await;
    // The baseline read failed before it could sample the run phase.
    assert_eq!(
        adapter.state_reads("reg-baseline-running"),
        0,
        "the baseline read must have failed at the inventory step"
    );

    assert!(adapter.set_approval_list_error("reg-baseline-running", None));
    // A healthy retry installs the running baseline silently: the state that
    // already existed when the watch opened is not a transition.
    let _ = wait_for_baseline_retry(&adapter, "reg-baseline-running").await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;

    assert!(adapter.set_runtime_phase("reg-baseline-running", "idle"));
    adapter.emit(
        "reg-baseline-running",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-baseline".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(1),
            },
        },
    );
    adapter.emit(
        "reg-baseline-running",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("a turn that ends after a recovered baseline must publish completed");
    assert_eq!(completed.phase, 4, "completed");
    assert_eq!(completed.pending_count, 0);
}

/// The same retried baseline feeds attention withdrawal: an attention alert
/// raised after a failed baseline must still withdraw to `running` when the
/// desktop resolves it, instead of leaving a stale attention card behind.
#[tokio::test]
async fn failed_baseline_read_is_retried_so_a_resolved_attention_alert_withdraws() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-baseline-attention")
            .with_runtime_phase("running")
            .with_approval_list_error(|| {
                crate::AdapterError::Transport("inventory unavailable".into())
            }),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-baseline-attention").await;
    wait_for_approval_inventory_attempt(&adapter, "reg-baseline-attention").await;
    assert!(adapter.set_approval_list_error("reg-baseline-attention", None));
    let _ = wait_for_baseline_retry(&adapter, "reg-baseline-attention").await;

    let approval = approval_named("approval-baseline", 60_000);
    assert!(adapter.set_approvals("reg-baseline-attention", vec![approval.clone()]));
    adapter.emit(
        "reg-baseline-attention",
        crate::SourceEvent::ApprovalRequested(approval.clone()),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);

    assert!(adapter.set_approvals("reg-baseline-attention", Vec::new()));
    adapter.emit(
        "reg-baseline-attention",
        crate::SourceEvent::ApprovalResolved {
            native_id: approval.native_id,
        },
    );
    let withdrawn = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("a resolved approval must withdraw the attention alert after a recovered baseline");
    assert_eq!(withdrawn.phase, 1, "running after resolution");
    assert_eq!(withdrawn.pending_count, 0);
}

/// The baseline read can also fail after the inventory reads because the run
/// phase read stalls. The tick retry must still install the baseline once the
/// source answers, so the active turn's later completion is not attributed to
/// an already-idle session.
#[tokio::test]
async fn timed_out_baseline_run_phase_read_is_retried_so_a_later_completion_is_published() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let gate = crate::synthetic::Gate::new();
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-baseline-stalled")
            .with_runtime_phase("running")
            .with_state_gate(gate.clone()),
    )
    .await;

    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(10),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(80),
        ..Default::default()
    });
    wait_for_background_watch(&adapter, "reg-baseline-stalled").await;
    // The baseline read is stalled on the run-phase sample and will time out.
    tokio::time::timeout(Duration::from_secs(2), gate.wait_entered())
        .await
        .expect("the baseline read must reach the run-phase sample");
    assert_eq!(adapter.state_reads("reg-baseline-stalled"), 1);

    // The gate was consumed by the stalled read, so the tick retry succeeds.
    let mut retried = false;
    for _ in 0..100 {
        if adapter.state_reads("reg-baseline-stalled") >= 2 {
            retried = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        retried,
        "the detector must retry the baseline after its run-phase read times out"
    );
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    assert!(adapter.set_runtime_phase("reg-baseline-stalled", "idle"));
    adapter.emit(
        "reg-baseline-stalled",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-stalled".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(1),
            },
        },
    );
    adapter.emit(
        "reg-baseline-stalled",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("a turn that ends after a recovered baseline must publish completed");
    assert_eq!(completed.phase, 4, "completed");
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
        ..Default::default()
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

/// A failed approval inventory read is "unknown", never "zero pending": it
/// must not fabricate a withdrawal (or flip to another attention phase) while
/// approvals are still waiting.
#[tokio::test]
async fn transient_approval_inventory_failure_never_invents_a_phase_transition() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-approval-error").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-approval-error").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    let first = approval_named("approval-1", 60_000);
    assert!(adapter.set_approvals("reg-approval-error", vec![first.clone()]));
    adapter.emit(
        "reg-approval-error",
        crate::SourceEvent::ApprovalRequested(first.clone()),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);

    // A second approval is requested while the inventory read fails. The real
    // phase is still awaiting_approval (now two pending), so there is no
    // transition to announce.
    let second = approval_named("approval-2", 60_000);
    assert!(adapter.set_approval_list_error(
        "reg-approval-error",
        Some(|| crate::AdapterError::Transport("socket closed".into())),
    ));
    assert!(adapter.set_approvals("reg-approval-error", vec![first.clone(), second.clone()],));
    adapter.emit(
        "reg-approval-error",
        crate::SourceEvent::ApprovalRequested(second.clone()),
    );
    // The failure must not be read as "no approvals" and withdraw the alert
    // by publishing `running` while both approvals still wait.
    expect_no_alert(&mut outbox, Duration::from_millis(150)).await;

    // The inventory recovers and the remaining approvals resolve. The
    // withdrawal is published only now, never prematurely.
    assert!(adapter.set_approval_list_error("reg-approval-error", None));
    assert!(adapter.set_approvals("reg-approval-error", vec![second.clone()]));
    adapter.emit(
        "reg-approval-error",
        crate::SourceEvent::ApprovalResolved {
            native_id: first.native_id,
        },
    );
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    assert!(adapter.set_approvals("reg-approval-error", Vec::new()));
    adapter.emit(
        "reg-approval-error",
        crate::SourceEvent::ApprovalResolved {
            native_id: second.native_id,
        },
    );
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(
        withdrawn.phase, 1,
        "running after the last approval resolves"
    );
}

/// The same rule for the question inventory lane: a failed read must not
/// withdraw an answerable batch it can no longer observe.
#[tokio::test]
async fn transient_question_inventory_failure_never_invents_a_phase_transition() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-question-error").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-question-error").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    let first = question_named("question-1", 60_000);
    assert!(adapter.set_questions("reg-question-error", vec![first.clone()]));
    adapter.emit(
        "reg-question-error",
        crate::SourceEvent::QuestionRequested(first.clone()),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    let second = question_named("question-2", 60_000);
    assert!(adapter.set_question_list_error(
        "reg-question-error",
        Some(|| crate::AdapterError::Transport("socket closed".into())),
    ));
    assert!(adapter.set_questions("reg-question-error", vec![first.clone(), second.clone()],));
    adapter.emit(
        "reg-question-error",
        crate::SourceEvent::QuestionRequested(second.clone()),
    );
    expect_no_alert(&mut outbox, Duration::from_millis(150)).await;

    assert!(adapter.set_question_list_error("reg-question-error", None));
    assert!(adapter.set_questions("reg-question-error", vec![second.clone()]));
    adapter.emit(
        "reg-question-error",
        crate::SourceEvent::QuestionResolved {
            native_id: first.native_id,
        },
    );
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    assert!(adapter.set_questions("reg-question-error", Vec::new()));
    adapter.emit(
        "reg-question-error",
        crate::SourceEvent::QuestionResolved {
            native_id: second.native_id,
        },
    );
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(
        withdrawn.phase, 1,
        "running after the last question resolves"
    );
}

/// A source that does not implement an inventory lane is genuinely "zero
/// pending", unlike a failed read. This keeps the fix from turning every
/// unsupported adapter into a permanently silent detector.
#[tokio::test]
async fn unsupported_inventory_lane_contributes_zero_pending() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-unsupported-question").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-unsupported-question").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    // Approval support is broken as Unsupported, which must count as zero
    // pending while the approval lane is unobserved and the question lane is
    // healthy: a pending question therefore still surfaces.
    assert!(adapter.set_approval_list_error(
        "reg-unsupported-question",
        Some(|| crate::AdapterError::Unsupported),
    ));
    let question = question_named("question-1", 60_000);
    assert!(adapter.set_questions("reg-unsupported-question", vec![question.clone()]));
    adapter.emit(
        "reg-unsupported-question",
        crate::SourceEvent::QuestionRequested(question),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    // The question lane as Unsupported likewise counts as zero pending while a
    // pending approval still surfaces.
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-unsupported-approval").with_runtime_phase("running"),
    )
    .await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-unsupported-approval").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;
    assert!(adapter.set_question_list_error(
        "reg-unsupported-approval",
        Some(|| crate::AdapterError::Unsupported),
    ));
    let approval = approval_named("approval-1", 60_000);
    assert!(adapter.set_approvals("reg-unsupported-approval", vec![approval.clone()]));
    adapter.emit(
        "reg-unsupported-approval",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);
}

/// An approval that reaches its TTL never produces a native resolve event.
/// The phase derivation already treats an expired approval as no longer
/// pending (`count_unexpired`, `Hub::approvals`, and
/// `sessions_needing_confirmation` all exclude it), so the attention alert
/// must be withdrawn once the TTL passes instead of staying stale until an
/// unrelated adapter event happens to trigger another read.
#[tokio::test]
async fn expired_approval_withdraws_the_attention_alert_without_a_native_event() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-approval-expiry").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-approval-expiry").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    let approval = approval_named("approval-expiry", 200);
    assert!(adapter.set_approvals("reg-approval-expiry", vec![approval.clone()]));
    adapter.emit(
        "reg-approval-expiry",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);

    // No ApprovalResolved event: the approval simply ages out of the pending
    // inventory while the turn keeps running.
    let withdrawn = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("approval expiry must withdraw the attention alert");
    assert_eq!(withdrawn.phase, 1, "running after approval expiry");
    assert_eq!(withdrawn.pending_count, 0);
}

/// The same TTL rule for the question lane: an answerable batch that expires
/// without a native `QuestionResolved` event must still withdraw its alert.
#[tokio::test]
async fn expired_question_withdraws_the_attention_alert_without_a_native_event() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-question-expiry").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-question-expiry").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    let question = question_named("question-expiry", 200);
    assert!(adapter.set_questions("reg-question-expiry", vec![question.clone()]));
    adapter.emit(
        "reg-question-expiry",
        crate::SourceEvent::QuestionRequested(question),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    let withdrawn = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("question expiry must withdraw the attention alert");
    assert_eq!(withdrawn.phase, 1, "running after question expiry");
    assert_eq!(withdrawn.pending_count, 0);
}

/// A failed inventory read on the event that raises the first pending
/// approval must not drop the transition permanently. The state is unknown at
/// that instant, so nothing is published then, but once the source recovers
/// the detector must derive the current phase and publish it even though no
/// further adapter event arrives.
#[tokio::test]
async fn transient_attention_inventory_failure_is_retried_after_recovery() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-approval-retry").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-approval-retry").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    let approval = approval_named("approval-retry", 60_000);
    assert!(adapter.set_approval_list_error(
        "reg-approval-retry",
        Some(|| crate::AdapterError::Transport("socket closed".into())),
    ));
    assert!(adapter.set_approvals("reg-approval-retry", vec![approval.clone()]));
    adapter.emit(
        "reg-approval-retry",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    // The unreadable inventory must not be read as "zero pending": no
    // withdrawal and no fabricated transition while the source is failing.
    expect_no_alert(&mut outbox, Duration::from_millis(120)).await;

    // The source recovers with no new event. The pending approval that the
    // failed event read could not confirm must still surface.
    assert!(adapter.set_approval_list_error("reg-approval-retry", None));
    let awaiting = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("recovered inventory must publish the pending approval");
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);
}

/// The monitor's "connected" gate must follow the transport lifecycle: a lost
/// connection detaches its outbox, the monitor releases its adapter watches
/// instead of consuming transitions it cannot forward, and a replacement
/// connection installs a fresh outbox and a silent re-baseline.
#[tokio::test]
async fn transport_loss_releases_background_watches_and_reconnect_rebaselines() {
    let (hub, router, _device, mut old_outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-transport-gate").with_runtime_phase("running"),
    )
    .await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-transport-gate").await;

    // Every WebSocket loss path calls `note_cloud_lost` before it reconnects.
    router.note_cloud_lost();

    // The lost connection's queue is detached: its receiver closes, and the
    // monitor tick aborts the adapter watch. `emit` prunes closed senders, so
    // a watch that survived the disconnect keeps reporting one live watcher.
    let detached = matches!(
        tokio::time::timeout(Duration::from_millis(300), old_outbox.recv()).await,
        Ok(None)
    );
    assert!(detached, "the lost connection's outbox must be detached");
    let mut released = false;
    for _ in 0..100 {
        if adapter.emit(
            "reg-transport-gate",
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: true,
            },
        ) == 0
        {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        released,
        "the monitor must release adapter watches while the transport is disconnected"
    );

    // A replacement connection installs its own outbox. The monitor opens a
    // new watch and installs a silent baseline; subsequent transitions reach
    // the replacement connection.
    let (replacement_tx, mut replacement) = tokio::sync::mpsc::channel(16);
    router.set_outbox(replacement_tx, std::sync::Arc::new(OverflowSignal::new()));
    wait_for_background_watch(&adapter, "reg-transport-gate").await;
    expect_no_alert(&mut replacement, Duration::from_millis(80)).await;
    assert_eq!(
        adapter.emit(
            "reg-transport-gate",
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: false,
            },
        ),
        1
    );
    let completed = next_alert(&mut replacement).await;
    assert_eq!(
        completed.phase, 4,
        "completed transition on the replacement connection"
    );
}

/// Session-alert transitions must survive control-outbox overflow. When the
/// bounded outbox refuses a signal because it is full, the transport recycles
/// the connection; the monitor must retain the transition and deliver it on the
/// replacement connection, in order, instead of treating the failed enqueue as
/// delivered and re-baselining silently (which loses the attention alert or
/// withdrawal).
#[tokio::test]
async fn overflowed_alert_transitions_are_retried_on_the_replacement_connection() {
    let (hub, router, _device, _original) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-alert-overflow").with_runtime_phase("running"),
    )
    .await;

    // A full control outbox: one queued device event fills the one-slot queue.
    let (full_tx, mut full_rx) = tokio::sync::mpsc::channel(1);
    full_tx
        .try_send(Outbound::Event {
            device_id: "device-1".into(),
            envelope: Default::default(),
        })
        .expect("prefill the one-slot outbox");
    let overflow = Arc::new(OverflowSignal::new());
    router.set_outbox(full_tx, overflow.clone());
    let alert_metrics = router.alert_metrics();

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-alert-overflow").await;
    assert!(
        wait_for_state_reads(&adapter, "reg-alert-overflow", 1).await,
        "the watch-opening baseline must sample the running phase"
    );

    // The attention transition is generated while the outbox is full: its
    // enqueue is refused and the transport requests a reconnect.
    let approval = approval_named("approval-overflow", 60_000);
    assert!(adapter.set_approvals("reg-alert-overflow", vec![approval.clone()]));
    adapter.emit(
        "reg-alert-overflow",
        crate::SourceEvent::ApprovalRequested(approval.clone()),
    );
    tokio::time::timeout(Duration::from_secs(1), overflow.notified())
        .await
        .expect("a full outbox must request a reconnect");

    // The desktop resolves the approval while the outbox is still full: the
    // withdrawal is also refused and must queue behind the retained attention
    // transition rather than be dropped or overtake it.
    assert!(adapter.set_approvals("reg-alert-overflow", Vec::new()));
    adapter.emit(
        "reg-alert-overflow",
        crate::SourceEvent::ApprovalResolved {
            native_id: approval.native_id,
        },
    );
    assert!(
        wait_for_approval_inventory_reads(&adapter, "reg-alert-overflow", 3).await,
        "the resolution must read the attention inventory"
    );
    // Both transitions must reach the retention buffer while the outbox is
    // still full; the withdrawal is generated after its inventory read, so
    // wait for the second retention before installing the replacement.
    for _ in 0..200 {
        if alert_metrics.retained_total() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        alert_metrics.retained_total(),
        2,
        "both refused transitions are retained while the outbox stays full"
    );

    // The replacement connection installs a fresh outbox. Both retained
    // transitions must be delivered on it, in per-session order.
    let (replacement_tx, mut replacement) = tokio::sync::mpsc::channel(16);
    router.set_outbox(replacement_tx, Arc::new(OverflowSignal::new()));
    let awaiting = next_alert(&mut replacement).await;
    assert_eq!(
        awaiting.phase, 2,
        "the refused awaiting_approval transition must be retried on the replacement connection"
    );
    assert_eq!(awaiting.pending_count, 1);
    assert_eq!(awaiting.host_id, "host-1");
    let targets = hub.alert_targets().expect("alert targets");
    let expected_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets[0].session_public,
    );
    assert_eq!(awaiting.route_key, expected_route);
    let withdrawn = next_alert(&mut replacement).await;
    assert_eq!(
        withdrawn.phase, 1,
        "the refused running withdrawal must be retried on the replacement connection"
    );
    assert_eq!(withdrawn.pending_count, 0);
    assert_eq!(withdrawn.host_id, "host-1");
    assert_eq!(withdrawn.route_key, expected_route);
    assert_ne!(
        withdrawn.event_id, awaiting.event_id,
        "the retried withdrawal is a distinct transition"
    );
    // The full outbox kept only its pre-existing queued event: neither refused
    // transition was silently dropped into it or evicted it.
    assert!(
        matches!(full_rx.try_recv(), Ok(Outbound::Event { device_id, .. }) if device_id == "device-1"),
        "the pre-existing queued event stays queued"
    );
    assert!(
        full_rx.try_recv().is_err(),
        "neither refused transition may enter the full outbox"
    );
    assert_eq!(
        alert_metrics.retained_total(),
        2,
        "both refused transitions were retained by the monitor"
    );
    assert_eq!(
        alert_metrics.replayed_total(),
        2,
        "both retained transitions were delivered on the replacement connection"
    );
    assert_eq!(alert_metrics.dropped_total(), 0);
}

/// The monitor runs as its own task; a failed eligible-session read must not
/// release every watch silently. It is logged, recorded in the diagnostics ring
/// and counted on the bounded alert-lane surface.
#[tokio::test]
async fn an_unavailable_target_list_is_diagnosed_and_counted() {
    let (hub, router, _device, _original) = fixture_with_outbox().await;
    let diagnostics = Arc::new(crate::observe::Diagnostics::new());
    let metrics = Arc::new(crate::observe::metrics::HubMetrics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));
    router.set_hub_metrics(Arc::clone(&metrics));
    let alert_metrics = router.alert_metrics();
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-targets-fail").with_runtime_phase("idle"),
    )
    .await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(20)));
    wait_for_background_watch(&adapter, "reg-targets-fail").await;

    // Closing the Hub makes the monitor's eligible-session read fail.
    hub.close();
    let mut diagnosed = false;
    for _ in 0..300 {
        if diagnostics.recent().iter().any(|error| {
            error.code == "session_alert_targets_unavailable"
                && error.layer == crate::runtime::ErrorLayer::Runtime
        }) {
            diagnosed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        diagnosed,
        "a failed target-list read must enter the diagnostics ring: {:?}",
        diagnostics.recent()
    );
    assert!(
        alert_metrics.target_refresh_failures_total() >= 1,
        "the target-list failure must be counted"
    );
    let rendered = metrics.render_prometheus();
    assert!(
        rendered.contains("whalerein_hub_session_alert_target_refresh_failures_total "),
        "the failure counter is rendered by the unified metrics surface:\n{rendered}"
    );
    assert!(
        rendered.contains("whalerein_hub_errors_total "),
        "the diagnostic also bumps the error counters:\n{rendered}"
    );
    assert!(
        !rendered.contains("reg-targets-fail") && !rendered.contains("host-1"),
        "the counters carry no identifier:\n{rendered}"
    );
}

/// A `Gap` re-baseline whose inventory read fails must be retried on the tick,
/// like the watch-opening baseline. Otherwise the tracker keeps the pre-gap run
/// phase, so a turn that started during the gap and ends afterwards is treated
/// as an idle end and its terminal transition is never published.
#[tokio::test]
async fn failed_gap_rebaseline_is_retried_so_a_later_turn_end_is_published() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-gap-rebaseline").with_runtime_phase("idle"),
    )
    .await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "reg-gap-rebaseline").await;
    assert!(
        wait_for_state_reads(&adapter, "reg-gap-rebaseline", 1).await,
        "the watch-opening baseline must sample the idle run phase"
    );
    expect_no_alert(&mut outbox, Duration::from_millis(40)).await;

    // The watch skipped events: a turn started while it was lagging, so the
    // tracker still believes the session is idle. The gap re-baseline read
    // fails before it can sample the run phase.
    assert!(adapter.set_runtime_phase("reg-gap-rebaseline", "running"));
    assert!(adapter.set_approval_list_error(
        "reg-gap-rebaseline",
        Some(|| crate::AdapterError::Transport("inventory unavailable".into())),
    ));
    adapter.emit(
        "reg-gap-rebaseline",
        crate::SourceEvent::Gap {
            scope: "reg-gap-rebaseline".into(),
            reason: "watch skipped 3 events".into(),
        },
    );
    assert!(
        wait_for_approval_inventory_reads(&adapter, "reg-gap-rebaseline", 2).await,
        "the gap must attempt its re-baseline read"
    );
    assert_eq!(
        adapter.state_reads("reg-gap-rebaseline"),
        1,
        "the failed gap re-baseline must not have sampled the run phase"
    );

    // The source recovers. The failed gap re-baseline must be retried on the
    // tick; the recovered baseline is silent but restores the running phase.
    assert!(adapter.set_approval_list_error("reg-gap-rebaseline", None));
    assert!(
        wait_for_state_reads(&adapter, "reg-gap-rebaseline", 2).await,
        "the failed gap re-baseline must be retried after recovery"
    );
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    // The turn ends. Without the recovered running baseline the run-phase end
    // is treated as an idle end and no terminal is published.
    assert!(adapter.set_runtime_phase("reg-gap-rebaseline", "idle"));
    adapter.emit(
        "reg-gap-rebaseline",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-gap".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(1),
            },
        },
    );
    adapter.emit(
        "reg-gap-rebaseline",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("a turn that ends after a recovered gap baseline must publish completed");
    assert_eq!(completed.phase, 4, "completed");
    assert_eq!(completed.pending_count, 0);
}

/// A failed gap re-baseline must not swallow a transition that withdraws an
/// already-announced attention alert: when the pending approval is resolved (or
/// expires) before the retry succeeds, the recovered state must still publish
/// the withdrawal within the HUB2-1 guarantee. This guards the Gap recovery
/// path against a silent re-baseline overwriting the tracker's announced phase.
#[tokio::test]
async fn failed_gap_rebaseline_still_withdraws_an_announced_attention_alert() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let gate = crate::synthetic::Gate::new();
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-gap-attention").with_runtime_phase("running"),
    )
    .await;

    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(10),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(80),
        ..Default::default()
    });
    wait_for_background_watch(&adapter, "reg-gap-attention").await;
    assert!(
        wait_for_state_reads(&adapter, "reg-gap-attention", 1).await,
        "the watch-opening baseline must sample the running phase"
    );
    expect_no_alert(&mut outbox, Duration::from_millis(40)).await;

    let approval = approval_named("approval-gap", 60_000);
    assert!(adapter.set_approvals("reg-gap-attention", vec![approval.clone()]));
    adapter.emit(
        "reg-gap-attention",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);

    // The gap re-baseline read fails at the run-phase sample (stalled past the
    // query timeout). The one-shot gate proves the gap read was reached and
    // makes the failure deterministic; while it is unreadable the pending
    // approval resolves without a further event.
    assert!(adapter.arm_state_gate("reg-gap-attention", gate.clone()));
    adapter.emit(
        "reg-gap-attention",
        crate::SourceEvent::Gap {
            scope: "reg-gap-attention".into(),
            reason: "watch skipped 2 events".into(),
        },
    );
    tokio::time::timeout(Duration::from_secs(2), gate.wait_entered())
        .await
        .expect("the gap re-baseline must reach the run-phase sample");
    assert!(adapter.set_approvals("reg-gap-attention", Vec::new()));

    // The recovered state shows the running turn with no pending attention; the
    // previously announced attention alert must be withdrawn.
    let withdrawn = tokio::time::timeout(Duration::from_secs(2), next_alert(&mut outbox))
        .await
        .expect("a resolved approval must still withdraw after a recovered gap baseline");
    assert_eq!(withdrawn.phase, 1, "running after resolution");
    assert_eq!(withdrawn.pending_count, 0);
}

/// An immediate `SourceEvent::Gap` recovery while attention is pending must
/// follow the same withdrawal policy as a delayed tick recovery: if the
/// approval was resolved during the gap it publishes the withdrawal (`running`
/// if still running, or `completed` if the turn also ended).
#[tokio::test]
async fn immediate_gap_rebaseline_withdraws_pending_attention_and_handles_turn_end() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-gap-immediate").with_runtime_phase("running"),
    )
    .await;

    // Long tick so the withdrawal must come from the immediate Gap read, not a
    // periodic pending-attention refresh.
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_secs(60),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_secs(1),
        ..Default::default()
    });
    wait_for_background_watch(&adapter, "reg-gap-immediate").await;
    assert!(
        wait_for_state_reads(&adapter, "reg-gap-immediate", 1).await,
        "the watch-opening baseline must sample the running phase"
    );

    let approval = approval_named("approval-gap-immediate", 60_000);
    assert!(adapter.set_approvals("reg-gap-immediate", vec![approval.clone()]));
    adapter.emit(
        "reg-gap-immediate",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);

    // During the gap, the approval resolves and the running turn finishes.
    assert!(adapter.set_approvals("reg-gap-immediate", Vec::new()));
    assert!(adapter.set_runtime_phase("reg-gap-immediate", "idle"));
    adapter.emit(
        "reg-gap-immediate",
        crate::SourceEvent::Gap {
            scope: "reg-gap-immediate".into(),
            reason: "watch skipped 2 events".into(),
        },
    );

    let terminal = tokio::time::timeout(Duration::from_secs(2), next_alert(&mut outbox))
        .await
        .expect("an immediate gap recovery must withdraw pending attention and publish completed");
    assert_eq!(terminal.phase, 4, "completed after resolution and turn end");
    assert_eq!(terminal.pending_count, 0);
}

/// Adapters that implement `AgentConnection::watch_activity` must be monitored
/// via a single O(1) connection-wide stream with zero per-session `watch()`
/// calls, even when the instance has dozens of active sessions.
#[tokio::test]
async fn activity_stream_monitors_many_sessions_with_zero_per_session_watches() {
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    struct ActivityOnlyConnection {
        identity: crate::InstanceIdentity,
        capabilities: crate::CapabilitySet,
        sessions: Vec<crate::SessionSummary>,
        approvals: Arc<StdMutex<Vec<crate::ApprovalRequest>>>,
        activity_tx: tokio::sync::broadcast::Sender<crate::ActivityEvent>,
        watch_calls: Arc<AtomicUsize>,
        activity_watch_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::AgentConnection for ActivityOnlyConnection {
        fn identity(&self) -> &crate::InstanceIdentity {
            &self.identity
        }
        fn capabilities(&self) -> &crate::CapabilitySet {
            &self.capabilities
        }
        async fn list_sessions(
            &self,
            _cursor: Option<String>,
        ) -> Result<crate::SessionPage, crate::AdapterError> {
            Ok(crate::adapter::complete_page(self.sessions.clone()))
        }
        async fn read_history(
            &self,
            _session: &crate::NativeSessionId,
            _cursor: Option<crate::HistoryCursor>,
            _limit: usize,
        ) -> Result<crate::HistoryPage, crate::AdapterError> {
            Err(crate::AdapterError::Unsupported)
        }
        async fn read_state(
            &self,
            session: &crate::NativeSessionId,
        ) -> Result<crate::RuntimeState, crate::AdapterError> {
            Ok(crate::RuntimeState {
                session: session.clone(),
                phase: "idle".into(),
                turn: None,
                selected_model: None,
                selected_effort: None,
                model_read: None,
            })
        }
        async fn watch(
            &self,
            _session: &crate::NativeSessionId,
            _interests: crate::Interests,
        ) -> Result<crate::WatchStream, crate::AdapterError> {
            self.watch_calls.fetch_add(1, Ordering::SeqCst);
            Err(crate::AdapterError::Rejected(crate::RejectCode::Busy))
        }
        async fn watch_activity(
            &self,
        ) -> Result<tokio::sync::mpsc::Receiver<crate::ActivityEvent>, crate::AdapterError>
        {
            self.activity_watch_calls.fetch_add(1, Ordering::SeqCst);
            let mut rx = self.activity_tx.subscribe();
            let (tx, out) = tokio::sync::mpsc::channel(64);
            tokio::spawn(async move {
                while let Ok(event) = rx.recv().await {
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
            });
            Ok(out)
        }
        async fn approvals(
            &self,
            session: Option<&crate::NativeSessionId>,
        ) -> Result<Vec<crate::ApprovalRequest>, crate::AdapterError> {
            let items = self.approvals.lock().unwrap().clone();
            Ok(match session {
                Some(target) => items.into_iter().filter(|a| &a.session == target).collect(),
                None => items,
            })
        }
        async fn questions(
            &self,
            _session: Option<&crate::NativeSessionId>,
        ) -> Result<Vec<crate::QuestionRequest>, crate::AdapterError> {
            Ok(Vec::new())
        }
        async fn execute(
            &self,
            _command: crate::NativeCommand,
        ) -> Result<crate::ExecutionOutcome, crate::AdapterError> {
            Err(crate::AdapterError::Unsupported)
        }
    }

    struct ActivityOnlyAdapter {
        connection: Arc<ActivityOnlyConnection>,
    }

    #[async_trait]
    impl crate::AgentAdapter for ActivityOnlyAdapter {
        fn product_key(&self) -> &'static str {
            "activity-only"
        }
        async fn discover(&self) -> Result<Vec<crate::AgentCandidate>, crate::AdapterError> {
            Ok(vec![crate::AgentCandidate {
                product: "activity-only".into(),
                agent_key: "activity-only-profile".into(),
                profile: "default".into(),
                locator: None,
                display_hint: "default".into(),
                instance_id: Some("inc-act-1".into()),
                registration_key: "reg-act-only".into(),
                label: "Activity Only".into(),
                endpoint: crate::EndpointRef {
                    fingerprint: "fp-act-only".into(),
                    descriptor: "mem://act-only".into(),
                },
                store: crate::StoreKind::Isolated,
                install: crate::InstallState::Installed,
                live: true,
            }])
        }
        async fn attach(
            &self,
            _candidate: &crate::AgentCandidate,
        ) -> Result<crate::AttachedInstance, crate::AdapterError> {
            Ok(crate::AttachedInstance {
                identity: self.connection.identity.clone(),
                capabilities: self.connection.capabilities.clone(),
                features: Default::default(),
                connection: self.connection.clone(),
            })
        }
    }

    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let sessions: Vec<crate::SessionSummary> = (0..25)
        .map(|i| crate::SessionSummary {
            native_id: crate::NativeSessionId(format!("session-{i}")),
            title: format!("Session {i}"),
            cwd: None,
            updated_at_unix_ms: 1_700_000_000_000 + i,
            scope: crate::ScopeProof {
                store_id: None,
                proved_membership: true,
                evidence: "isolated".into(),
            },
            verified_target: true,
            running: false,
            queued_prompts: 0,
            archived: false,
            needs_confirmation: false,
        })
        .collect();
    let approvals = Arc::new(StdMutex::new(Vec::new()));
    let watch_calls = Arc::new(AtomicUsize::new(0));
    let activity_watch_calls = Arc::new(AtomicUsize::new(0));
    let (activity_tx, _) = tokio::sync::broadcast::channel(64);
    let connection = Arc::new(ActivityOnlyConnection {
        identity: crate::InstanceIdentity {
            product_key: "activity-only".into(),
            registration: "reg-act-only".into(),
            incarnation: "inc-act-1".into(),
            label: "Activity Only".into(),
            store: crate::StoreKind::Isolated,
        },
        capabilities: [
            crate::OperationKind::ListSessions,
            crate::OperationKind::ReadState,
            crate::OperationKind::Watch,
        ]
        .into_iter()
        .collect(),
        sessions,
        approvals: Arc::clone(&approvals),
        activity_tx: activity_tx.clone(),
        watch_calls: Arc::clone(&watch_calls),
        activity_watch_calls: Arc::clone(&activity_watch_calls),
    });
    hub.register_adapter(Arc::new(ActivityOnlyAdapter { connection }))
        .expect("register activity-only adapter");
    let discovered = hub.discover().await.expect("discover");
    let source = discovered
        .into_iter()
        .find(|s| s.product_key == "activity-only")
        .expect("discovered activity-only adapter");
    let attached = hub.attach(&source).await.expect("attach");
    hub.set_checked(&attached.public_id, true).expect("check");
    hub.refresh_inventory(&attached.public_id)
        .await
        .expect("refresh inventory");

    let targets = hub.alert_targets().expect("targets");
    assert_eq!(targets.len(), 25);
    let target24 = targets
        .iter()
        .find(|t| t.session_native == "session-24")
        .expect("session-24 target");
    let expected_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &target24.session_public,
    );

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    for _ in 0..200 {
        if activity_watch_calls.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        activity_watch_calls.load(Ordering::SeqCst),
        1,
        "must open exactly one connection-wide activity stream"
    );
    assert_eq!(
        watch_calls.load(Ordering::SeqCst),
        0,
        "must never open per-session conversation watches when watch_activity is supported"
    );

    let s24 = crate::NativeSessionId("session-24".into());
    let _ = activity_tx.send(crate::ActivityEvent::RunPhaseChanged {
        session: s24.clone(),
        running: true,
    });
    let running = next_alert(&mut outbox).await;
    assert_eq!(running.route_key, expected_route);
    assert_eq!(running.phase, 1, "running");

    let mut req = approval_named("approval-s24", 60_000);
    req.session = s24.clone();
    approvals.lock().unwrap().push(req);
    let _ = activity_tx.send(crate::ActivityEvent::AttentionChanged {
        session: s24.clone(),
    });
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.route_key, expected_route);
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);

    approvals.lock().unwrap().clear();
    let _ = activity_tx.send(crate::ActivityEvent::AttentionChanged {
        session: s24.clone(),
    });
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(withdrawn.phase, 1, "withdrawal back to running");

    let _ = activity_tx.send(crate::ActivityEvent::TurnEnded {
        session: s24.clone(),
        committed: true,
    });
    let completed = next_alert(&mut outbox).await;
    assert_eq!(completed.phase, 4, "completed");

    let _ = activity_tx.send(crate::ActivityEvent::RunPhaseChanged {
        session: s24.clone(),
        running: true,
    });
    let _ = activity_tx.send(crate::ActivityEvent::TurnEnded {
        session: s24,
        committed: false,
    });
    let failed = next_alert(&mut outbox).await;
    assert_eq!(failed.phase, 5, "failed");

    assert_eq!(watch_calls.load(Ordering::SeqCst), 0);
}

/// A source that advertises question batches is counted by its answerable
/// batches, matching the Core phase order. An unanswerable (reply-queued or
/// ownerless) batch must not fabricate `awaiting_question` just because the
/// legacy flattened question inventory still lists its items.
#[tokio::test]
async fn unanswerable_question_batch_does_not_raise_an_alert() {
    use crate::question::NativeQuestionPhase;

    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let session = crate::NativeSessionId("native-batch".into());
    let mut flat = question_named("batch-question", 60_000);
    flat.session = session.clone();
    let mut inventory = question_batch_fixture()
        .question_inventory
        .expect("batch inventory");
    let batch = &mut inventory.batches[0];
    batch.answerable = false;
    batch.phase = NativeQuestionPhase::ReplyQueued;
    let mut source = question_batch_fixture().with_runtime_phase("running");
    source
        .question_inventory
        .as_mut()
        .expect("batch inventory")
        .batches
        .clear();
    let adapter = attach_spec(&hub, source).await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "batch").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    assert!(adapter.set_questions("batch", vec![flat.clone()]));
    assert!(adapter.set_question_inventory("batch", Some(inventory)));
    adapter.emit("batch", crate::SourceEvent::QuestionRequested(flat));
    expect_no_alert(&mut outbox, Duration::from_millis(150)).await;
}

/// One multi-question answerable batch is one pending attention item, not one
/// per flattened question. This is the count the Live Activity shows.
#[tokio::test]
async fn multi_question_batch_counts_as_one_pending_item() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let session = crate::NativeSessionId("native-batch".into());
    let mut flat = Vec::new();
    for index in 0..3 {
        let mut question = question_named(&format!("batch-question-{index}"), 60_000);
        question.session = session.clone();
        flat.push(question);
    }
    let inventory = question_batch_fixture()
        .question_inventory
        .expect("batch inventory");
    let mut source = question_batch_fixture().with_runtime_phase("running");
    source
        .question_inventory
        .as_mut()
        .expect("batch inventory")
        .batches
        .clear();
    let adapter = attach_spec(&hub, source).await;

    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, "batch").await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;

    assert!(adapter.set_questions("batch", flat.clone()));
    assert!(adapter.set_question_inventory("batch", Some(inventory)));
    adapter.emit(
        "batch",
        crate::SourceEvent::QuestionRequested(flat[0].clone()),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(
        awaiting.pending_count, 1,
        "one answerable batch with three questions is one pending item"
    );
}
