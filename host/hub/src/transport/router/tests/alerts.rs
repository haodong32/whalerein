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

#[tokio::test(start_paused = true)]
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

#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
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

#[tokio::test(start_paused = true)]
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

/// Negative/boundary guard for the running coalescing window under the paused
/// virtual clock: one millisecond before the throttle expires a fresh running
/// turn is still suppressed (and `expect_no_alert` would observe it if it were
/// emitted), while the first transition after the window is published. This
/// also covers a delayed monitor wake: the window is measured from the last
/// running emission, not from when a suppressed transition was sampled.
#[tokio::test(start_paused = true)]
async fn running_throttle_boundary_suppresses_inside_and_publishes_after() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let mut spec = shared_spec("reg-throttle-boundary").with_runtime_phase("running");
    spec = spec.with_approval(approval_request(60_000));
    let adapter = attach_spec(&hub, spec).await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(150)));
    wait_for_background_watch(&adapter, "reg-throttle-boundary").await;
    expect_no_alert(&mut outbox, Duration::from_millis(100)).await;

    // Arm the last-running-emission clock with the withdrawal to running.
    assert!(adapter.set_approvals("reg-throttle-boundary", Vec::new()));
    adapter.emit(
        "reg-throttle-boundary",
        crate::SourceEvent::ApprovalResolved {
            native_id: "approval-1".into(),
        },
    );
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(withdrawn.phase, 1, "running withdrawal");
    let armed = tokio::time::Instant::now();

    // Complete the turn, then start a new one 149 ms after the last running
    // emission: still inside the 150 ms throttle, so it must be coalesced.
    adapter.emit(
        "reg-throttle-boundary",
        crate::SourceEvent::Live {
            session: native(),
            attempt: "attempt-boundary-1".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(1),
            },
        },
    );
    adapter.emit(
        "reg-throttle-boundary",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = next_alert(&mut outbox).await;
    assert_eq!(completed.phase, 4, "completed");
    tokio::time::sleep(Duration::from_millis(149)).await;
    adapter.emit(
        "reg-throttle-boundary",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: true,
        },
    );
    expect_no_alert(&mut outbox, Duration::from_millis(1)).await;

    // End that suppressed turn and cross the throttle boundary. The next
    // running transition must be published with a fresh event id.
    adapter.emit(
        "reg-throttle-boundary",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: false,
        },
    );
    let completed = next_alert(&mut outbox).await;
    assert_eq!(completed.phase, 4, "completed after the suppressed turn");
    assert!(
        tokio::time::Instant::now().saturating_duration_since(armed) >= Duration::from_millis(150),
        "virtual time must have crossed the throttle window"
    );
    adapter.emit(
        "reg-throttle-boundary",
        crate::SourceEvent::RunPhaseChanged {
            session: native(),
            running: true,
        },
    );
    let resumed = next_alert(&mut outbox).await;
    assert_eq!(resumed.phase, 1, "running after the throttle window");
    assert_ne!(resumed.event_id, withdrawn.event_id);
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

#[tokio::test(start_paused = true)]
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

#[tokio::test(start_paused = true)]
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

#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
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
    let target = hub.alert_targets().expect("targets")[0].clone();
    let needs_confirmation = |hub: &Arc<crate::Hub>| {
        hub.store()
            .session_by_public(&target.authority, &target.session_public)
            .expect("session row")
            .expect("session exists")
            .needs_confirmation
    };
    adapter.emit(
        "reg-approval-expiry",
        crate::SourceEvent::ApprovalRequested(approval),
    );
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.phase, 2, "awaiting_approval");
    assert_eq!(awaiting.pending_count, 1);
    assert!(
        needs_confirmation(&hub),
        "a new pending approval marks the session as needing confirmation"
    );

    // No ApprovalResolved event: the approval simply ages out of the pending
    // inventory while the turn keeps running.
    let withdrawn = tokio::time::timeout(Duration::from_secs(1), next_alert(&mut outbox))
        .await
        .expect("approval expiry must withdraw the attention alert");
    assert_eq!(withdrawn.phase, 1, "running after approval expiry");
    assert_eq!(withdrawn.pending_count, 0);
    assert!(
        !needs_confirmation(&hub),
        "TTL expiry observed by the tick must clear sessions.needs_confirmation"
    );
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
#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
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

/// Counting batch-capable fake Agent used by the question-batch monitor
/// regressions. The flat question inventory carries each batch's expiry, while
/// `question_batches` returns only unexpired batches with their normalized
/// answerability, matching a real batch-capable app-server plugin.
mod question_batch_fake {
    use super::*;
    use crate::question::{
        NativeQuestionBatch, NativeQuestionInventory, NativeQuestionItem, NativeQuestionPhase,
        QuestionInventoryStamp,
    };
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    #[derive(Clone, Debug)]
    pub(super) struct FakeBatch {
        pub(super) session: &'static str,
        /// `0` means the question never expires on its own.
        pub(super) expires_at_unix_ms: i64,
        /// Admission-normalized answerability returned by `question_batches`.
        pub(super) answerable: bool,
        /// Answerability visible in the flat legacy inventory/guard. DSH's
        /// unnormalized `question.list` keeps reporting a `continued` question
        /// as answerable while its reply is queued.
        pub(super) flat_answerable: bool,
        pub(super) questions: usize,
    }

    #[derive(Default)]
    pub(super) struct State {
        pub(super) batches: Vec<FakeBatch>,
        /// Model Codex: expired batches stay in the flat inventory until a
        /// normalized `question_batches` read retires them.
        pub(super) retire_on_batches: bool,
        /// One-shot transient failure for the next unscoped `questions(None)`
        /// inventory read.
        pub(super) fail_next_unscoped_questions: bool,
        /// One-shot transient failure for the next per-session
        /// `question_batches` normalized read.
        pub(super) fail_next_question_batches: bool,
    }

    #[derive(Default)]
    pub(super) struct Calls {
        approvals_unscoped: AtomicUsize,
        approvals_scoped: AtomicUsize,
        questions_unscoped: AtomicUsize,
        question_batches: AtomicUsize,
        question_batches_by_session: StdMutex<BTreeMap<String, usize>>,
        retired_batches: AtomicUsize,
        list_sessions: AtomicUsize,
    }

    impl Calls {
        pub(super) fn unscoped_approvals(&self) -> usize {
            self.approvals_unscoped.load(Ordering::SeqCst)
        }
        pub(super) fn scoped_approvals(&self) -> usize {
            self.approvals_scoped.load(Ordering::SeqCst)
        }
        pub(super) fn unscoped_questions(&self) -> usize {
            self.questions_unscoped.load(Ordering::SeqCst)
        }
        pub(super) fn batches(&self) -> usize {
            self.question_batches.load(Ordering::SeqCst)
        }
        pub(super) fn batches_for(&self, session: &str) -> usize {
            self.question_batches_by_session
                .lock()
                .unwrap()
                .get(session)
                .copied()
                .unwrap_or(0)
        }
        pub(super) fn retired_batches(&self) -> usize {
            self.retired_batches.load(Ordering::SeqCst)
        }
        pub(super) fn session_list_reads(&self) -> usize {
            self.list_sessions.load(Ordering::SeqCst)
        }
    }

    struct Connection {
        identity: crate::InstanceIdentity,
        capabilities: crate::CapabilitySet,
        sessions: Vec<crate::SessionSummary>,
        state: Arc<StdMutex<State>>,
        activity_tx: tokio::sync::broadcast::Sender<crate::ActivityEvent>,
        calls: Arc<Calls>,
    }

    #[async_trait]
    impl crate::AgentConnection for Connection {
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
            self.calls.list_sessions.fetch_add(1, Ordering::SeqCst);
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
            let running = self
                .sessions
                .iter()
                .find(|summary| &summary.native_id == session)
                .is_some_and(|summary| summary.running);
            Ok(crate::RuntimeState {
                session: session.clone(),
                phase: if running { "running" } else { "idle" }.into(),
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
            Err(crate::AdapterError::Rejected(crate::RejectCode::Busy))
        }
        async fn watch_activity(
            &self,
        ) -> Result<tokio::sync::mpsc::Receiver<crate::ActivityEvent>, crate::AdapterError>
        {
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
            match session {
                Some(_) => {
                    self.calls.approvals_scoped.fetch_add(1, Ordering::SeqCst);
                }
                None => {
                    self.calls.approvals_unscoped.fetch_add(1, Ordering::SeqCst);
                }
            }
            Ok(Vec::new())
        }
        async fn questions(
            &self,
            session: Option<&crate::NativeSessionId>,
        ) -> Result<Vec<crate::QuestionRequest>, crate::AdapterError> {
            let batches = {
                let mut state = self.state.lock().unwrap();
                if session.is_none() {
                    self.calls.questions_unscoped.fetch_add(1, Ordering::SeqCst);
                    if state.fail_next_unscoped_questions {
                        state.fail_next_unscoped_questions = false;
                        return Err(crate::AdapterError::Transport(
                            "injected transient question inventory failure".into(),
                        ));
                    }
                }
                state.batches.clone()
            };
            let mut items = Vec::new();
            for batch in batches {
                if let Some(target) = session {
                    if target.0 != batch.session {
                        continue;
                    }
                }
                for index in 0..batch.questions {
                    items.push(crate::QuestionRequest {
                        native_id: format!("{}-q{index}", batch.session),
                        session: crate::NativeSessionId(batch.session.to_owned()),
                        turn: None,
                        prompt: "Pick one".into(),
                        options: vec![crate::QuestionOption {
                            id: "a".into(),
                            label: "Alpha".into(),
                        }],
                        allows_free_text: false,
                        answers: Some(1),
                        version: 1,
                        expires_at_unix_ms: batch.expires_at_unix_ms,
                        native_guard: question_batch_guard(&batch),
                    });
                }
            }
            Ok(items)
        }
        fn supports_question_batches(&self) -> bool {
            true
        }
        async fn question_batches(
            &self,
            session: &crate::NativeSessionId,
        ) -> Result<NativeQuestionInventory, crate::AdapterError> {
            self.calls.question_batches.fetch_add(1, Ordering::SeqCst);
            *self
                .calls
                .question_batches_by_session
                .lock()
                .unwrap()
                .entry(session.0.clone())
                .or_insert(0) += 1;
            let now = crate::util::now_unix_ms();
            let active: Vec<FakeBatch> = {
                let mut state = self.state.lock().unwrap();
                if state.fail_next_question_batches {
                    state.fail_next_question_batches = false;
                    return Err(crate::AdapterError::Transport(
                        "injected transient question_batches failure".into(),
                    ));
                }
                if state.retire_on_batches {
                    let before = state.batches.len();
                    state.batches.retain(|batch| {
                        !(batch.session == session.0
                            && batch.expires_at_unix_ms != 0
                            && batch.expires_at_unix_ms <= now)
                    });
                    let retired = before - state.batches.len();
                    if retired > 0 {
                        self.calls
                            .retired_batches
                            .fetch_add(retired, Ordering::SeqCst);
                    }
                }
                state
                    .batches
                    .iter()
                    .filter(|batch| {
                        batch.session == session.0
                            && (batch.expires_at_unix_ms == 0 || batch.expires_at_unix_ms > now)
                    })
                    .cloned()
                    .collect()
            };
            let batches = active
                .iter()
                .map(|batch| NativeQuestionBatch {
                    native_id: format!("batch-{}", session.0),
                    session: session.clone(),
                    source_epoch: "epoch".into(),
                    native_guard: question_batch_guard(batch),
                    version: 1,
                    phase: NativeQuestionPhase::Open,
                    answerable: batch.answerable,
                    questions: (0..batch.questions)
                        .map(|index| NativeQuestionItem {
                            id: format!("q{index}"),
                            question: "Pick one".into(),
                            detail: None,
                            header: None,
                            options: Vec::new(),
                            multi_select: false,
                            intent: None,
                        })
                        .collect(),
                    deferred_content: None,
                })
                .collect();
            Ok(NativeQuestionInventory {
                stamp: QuestionInventoryStamp {
                    observation_epoch: "epoch".into(),
                    revision: 1,
                },
                batches,
            })
        }
        async fn execute(
            &self,
            _command: crate::NativeCommand,
        ) -> Result<crate::ExecutionOutcome, crate::AdapterError> {
            Err(crate::AdapterError::Unsupported)
        }
    }

    struct Adapter {
        connection: Arc<Connection>,
    }

    fn question_batch_guard(batch: &FakeBatch) -> String {
        format!(
            "guard-{}-{}-{}-{}",
            batch.session, batch.flat_answerable, batch.questions, batch.expires_at_unix_ms
        )
    }

    #[async_trait]
    impl crate::AgentAdapter for Adapter {
        fn product_key(&self) -> &'static str {
            "question-batch-counting"
        }
        async fn discover(&self) -> Result<Vec<crate::AgentCandidate>, crate::AdapterError> {
            Ok(vec![crate::AgentCandidate {
                product: "question-batch-counting".into(),
                agent_key: "question-batch-counting-profile".into(),
                profile: "default".into(),
                locator: None,
                display_hint: "default".into(),
                instance_id: Some("inc-qb-1".into()),
                registration_key: "reg-qb-counting".into(),
                label: "Question Batch Counting".into(),
                endpoint: crate::EndpointRef {
                    fingerprint: "fp-qb-counting".into(),
                    descriptor: "mem://qb-counting".into(),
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

    pub(super) struct Harness {
        pub(super) calls: Arc<Calls>,
        pub(super) state: Arc<StdMutex<State>>,
        activity_tx: tokio::sync::broadcast::Sender<crate::ActivityEvent>,
    }

    impl Harness {
        pub(super) fn set_batches(&self, batches: Vec<FakeBatch>) {
            self.state.lock().unwrap().batches = batches;
        }
        pub(super) fn retire_expired_on_batches(&self, enabled: bool) {
            self.state.lock().unwrap().retire_on_batches = enabled;
        }
        pub(super) fn arm_unscoped_questions_failure(&self) {
            self.state.lock().unwrap().fail_next_unscoped_questions = true;
        }
        pub(super) fn arm_question_batches_failure(&self) {
            self.state.lock().unwrap().fail_next_question_batches = true;
        }
        pub(super) fn armed_failure_remaining(&self) -> bool {
            let state = self.state.lock().unwrap();
            state.fail_next_unscoped_questions || state.fail_next_question_batches
        }
        pub(super) fn emit(&self, event: crate::ActivityEvent) {
            let _ = self.activity_tx.send(event);
        }
    }

    pub(super) async fn attach(
        hub: &Arc<crate::Hub>,
        sessions: &[&'static str],
        batches: Vec<FakeBatch>,
    ) -> Harness {
        let sessions: Vec<crate::SessionSummary> = sessions
            .iter()
            .map(|id| crate::SessionSummary {
                native_id: crate::NativeSessionId((*id).into()),
                title: format!("Session {id}"),
                cwd: None,
                updated_at_unix_ms: 1_700_000_000_000,
                scope: crate::ScopeProof {
                    store_id: None,
                    proved_membership: true,
                    evidence: "isolated".into(),
                },
                verified_target: true,
                running: true,
                queued_prompts: 0,
                archived: false,
                needs_confirmation: false,
            })
            .collect();
        let calls = Arc::new(Calls::default());
        let state = Arc::new(StdMutex::new(State {
            batches,
            retire_on_batches: false,
            fail_next_unscoped_questions: false,
            fail_next_question_batches: false,
        }));
        let (activity_tx, _) = tokio::sync::broadcast::channel(64);
        let connection = Arc::new(Connection {
            identity: crate::InstanceIdentity {
                product_key: "question-batch-counting".into(),
                registration: "reg-qb-counting".into(),
                incarnation: "inc-qb-1".into(),
                label: "Question Batch Counting".into(),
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
            state: Arc::clone(&state),
            activity_tx: activity_tx.clone(),
            calls: Arc::clone(&calls),
        });
        hub.register_adapter(Arc::new(Adapter { connection }))
            .expect("register question-batch adapter");
        let discovered = hub.discover().await.expect("discover");
        let source = discovered
            .into_iter()
            .find(|s| s.product_key == "question-batch-counting")
            .expect("discovered question-batch adapter");
        let attached = hub.attach(&source).await.expect("attach");
        hub.set_checked(&attached.public_id, true).expect("check");
        hub.refresh_inventory(&attached.public_id)
            .await
            .expect("refresh inventory");
        Harness {
            calls,
            state,
            activity_tx,
        }
    }
}

/// DSH `continued` question shape: the flat inventory always reports it
/// answerable, while admission-normalized `question_batches` decides whether a
/// queued reply currently hides it from the user.
fn queued_reply_batch(answerable: bool) -> question_batch_fake::FakeBatch {
    question_batch_fake::FakeBatch {
        session: "s1",
        expires_at_unix_ms: 0,
        answerable,
        flat_answerable: true,
        questions: 1,
    }
}

fn batch(
    session: &'static str,
    expires_at_unix_ms: i64,
    answerable: bool,
) -> question_batch_fake::FakeBatch {
    question_batch_fake::FakeBatch {
        session,
        expires_at_unix_ms,
        answerable,
        flat_answerable: answerable,
        questions: 1,
    }
}

async fn wait_for_question_batch_calls(
    calls: &question_batch_fake::Calls,
    predicate: impl Fn(&question_batch_fake::Calls) -> bool,
    what: &str,
) {
    for _ in 0..400 {
        if predicate(calls) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the monitor did not reach {what}");
}

/// While questions are pending at baseline with no native change and no expiry,
/// the monitor keeps polling the two O(1) unscoped inventories but must not
/// re-issue one normalized `question_batches` RPC per session per tick.
#[tokio::test(start_paused = true)]
async fn question_batch_monitor_keeps_unscoped_polling_without_per_tick_batch_rpcs() {
    use crate::transport::router::session_alerts::session_route_key;

    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(
        &hub,
        &["s1", "s2", "s3"],
        vec![
            batch("s1", 0, true),
            batch("s2", 0, true),
            batch("s3", 0, true),
        ],
    )
    .await;
    let targets = hub.alert_targets().expect("targets");
    assert_eq!(targets.len(), 3);
    let _ = session_route_key(&router.fingerprint(), &targets[0].session_public);
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(100),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    // Let the opening baseline (3 pending sessions) and the monitor's immediate
    // first tick run at paused t=0.
    for _ in 0..400 {
        if fake.calls.session_list_reads() >= 1
            && fake.calls.unscoped_questions() >= 1
            && fake.calls.batches() >= 3
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let baseline_ready = fake.calls.session_list_reads() >= 1
        && fake.calls.unscoped_questions() >= 1
        && fake.calls.batches() >= 3;
    assert!(
        baseline_ready,
        "the monitor did not finish its baseline: {:?}",
        (
            fake.calls.session_list_reads(),
            fake.calls.unscoped_questions(),
            fake.calls.batches()
        )
    );
    // The immediate first tick also runs at paused t=0. With the cache both the
    // baseline and that tick share one normalized read per pending session.
    let immediate_tick_ready = {
        for _ in 0..400 {
            if fake.calls.unscoped_questions() >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        fake.calls.unscoped_questions() >= 2
    };
    assert!(
        immediate_tick_ready,
        "the monitor did not run its first refresh tick"
    );
    let settled_batches = fake.calls.batches();
    assert!(
        outbox.try_recv().is_err(),
        "a question already pending at baseline must stay silent"
    );
    // Five more ticks with no AttentionChanged and no expiry crossing.
    for _ in 0..5 {
        tokio::time::advance(Duration::from_millis(100)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(
        fake.calls.unscoped_questions(),
        7,
        "the monitor must keep polling the unscoped question inventory every tick"
    );
    assert_eq!(
        fake.calls.unscoped_approvals(),
        7,
        "the monitor must keep polling the unscoped approval inventory every tick"
    );
    assert_eq!(
        fake.calls.batches(),
        settled_batches,
        "per-session question_batches must not be re-issued on each tick"
    );
    assert_eq!(
        settled_batches, 3,
        "baseline plus the immediate tick normalized only once per pending session \
         (observed {settled_batches} calls for 3 sessions)"
    );
    assert_eq!(fake.calls.batches_for("s1"), 1);
    assert_eq!(fake.calls.batches_for("s2"), 1);
    assert_eq!(fake.calls.batches_for("s3"), 1);
    assert!(
        outbox.try_recv().is_err(),
        "no phase transition was fabricated"
    );
}

/// AttentionChanged(session) remains the event that refreshes that session's
/// normalized count; resolving its question withdraws the alert, and the
/// following ticks neither poll `question_batches` again nor disturb a sibling
/// that is still waiting.
#[tokio::test(start_paused = true)]
async fn question_batch_attention_event_refreshes_only_the_named_session() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(
        &hub,
        &["s1", "s2"],
        vec![batch("s1", 0, true), batch("s2", 0, true)],
    )
    .await;
    let targets = hub.alert_targets().expect("targets");
    let public_id = |native: &str| {
        targets
            .iter()
            .find(|target| target.session_native == native)
            .expect("target")
            .session_public
            .clone()
    };
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &public_id("s1"),
    );
    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.batches() >= 2 && calls.unscoped_questions() >= 2,
        "the baseline and first tick",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    let baseline_batches = fake.calls.batches();
    assert_eq!(
        baseline_batches, 2,
        "two pending sessions are normalized once each while waiting"
    );
    assert_eq!(fake.calls.batches_for("s1"), 1);
    assert_eq!(fake.calls.batches_for("s2"), 1);

    // A desktop/native resolution removes s1's question; only s1 gets the
    // attention event.
    fake.set_batches(vec![batch("s2", 0, true)]);
    fake.emit(crate::ActivityEvent::AttentionChanged {
        session: crate::NativeSessionId("s1".into()),
    });
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(withdrawn.route_key, s1_route);
    assert_eq!(
        withdrawn.phase, 1,
        "running after the question was resolved"
    );
    assert_eq!(withdrawn.pending_count, 0);
    assert_eq!(
        fake.calls.batches_for("s1"),
        2,
        "the event read normalized the named session once"
    );
    assert_eq!(
        fake.calls.scoped_approvals(),
        1,
        "the event read also refreshed the named session's approval lane"
    );
    assert_eq!(
        fake.calls.batches_for("s2"),
        1,
        "a sibling's normalized count is untouched by the event read"
    );

    // Ticks keep reading the O(1) unscoped inventories, but no further
    // per-session batch RPCs happen.
    let unscoped_before = fake.calls.unscoped_questions();
    let total_before = fake.calls.batches();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        fake.calls.unscoped_questions() >= unscoped_before + 4,
        "ticks still poll the unscoped inventory"
    );
    assert_eq!(
        fake.calls.batches(),
        total_before,
        "no per-session question_batches RPCs between events"
    );
    assert_eq!(fake.calls.batches_for("s1"), 2);
    assert_eq!(fake.calls.batches_for("s2"), 1);
    assert!(
        outbox.try_recv().is_err(),
        "still-pending s2 must not emit a transition while waiting"
    );
}

/// A time-bounded answerable batch expiring with no native event must still
/// withdraw the alert: the unchecked flat expiry crossing refreshes that
/// session's normalized count exactly once, which drops to zero because only an
/// unanswerable sibling remains. No per-tick batch polling occurs before or
/// after the transition.
#[tokio::test]
async fn expired_question_batch_refreshes_once_and_withdraws_without_poll_storm() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(&hub, &["s1"], Vec::new()).await;
    let targets = hub.alert_targets().expect("targets");
    let route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets[0].session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.unscoped_questions() >= 1 && calls.session_list_reads() >= 1,
        "the idle baseline",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;
    assert_eq!(
        fake.calls.batches(),
        0,
        "an idle baseline issues no normalized batch read"
    );

    let expires = crate::util::now_unix_ms() + 900;
    fake.set_batches(vec![
        batch("s1", expires, true),
        batch("s1", expires + 60_000, false),
    ]);
    fake.emit(crate::ActivityEvent::AttentionChanged {
        session: crate::NativeSessionId("s1".into()),
    });
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.route_key, route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(
        awaiting.pending_count, 1,
        "one answerable batch; the unanswerable sibling is not counted"
    );
    assert_eq!(
        fake.calls.batches_for("s1"),
        1,
        "the AttentionChanged event normalizes the named session"
    );
    // Wait for the next tick to reconcile the cache metadata once, then check
    // that ticks before expiry reuse the normalized count.
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.batches_for("s1") >= 2,
        "the one metadata reconcile after the event",
    )
    .await;
    let before_expiry = fake.calls.batches_for("s1");
    assert!(
        before_expiry <= 2,
        "the event plus at most one metadata reconcile; got {before_expiry} calls"
    );
    let unscoped_before = fake.calls.unscoped_questions();
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(
        fake.calls.unscoped_questions() >= unscoped_before + 4,
        "ticks keep polling the unscoped inventory before expiry"
    );
    assert_eq!(
        fake.calls.batches_for("s1"),
        before_expiry,
        "ticks between the event and expiry must not re-issue normalized batch reads"
    );

    // Cross the answerable batch's TTL with no native event.
    let withdrawn = tokio::time::timeout(Duration::from_secs(3), next_alert(&mut outbox))
        .await
        .expect("question expiry must withdraw the alert");
    assert_eq!(withdrawn.route_key, route);
    assert_eq!(
        withdrawn.phase, 1,
        "running after the answerable batch expired"
    );
    assert_eq!(withdrawn.pending_count, 0);
    assert_eq!(
        fake.calls.batches_for("s1"),
        before_expiry + 1,
        "the expiry crossing refreshes the normalized count exactly once"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fake.calls.batches_for("s1"),
        before_expiry + 1,
        "after the withdrawal no further per-tick batch reads occur"
    );
}

/// An answerability change that alters the batch guard is observed even when no
/// attention event is delivered: the flat-item shape fingerprint changes, the
/// next tick re-reads that session's normalized count once, and the alert
/// withdraws. Subsequent ticks reuse the refreshed count.
#[tokio::test(start_paused = true)]
async fn changed_batch_guard_without_event_refreshes_normalized_count_once() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(&hub, &["s1"], vec![batch("s1", 0, true)]).await;
    let targets = hub.alert_targets().expect("targets");
    let route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets[0].session_public,
    );
    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.batches_for("s1") >= 1 && calls.unscoped_questions() >= 2,
        "the baseline and first tick",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    assert_eq!(
        fake.calls.batches_for("s1"),
        1,
        "the pending batch at baseline stays silent and is not re-read per tick"
    );

    // The source marks the same flat question unanswerable (for example its
    // owner was replaced); only the guard changes, with no native event.
    fake.set_batches(vec![batch("s1", 0, false)]);
    let withdrawn = tokio::time::timeout(Duration::from_secs(2), next_alert(&mut outbox))
        .await
        .expect("a changed batch guard must refresh the normalized count and withdraw");
    assert_eq!(withdrawn.route_key, route);
    assert_eq!(
        withdrawn.phase, 1,
        "running after the only batch became unanswerable"
    );
    assert_eq!(withdrawn.pending_count, 0);
    assert_eq!(
        fake.calls.batches_for("s1"),
        2,
        "exactly one normalized refresh followed the guard change"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fake.calls.batches_for("s1"),
        2,
        "after the refresh the changed guard shape is cached and not polled"
    );
    assert!(outbox.try_recv().is_err());
}

/// Codex retires expired question batches only inside normalized
/// `question_batches` reads (its flat `snapshot()` still lists them). When a
/// session's only pending question expires, the monitor must issue one bounded
/// normalized read so the adapter retires it, then drop the cached shape and
/// never poll that expired session again while a sibling keeps ticking.
#[tokio::test]
async fn expired_question_batch_retired_only_by_normalized_read_is_retired_once() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let expires = crate::util::now_unix_ms() + 1_500;
    let fake = question_batch_fake::attach(
        &hub,
        &["s1", "s2"],
        vec![batch("s1", expires, true), batch("s2", 0, true)],
    )
    .await;
    // Like Codex: expired batches remain in flat questions(None) until the
    // normalized read for that session retires them.
    fake.retire_expired_on_batches(true);
    let targets = hub.alert_targets().expect("targets");
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets
            .iter()
            .find(|target| target.session_native == "s1")
            .expect("s1 target")
            .session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.session_list_reads() >= 1
                && calls.unscoped_questions() >= 2
                && calls.batches() >= 2
        },
        "the baseline and first tick",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    assert_eq!(
        fake.calls.batches_for("s1"),
        1,
        "s1 is normalized once at baseline and cached while its question is live"
    );
    assert_eq!(fake.calls.batches_for("s2"), 1);
    assert_eq!(fake.calls.retired_batches(), 0);
    let s1_before_expiry = fake.calls.batches_for("s1");

    // Cross s1's deadline with no native event. The tick withdraws s1's alert
    // (running) while s2 remains pending.
    let withdrawn = tokio::time::timeout(Duration::from_secs(4), next_alert(&mut outbox))
        .await
        .expect("s1 expiry must withdraw its alert");
    assert_eq!(withdrawn.route_key, s1_route);
    assert_eq!(
        withdrawn.phase, 1,
        "running after s1's only question expired"
    );
    assert_eq!(withdrawn.pending_count, 0);
    // Let several more ticks run while s2 keeps the monitor hot.
    let unscoped_at_withdrawal = fake.calls.unscoped_questions();
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.unscoped_questions() >= unscoped_at_withdrawal + 4,
        "ticks after the expiry withdrawal",
    )
    .await;
    assert_eq!(
        fake.calls.retired_batches(),
        1,
        "the expired Codex-style batch must be retired exactly once"
    );
    assert_eq!(
        fake.calls.batches_for("s1"),
        s1_before_expiry + 1,
        "one normalized read for the expired-only session retires it"
    );
    assert_eq!(
        fake.calls.batches_for("s2"),
        1,
        "the still-live sibling keeps reusing its cached normalized count"
    );
    let remaining: Vec<&'static str> = fake
        .state
        .lock()
        .unwrap()
        .batches
        .iter()
        .map(|batch| batch.session)
        .collect();
    assert_eq!(
        remaining,
        vec!["s2"],
        "the expired s1 batch must no longer remain in the adapter inventory"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        fake.calls.batches_for("s1"),
        s1_before_expiry + 1,
        "an expired-only session must not be polled on every subsequent tick"
    );
    assert_eq!(fake.calls.retired_batches(), 1);
}

/// DSH's unnormalized flat question inventory keeps reporting a `continued`
/// question as answerable with an unchanged guard/version while its reply sits
/// in the inbox (`reply_queued` is visible only through `normalize_admission`).
/// If that queued reply is later dropped without a native settlement event,
/// normalized admission flips back to answerable with the same flat shape. A
/// cached normalized zero must therefore be revalidated within a bounded TTL
/// so the alert re-raises, while positive counts are not polled per tick.
#[tokio::test(start_paused = true)]
async fn normalized_zero_with_unchanged_flat_shape_is_revalidated_within_bounded_ttl() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    // s1's continued question has a queued reply (normalized answerable=false,
    // flat answerable=true). s2 keeps pending attention alive so the monitor
    // keeps refreshing the unscoped inventories.
    let fake = question_batch_fake::attach(
        &hub,
        &["s1", "s2"],
        vec![
            question_batch_fake::FakeBatch {
                session: "s1",
                expires_at_unix_ms: 0,
                answerable: false,
                flat_answerable: true,
                questions: 1,
            },
            batch("s2", 0, true),
        ],
    )
    .await;
    let targets = hub.alert_targets().expect("targets");
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets
            .iter()
            .find(|target| target.session_native == "s1")
            .expect("s1 target")
            .session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.unscoped_questions() >= 1
                && calls.session_list_reads() >= 1
                && calls.batches_for("s1") >= 1
                && calls.batches_for("s2") >= 1
        },
        "the baseline with s1 reply_queued",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    expect_no_alert(&mut outbox, Duration::from_millis(100)).await;
    let cached_zero_reads = fake.calls.batches_for("s1");
    assert_eq!(cached_zero_reads, 1);
    assert_eq!(fake.calls.retired_batches(), 0);
    assert_eq!(fake.calls.batches_for("s2"), 1);

    // The queued reply is dropped without settling the native question and
    // without a questions_changed event. Normalized admission flips back to
    // answerable, while the flat guard/version/items are byte-identical.
    fake.set_batches(vec![
        question_batch_fake::FakeBatch {
            session: "s1",
            expires_at_unix_ms: 0,
            answerable: true,
            flat_answerable: true,
            questions: 1,
        },
        batch("s2", 0, true),
    ]);
    let awaiting = tokio::time::timeout(Duration::from_secs(3), next_alert(&mut outbox))
        .await
        .expect("bounded zero revalidation must re-raise the answerable question");
    assert_eq!(awaiting.route_key, s1_route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);
    assert_eq!(
        fake.calls.batches_for("s1"),
        cached_zero_reads + 1,
        "one bounded revalidation refreshes the stale zero; no per-tick storm"
    );
    assert_eq!(
        fake.calls.batches_for("s2"),
        1,
        "the positive cached count is not revalidated by the zero-TTL bound"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        fake.calls.batches_for("s1"),
        cached_zero_reads + 1,
        "the refreshed positive count is reused by subsequent ticks"
    );
    assert!(outbox.try_recv().is_err());
}

/// A transport rebuild replaces the `HostRouter` while the desktop `Runtime`
/// keeps `Arc<Hub>` alive. The old session-alert monitor must stop with the
/// router (shutdown receiver + released adapter watches), not keep ticking
/// against the dropped router's outbox and retained-alert buffer forever.
#[tokio::test]
async fn dropped_router_stops_its_session_alert_monitor_while_hub_lives() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let registration = "reg-alert-drop";
    let adapter = attach_spec(
        &hub,
        shared_spec(registration).with_runtime_phase("running"),
    )
    .await;
    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    let shutdown = router.shutdown_sender();
    wait_for_background_watch(&adapter, registration).await;
    for _ in 0..64 {
        if shutdown.receiver_count() >= 4 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shutdown.receiver_count(),
        4,
        "the alert monitor must hold a shutdown receiver beside the three maintenance loops"
    );
    assert!(adapter.watcher_count(registration) >= 1);
    // The running baseline is silent.
    expect_no_alert(&mut outbox, Duration::from_millis(20)).await;

    // Rebuild the relay: drop the old router while the Hub process stays alive.
    drop(router);
    for _ in 0..200 {
        if shutdown.receiver_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        shutdown.receiver_count(),
        0,
        "every loop owned by the dropped router, including the alert monitor, must release its shutdown receiver"
    );

    // Synthetic prunes closed watches on emit. Give aborted watch tasks a
    // bounded moment to drop their receivers; a leaked monitor keeps a live
    // watch forever and every emit succeeds (and would emit a completed alert).
    let mut emitted = usize::MAX;
    for _ in 0..100 {
        emitted = adapter.emit(
            registration,
            crate::SourceEvent::RunPhaseChanged {
                session: native(),
                running: false,
            },
        );
        if emitted == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        emitted, 0,
        "the replaced monitor must not retain a watch on the old router"
    );
    assert_eq!(adapter.watcher_count(registration), 0);
    // The old monitor's outbox clone is gone too: the receiver is closed with
    // no queued stale alert.
    assert!(
        matches!(
            outbox.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                | Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ),
        "no stale alert may remain queued on the old router's outbox"
    );
    // Keep the process-lifetime Hub Arc alive past the assertion (desktop Runtime).
    drop(hub);
}

/// Paused-time red/green guard for tick-driven attention reconciliation: the
/// stored `needs_confirmation` row must follow both a tick-only withdrawal
/// (TTL expiry/resolution observed through the unscoped inventory) and a
/// tick-only recovered pending attention, exactly like the event paths do.
#[tokio::test(start_paused = true)]
async fn tick_attention_reconciliation_updates_session_needs_confirmation() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let registration = "reg-needs-confirmation";
    let approval = approval_named("approval-expiry", 60_000);
    let adapter = attach_spec(
        &hub,
        shared_spec(registration)
            .with_runtime_phase("running")
            .with_approval(approval.clone()),
    )
    .await;
    let target = hub.alert_targets().expect("targets")[0].clone();
    let needs_confirmation = |hub: &Arc<crate::Hub>, target: &crate::router::AlertTarget| {
        hub.store()
            .session_by_public(&target.authority, &target.session_public)
            .expect("session row")
            .expect("session exists")
            .needs_confirmation
    };
    router.enable_session_alerts_with(fast_config(Duration::from_millis(50)));
    wait_for_background_watch(&adapter, registration).await;
    expect_no_alert(&mut outbox, Duration::from_millis(60)).await;
    // Arm the stored attention flag through the event path.
    adapter.emit(
        registration,
        crate::SourceEvent::ApprovalRequested(approval),
    );
    expect_no_alert(&mut outbox, Duration::from_millis(40)).await;
    assert!(
        needs_confirmation(&hub, &target),
        "event path must mark the session as needing confirmation"
    );

    // The approval expires/resolves without a native event: only the tick's
    // unscoped inventory observes zero pending and withdraws the alert.
    assert!(adapter.set_approvals(registration, Vec::new()));
    let withdrawn = next_alert(&mut outbox).await;
    assert_eq!(withdrawn.phase, 1, "running after approval expiry");
    assert!(
        !needs_confirmation(&hub, &target),
        "tick-only withdrawal must clear sessions.needs_confirmation"
    );
    drop(hub);
}

#[tokio::test(start_paused = true)]
async fn tick_recovered_pending_attention_sets_session_needs_confirmation() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    // s1's continued question has a queued reply (normalized answerable=false)
    // while s2 keeps pending attention alive so ticks refresh unscoped
    // inventories. Later the queued reply is dropped without any native event:
    // only the tick's normalized-zero revalidation recovers s1's pending
    // question and raises the alert.
    let fake = question_batch_fake::attach(
        &hub,
        &["s1", "s2"],
        vec![
            question_batch_fake::FakeBatch {
                session: "s1",
                expires_at_unix_ms: 0,
                answerable: false,
                flat_answerable: true,
                questions: 1,
            },
            batch("s2", 0, true),
        ],
    )
    .await;
    let targets = hub.alert_targets().expect("targets");
    let s1_target = targets
        .iter()
        .find(|target| target.session_native == "s1")
        .expect("s1 target")
        .clone();
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &s1_target.session_public,
    );
    let needs_confirmation = |hub: &Arc<crate::Hub>, target: &crate::router::AlertTarget| {
        hub.store()
            .session_by_public(&target.authority, &target.session_public)
            .expect("session row")
            .expect("session exists")
            .needs_confirmation
    };
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.unscoped_questions() >= 1
                && calls.session_list_reads() >= 1
                && calls.batches_for("s1") >= 1
                && calls.batches_for("s2") >= 1
        },
        "the baseline with s1 reply_queued",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    expect_no_alert(&mut outbox, Duration::from_millis(100)).await;
    assert!(
        !needs_confirmation(&hub, &s1_target),
        "normalized-zero s1 starts without the attention flag"
    );

    fake.set_batches(vec![
        question_batch_fake::FakeBatch {
            session: "s1",
            expires_at_unix_ms: 0,
            answerable: true,
            flat_answerable: true,
            questions: 1,
        },
        batch("s2", 0, true),
    ]);
    let awaiting = next_alert(&mut outbox).await;
    assert_eq!(awaiting.route_key, s1_route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);
    assert!(
        needs_confirmation(&hub, &s1_target),
        "tick-only recovered pending attention must set sessions.needs_confirmation"
    );
    drop(hub);
}

/// A DSH `continued` question with a queued reply caches a normalized zero
/// while the flat guard stays answerable. Only the bounded zero revalidation
/// can notice the queued reply being dropped without a native event, and for a
/// single-session instance that revalidation tick is also the only reason the
/// monitor keeps polling at all. A single transient unscoped inventory failure
/// on that tick must not permanently gate off attention polling: the next tick
/// retries from authoritative inventories and raises the alert.
#[tokio::test(start_paused = true)]
async fn transient_unscoped_question_failure_during_zero_revalidation_recovers_single_session() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(&hub, &["s1"], vec![queued_reply_batch(false)]).await;
    let targets = hub.alert_targets().expect("targets");
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets
            .iter()
            .find(|target| target.session_native == "s1")
            .expect("s1 target")
            .session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.unscoped_questions() >= 1
                && calls.session_list_reads() >= 1
                && calls.batches_for("s1") >= 1
        },
        "the single-session baseline with s1 reply_queued",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    let baseline_unscoped = fake.calls.unscoped_questions();
    assert_eq!(fake.calls.batches_for("s1"), 1);

    // The next zero-revalidation deadline is the only reason this quiet
    // single-session instance will tick an inventory read again.
    fake.arm_unscoped_questions_failure();
    tokio::time::advance(Duration::from_millis(1_100)).await;
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.unscoped_questions() > baseline_unscoped,
        "the due zero-revalidation tick to attempt its inventory read",
    )
    .await;
    assert!(
        !fake.armed_failure_remaining(),
        "the one-shot unscoped failure must have been consumed by the due tick"
    );

    // Queued reply dropped without settling the native question and without a
    // questions_changed event: normalized admission flips back to answerable
    // while the flat guard/version/items are byte-identical.
    fake.set_batches(vec![queued_reply_batch(true)]);
    let awaiting = tokio::time::timeout(Duration::from_secs(4), next_alert(&mut outbox))
        .await
        .expect(
            "a transient failed revalidation must not kill recovery of the answerable question",
        );
    assert_eq!(awaiting.route_key, s1_route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    // The recovered positive count is cached; no alert storm or duplicate.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        outbox.try_recv().is_err(),
        "recovery must publish the awaiting_question alert exactly once"
    );
}

/// The per-session normalized `question_batches` read is a second failure point
/// inside the same zero-revalidation tick. Clearing the half-updated cache must
/// still leave a retry obligation so the next tick observes the flip.
#[tokio::test(start_paused = true)]
async fn transient_question_batches_failure_during_zero_revalidation_recovers_single_session() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(&hub, &["s1"], vec![queued_reply_batch(false)]).await;
    let targets = hub.alert_targets().expect("targets");
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets
            .iter()
            .find(|target| target.session_native == "s1")
            .expect("s1 target")
            .session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.unscoped_questions() >= 1
                && calls.session_list_reads() >= 1
                && calls.batches_for("s1") >= 1
        },
        "the single-session baseline with s1 reply_queued",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    let baseline_batches = fake.calls.batches_for("s1");
    assert_eq!(baseline_batches, 1);

    fake.arm_question_batches_failure();
    tokio::time::advance(Duration::from_millis(1_100)).await;
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.batches_for("s1") > baseline_batches,
        "the due zero-revalidation tick to attempt its normalized batch read",
    )
    .await;
    assert!(
        !fake.armed_failure_remaining(),
        "the one-shot question_batches failure must have been consumed by the due tick"
    );

    fake.set_batches(vec![queued_reply_batch(true)]);
    let awaiting = tokio::time::timeout(Duration::from_secs(4), next_alert(&mut outbox))
        .await
        .expect("a failed normalized read must not discard the zero-revalidation retry");
    assert_eq!(awaiting.route_key, s1_route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        outbox.try_recv().is_err(),
        "recovery must publish the awaiting_question alert exactly once"
    );
}

/// `AttentionChangedAll` is an instance-wide notice that pending attention may
/// have changed. If its refresh fails while no tracked session has pending
/// attention yet (only cached normalized zeros exist), the event must not be
/// lost: the next tick retries and raises a question that became answerable.
#[tokio::test(start_paused = true)]
async fn transient_attention_changed_all_failure_keeps_idle_instance_polling() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(&hub, &["s1"], vec![queued_reply_batch(false)]).await;
    let targets = hub.alert_targets().expect("targets");
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets
            .iter()
            .find(|target| target.session_native == "s1")
            .expect("s1 target")
            .session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.unscoped_questions() >= 1
                && calls.session_list_reads() >= 1
                && calls.batches_for("s1") >= 1
        },
        "the single-session baseline with s1 reply_queued",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    let baseline_unscoped = fake.calls.unscoped_questions();

    fake.arm_unscoped_questions_failure();
    fake.emit(crate::ActivityEvent::AttentionChangedAll);
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.unscoped_questions() > baseline_unscoped,
        "AttentionChangedAll to attempt its instance inventory refresh",
    )
    .await;
    assert!(
        !fake.armed_failure_remaining(),
        "the one-shot unscoped failure must have been consumed by AttentionChangedAll"
    );

    fake.set_batches(vec![queued_reply_batch(true)]);
    let awaiting = tokio::time::timeout(Duration::from_secs(4), next_alert(&mut outbox))
        .await
        .expect("an idle instance must retry a failed AttentionChangedAll refresh");
    assert_eq!(awaiting.route_key, s1_route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    // Retrying is one bounded refresh, not a per-tick storm.
    let batches_after_alert = fake.calls.batches_for("s1");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        outbox.try_recv().is_err(),
        "recovery must publish the awaiting_question alert exactly once"
    );
    assert_eq!(
        fake.calls.batches_for("s1"),
        batches_after_alert,
        "the recovered positive count must be cached between ticks"
    );
}

/// Same idle-instance failure recovery when `AttentionChangedAll` fails inside
/// the per-session normalized batch read rather than the flat inventory.
#[tokio::test(start_paused = true)]
async fn transient_attention_changed_all_batch_failure_keeps_idle_instance_polling() {
    let (hub, router, _device, mut outbox) = fixture_with_outbox().await;
    let fake = question_batch_fake::attach(&hub, &["s1"], vec![queued_reply_batch(false)]).await;
    let targets = hub.alert_targets().expect("targets");
    let s1_route = crate::transport::router::session_alerts::session_route_key(
        &router.fingerprint(),
        &targets
            .iter()
            .find(|target| target.session_native == "s1")
            .expect("s1 target")
            .session_public,
    );
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| {
            calls.unscoped_questions() >= 1
                && calls.session_list_reads() >= 1
                && calls.batches_for("s1") >= 1
        },
        "the single-session baseline with s1 reply_queued",
    )
    .await;
    expect_no_alert(&mut outbox, Duration::from_millis(80)).await;
    let baseline_batches = fake.calls.batches_for("s1");

    fake.arm_question_batches_failure();
    fake.emit(crate::ActivityEvent::AttentionChangedAll);
    wait_for_question_batch_calls(
        &fake.calls,
        |calls| calls.batches_for("s1") > baseline_batches,
        "AttentionChangedAll to attempt its normalized batch refresh",
    )
    .await;
    assert!(
        !fake.armed_failure_remaining(),
        "the one-shot batch failure must have been consumed by AttentionChangedAll"
    );

    fake.set_batches(vec![queued_reply_batch(true)]);
    let awaiting = tokio::time::timeout(Duration::from_secs(4), next_alert(&mut outbox))
        .await
        .expect("an idle instance must retry a failed normalized AttentionChangedAll refresh");
    assert_eq!(awaiting.route_key, s1_route);
    assert_eq!(awaiting.phase, 3, "awaiting_question");
    assert_eq!(awaiting.pending_count, 1);

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        outbox.try_recv().is_err(),
        "recovery must publish the awaiting_question alert exactly once"
    );
}
