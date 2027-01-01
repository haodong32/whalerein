mod common;

use std::time::Duration;

use whalerein_hub::{
    Decision, IsolationConfig, PublicSessionId, QuestionAnswer, ReceiptState, Rights, SourceEvent,
    SyntheticInstanceSpec,
};

use common::*;

fn approval_spec(registration: &str, fingerprint: &str) -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
        .with_send()
        .with_session(session("native-shared", "Session", true, true, None))
        .with_approval(approval_fixture("approval-1", "native-shared", "guard-1"))
}

async fn emit_and_read(
    fixture: &Fixture,
    registration: &str,
    session: &PublicSessionId,
    request: whalerein_hub::ApprovalRequest,
) -> (
    whalerein_hub::RoutedApproval,
    tokio::sync::mpsc::Receiver<whalerein_hub::RoutedEvent>,
) {
    let mut events = watch_session(&fixture.hub, &device(PHONE), session).await;
    fixture
        .adapter
        .emit(registration, SourceEvent::ApprovalRequested(request));
    let approval = next_approval(&mut events).await;
    (approval, events)
}

#[tokio::test]
async fn ac26_same_native_approval_id_on_two_instances_gets_distinct_public_ids_and_decisions() {
    let fixture = fixture(vec![
        approval_spec("reg-a", "fp-a"),
        approval_spec("reg-b", "fp-b"),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let session_b = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &b.public_id)
            .expect("b"),
    );
    let (approval_a, _events_a) = emit_and_read(
        &fixture,
        "reg-a",
        &session_a,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    let (approval_b, _events_b) = emit_and_read(
        &fixture,
        "reg-b",
        &session_b,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    assert_ne!(approval_a.approval_id, approval_b.approval_id);
    assert_ne!(approval_a.session, approval_b.session);

    let digest_a = approval_digest(&approval_a);
    let approved = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval_a, Decision::Approve, &digest_a, 1, "op-approve-a"),
        )
        .await
        .expect("approve a");
    assert_eq!(approved.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 1);
    assert_eq!(fixture.adapter.resolve_count("reg-b"), 0);

    let digest_b = approval_digest(&approval_b);
    let rejected = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval_b, Decision::Reject, &digest_b, 1, "op-reject-b"),
        )
        .await
        .expect("reject b");
    assert_eq!(rejected.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 1);
    assert_eq!(fixture.adapter.resolve_count("reg-b"), 1);
}

// The unscoped approval inbox aggregates every shared Agent. One Agent whose
// adapter cannot answer (transport error or a hung call) must not hide the
// other Agents' pending approvals: the phone shows the union and can approve.
#[tokio::test]
async fn ac26_unscoped_approvals_skip_a_failing_agent() {
    let fixture = fixture(vec![
        approval_spec("reg-a", "fp-a"),
        approval_spec("reg-b", "fp-b").with_approval_list_error(|| {
            whalerein_hub::AdapterError::Transport("reg-b approvals down".into())
        }),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let _b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let (_approval_a, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session_a,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;

    let approvals = fixture
        .hub
        .approvals(&device(PHONE), None)
        .await
        .expect("an unscoped inbox is best-effort per Agent");
    assert!(
        approvals.iter().any(|row| row.session == session_a),
        "the healthy Agent's pending approval must survive a failing sibling: {:?}",
        approvals
    );
}

// The same best-effort aggregation must hold when a sibling cannot even be
// asked: with one operation slot per instance, a gated read on A holds A's
// only permit, so A is Busy. The unscoped inbox must still return healthy B's
// pending approval, while a scoped read of A stays a typed Busy for retry.
#[tokio::test]
async fn ac26_unscoped_approvals_skip_a_busy_agent_and_keep_scoped_busy_fatal() {
    let limits = IsolationConfig {
        max_operations_per_instance: 1,
        ..IsolationConfig::default()
    };
    let read_gate = Gate::new();
    let approval_b_request = approval_fixture("approval-1", "native-shared", "guard-1");
    let fixture = fixture_with(
        vec![
            SyntheticInstanceSpec::new("reg-a", "reg-a", "fp-a", isolated_store())
                .with_send()
                .with_session(session("native-a", "Session", true, true, None))
                .with_read_gate(read_gate.clone()),
            SyntheticInstanceSpec::new("reg-b", "reg-b", "fp-b", isolated_store())
                .with_send()
                .with_session(session("native-shared", "Session", true, true, None))
                .with_approval(approval_b_request.clone()),
        ],
        limits,
    )
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let session_b = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &b.public_id)
            .expect("b"),
    );

    let hub = fixture.hub.clone();
    let stalled_session = session_a.clone();
    let stalled = tokio::spawn(async move {
        hub.dispatch(
            &device(PHONE),
            read_op(&stalled_session, "op-a-stalled-read"),
        )
        .await
    });
    read_gate.wait_entered().await;

    let mut events = watch_session(&fixture.hub, &device(PHONE), &session_b).await;
    fixture
        .adapter
        .emit("reg-b", SourceEvent::ApprovalRequested(approval_b_request));
    let approval_b = next_approval(&mut events).await;
    assert_eq!(approval_b.session, session_b);

    let busy = fixture
        .hub
        .dispatch(&device(PHONE), interrupt_op(&session_a, "op-a-interrupt"))
        .await;
    assert!(
        matches!(busy, Err(whalerein_hub::HubError::Busy)),
        "A's only operation permit is held by the gated read: {busy:?}"
    );

    let approvals = fixture
        .hub
        .approvals(&device(PHONE), None)
        .await
        .expect("an unscoped inbox must skip a Busy Agent instead of hiding healthy siblings");
    assert!(
        approvals
            .iter()
            .any(|row| row.session == session_b),
        "healthy B's pending approval must survive Busy sibling A: session_b={session_b} approval_b={approval_b:?} rows={approvals:?}"
    );
    assert!(
        approvals.iter().any(|row| row.approval_id == approval_b.approval_id),
        "the unscoped inbox must expose the same approval alias B reported on watch: approval_b={approval_b:?} rows={approvals:?}"
    );
    assert!(
        approvals.iter().all(|row| row.instance == b.public_id),
        "only healthy B's rows belong in this inbox: b={} rows={approvals:?}",
        b.public_id
    );
    assert!(
        approvals.iter().all(|row| row.session != session_a),
        "saturated A has no pending approval to report: {approvals:?}"
    );

    let scoped = fixture
        .hub
        .approvals(&device(PHONE), Some(&session_a))
        .await;
    assert!(
        matches!(scoped, Err(whalerein_hub::HubError::Busy)),
        "a scoped read of the saturated Agent must keep its fatal Busy: {scoped:?}"
    );

    read_gate.release();
    assert_eq!(
        stalled.await.expect("join").expect("read").state,
        ReceiptState::Confirmed
    );
}

#[tokio::test]
async fn ac26_public_digest_and_version_are_checked_before_dispatch() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let (approval, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    let digest = approval_digest(&approval);
    let wrong_digest = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(
                &approval,
                Decision::Approve,
                &"0".repeat(64),
                1,
                "op-wrong-digest",
            ),
        )
        .await
        .expect("denied");
    assert_eq!(wrong_digest.state, ReceiptState::Denied);
    assert_eq!(
        wrong_digest.detail.as_deref(),
        Some("approval_guard_mismatch")
    );
    let wrong_version = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 2, "op-wrong-version"),
        )
        .await
        .expect("denied");
    assert_eq!(wrong_version.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 0);

    let approved = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-correct"),
        )
        .await
        .expect("approved");
    assert_eq!(approved.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 1);
}

#[tokio::test]
async fn ac26_a_stale_native_guard_is_rejected_by_the_adapter_owned_check() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let (approval, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    fixture
        .adapter
        .rotate_native_guard("reg-a", "approval-1", "guard-2");
    let digest = approval_digest(&approval);
    let rejected = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-stale-guard"),
        )
        .await
        .expect("rejected");
    assert_eq!(rejected.state, ReceiptState::Rejected);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 0);
}

#[tokio::test]
async fn ac26_one_decision_only_and_duplicate_recovery_returns_the_original_outcome() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let (approval, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    let digest = approval_digest(&approval);
    let first = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-decide"),
        )
        .await
        .expect("decided");
    assert_eq!(first.state, ReceiptState::Confirmed);
    let second = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Reject, &digest, 1, "op-decide-again"),
        )
        .await
        .expect("denied");
    assert_eq!(second.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 1);
    let duplicate = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-decide"),
        )
        .await
        .expect("duplicate");
    assert_eq!(duplicate.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 1);
    assert_eq!(
        fixture
            .hub
            .recover(&device(PHONE), "op-decide")
            .expect("recover")
            .expect("row")
            .state,
        ReceiptState::Confirmed
    );
}

#[tokio::test]
async fn ac26_restart_retires_old_public_ids_and_new_incarnations_mint_new_ones() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let (old_approval, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;

    fixture.adapter.set_incarnation("reg-a", "inc-2");
    let candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    let reattached = fixture
        .hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("reattach");
    fixture
        .hub
        .refresh_inventory(&reattached.public_id)
        .await
        .expect("refresh");
    let new_session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &reattached.public_id)
            .expect("sessions"),
    );
    let digest = approval_digest(&old_approval);
    let denied = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&old_approval, Decision::Approve, &digest, 1, "op-old-id"),
        )
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);

    let mut events = watch_session(&fixture.hub, &device(PHONE), &new_session).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::ApprovalRequested(approval_fixture("approval-1", "native-shared", "guard-1")),
    );
    let new_approval = next_approval(&mut events).await;
    assert_ne!(new_approval.approval_id, old_approval.approval_id);
    let new_digest = approval_digest(&new_approval);
    assert_eq!(
        fixture
            .hub
            .dispatch(
                &device(PHONE),
                approval_op(
                    &new_approval,
                    Decision::Approve,
                    &new_digest,
                    1,
                    "op-new-id"
                ),
            )
            .await
            .expect("new approval")
            .state,
        ReceiptState::Confirmed
    );
}

#[tokio::test]
async fn ac26_expired_or_unshared_approvals_are_denied_before_native_resolution() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut expired = approval_fixture("approval-1", "native-shared", "guard-1");
    expired.expires_at_unix_ms = whalerein_hub::util::now_unix_ms() - 1_000;
    let (expired_approval, _events) = emit_and_read(&fixture, "reg-a", &session, expired).await;
    let digest = approval_digest(&expired_approval);
    let denied = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(
                &expired_approval,
                Decision::Approve,
                &digest,
                1,
                "op-expired",
            ),
        )
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 0);

    let (approval, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-2", "native-shared", "guard-2"),
    )
    .await;
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    let digest = approval_digest(&approval);
    let unshared = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-unshared"),
        )
        .await
        .expect("denied");
    assert_eq!(unshared.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 0);
}

#[tokio::test]
async fn ac26_question_answers_are_bound_and_taken_once() {
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-shared", "Session", true, true, None))
        .with_question(question_fixture("question-1", "native-shared", "q-guard"));
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionRequested(question_fixture("question-1", "native-shared", "q-guard")),
    );
    let question = next_question(&mut events).await;
    let invalid = fixture
        .hub
        .dispatch(
            &device(PHONE),
            question_op(
                &question.question_id,
                &session,
                QuestionAnswer {
                    selected: vec!["a".into(), "b".into()],
                    free_text: None,
                },
                "op-invalid-answer",
            ),
        )
        .await;
    assert!(invalid.is_err());
    let answered = fixture
        .hub
        .dispatch(
            &device(PHONE),
            question_op(
                &question.question_id,
                &session,
                QuestionAnswer {
                    selected: vec!["a".into()],
                    free_text: None,
                },
                "op-answer",
            ),
        )
        .await
        .expect("answered");
    assert_eq!(answered.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.answer_count("reg-a"), 1);
    let duplicate = fixture
        .hub
        .dispatch(
            &device(PHONE),
            question_op(
                &question.question_id,
                &session,
                QuestionAnswer {
                    selected: vec!["a".into()],
                    free_text: None,
                },
                "op-answer",
            ),
        )
        .await
        .expect("duplicate");
    assert_eq!(duplicate.state, ReceiptState::Confirmed);
    let second = fixture
        .hub
        .dispatch(
            &device(PHONE),
            question_op(
                &question.question_id,
                &session,
                QuestionAnswer {
                    selected: vec!["b".into()],
                    free_text: None,
                },
                "op-answer-2",
            ),
        )
        .await
        .expect("denied");
    assert_eq!(second.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.answer_count("reg-a"), 1);
}

#[tokio::test]
async fn ac26_a_grant_without_approve_right_cannot_resolve() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    fixture
        .hub
        .admit_cloud_device(
            &device("reader"),
            key("reader"),
            Rights {
                read: true,
                watch: true,
                ..Rights::NONE
            },
        )
        .expect("reader");
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let (approval, _events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    let digest = approval_digest(&approval);
    let denied = fixture
        .hub
        .dispatch(
            &device("reader"),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-no-right"),
        )
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
    let _ = Duration::from_secs(1);
}

#[tokio::test]
async fn ac26_a_recycled_native_approval_id_supersedes_the_old_public_mapping() {
    let fixture = fixture(vec![approval_spec("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let (old_approval, mut events) = emit_and_read(
        &fixture,
        "reg-a",
        &session,
        approval_fixture("approval-1", "native-shared", "guard-1"),
    )
    .await;
    let mut recycled = approval_fixture("approval-1", "native-shared", "guard-2");
    recycled.version = 2;
    fixture
        .adapter
        .emit("reg-a", SourceEvent::ApprovalRequested(recycled));
    let new_approval = next_approval(&mut events).await;
    assert_ne!(new_approval.approval_id, old_approval.approval_id);
    assert_eq!(new_approval.version, 2);

    let old_digest = approval_digest(&old_approval);
    let old = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(
                &old_approval,
                Decision::Approve,
                &old_digest,
                1,
                "op-old-recycled",
            ),
        )
        .await
        .expect("denied");
    assert_eq!(old.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 0);

    fixture
        .adapter
        .rotate_native_guard("reg-a", "approval-1", "guard-2");
    let new_digest = approval_digest(&new_approval);
    let new = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(
                &new_approval,
                Decision::Approve,
                &new_digest,
                2,
                "op-new-recycled",
            ),
        )
        .await
        .expect("approved");
    assert_eq!(new.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.resolve_count("reg-a"), 1);
}

#[tokio::test]
async fn ac26_same_native_question_id_on_two_instances_stays_distinct() {
    let question_spec = |registration: &str, fingerprint: &str| {
        SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
            .with_send()
            .with_session(session("native-q", "Session", true, true, None))
            .with_question(question_fixture("question-1", "native-q", "q-guard"))
    };
    let fixture = fixture(vec![
        question_spec("reg-a", "fp-a"),
        question_spec("reg-b", "fp-b"),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let session_b = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &b.public_id)
            .expect("b"),
    );
    let mut events_a = watch_session(&fixture.hub, &device(PHONE), &session_a).await;
    let mut events_b = watch_session(&fixture.hub, &device(PHONE), &session_b).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionRequested(question_fixture("question-1", "native-q", "q-guard")),
    );
    fixture.adapter.emit(
        "reg-b",
        SourceEvent::QuestionRequested(question_fixture("question-1", "native-q", "q-guard")),
    );
    let question_a = next_question(&mut events_a).await;
    let question_b = next_question(&mut events_b).await;
    assert_ne!(question_a.question_id, question_b.question_id);

    let answer = QuestionAnswer {
        selected: vec!["a".into()],
        free_text: None,
    };
    assert_eq!(
        fixture
            .hub
            .dispatch(
                &device(PHONE),
                question_op(
                    &question_a.question_id,
                    &session_a,
                    answer.clone(),
                    "op-q-a"
                ),
            )
            .await
            .expect("a")
            .state,
        ReceiptState::Confirmed
    );
    assert_eq!(fixture.adapter.answer_count("reg-a"), 1);
    assert_eq!(fixture.adapter.answer_count("reg-b"), 0);
    assert_eq!(
        fixture
            .hub
            .dispatch(
                &device(PHONE),
                question_op(&question_b.question_id, &session_b, answer, "op-q-b"),
            )
            .await
            .expect("b")
            .state,
        ReceiptState::Confirmed
    );
    assert_eq!(fixture.adapter.answer_count("reg-b"), 1);
}

/// The legacy question fallback (an adapter that reports a legacy question
/// list but no native batch inventory) reads pending facts from the alias
/// store. A question resolved natively on the desktop is no longer pending for
/// `sessions_needing_confirmation`, the alert derivation, or dispatch; it must
/// not keep listing as an open, answerable batch or resolve by public id.
#[tokio::test]
async fn ac26_natively_resolved_legacy_question_is_no_longer_pending() {
    use whalerein_hub::{HubError, RoutedEvent};

    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-shared", "Session", true, true, None))
        .with_question(question_fixture("question-1", "native-shared", "q-guard"));
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionRequested(question_fixture("question-1", "native-shared", "q-guard")),
    );
    let question = next_question(&mut events).await;
    let pending = fixture
        .hub
        .questions(&device(PHONE), Some(&session))
        .expect("pending questions");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].question_id, question.question_id);

    // The desktop resolves the native question; no device answered it.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionResolved {
            native_id: "question-1".into(),
        },
    );
    match next_event(&mut events, Duration::from_secs(2)).await {
        Some(RoutedEvent::QuestionResolved { question: resolved }) => {
            assert_eq!(resolved, question.question_id)
        }
        other => panic!("resolved question event: {other:?}"),
    }

    let pending = fixture
        .hub
        .questions(&device(PHONE), Some(&session))
        .expect("pending questions");
    assert!(
        pending.is_empty(),
        "a natively resolved question must not list as pending: {pending:?}"
    );
    assert!(
        matches!(
            fixture.hub.question(&device(PHONE), &question.question_id),
            Err(HubError::QuestionNotFound)
        ),
        "a natively resolved question must not resolve by public id"
    );
}

/// Read events until the native resolution arrives; the watch may also report
/// the pending alias it materialized on attach, which is not the subject here.
async fn wait_for_approval_resolved(
    events: &mut tokio::sync::mpsc::Receiver<whalerein_hub::RoutedEvent>,
) -> whalerein_hub::PublicApprovalId {
    loop {
        match next_event(events, Duration::from_secs(2)).await {
            Some(whalerein_hub::RoutedEvent::ApprovalResolved { approval }) => return approval,
            Some(_) => continue,
            None => panic!("resolved approval event did not arrive"),
        }
    }
}

async fn wait_for_question_resolved(
    events: &mut tokio::sync::mpsc::Receiver<whalerein_hub::RoutedEvent>,
) -> whalerein_hub::PublicQuestionId {
    loop {
        match next_event(events, Duration::from_secs(2)).await {
            Some(whalerein_hub::RoutedEvent::QuestionResolved { question }) => return question,
            Some(_) => continue,
            None => panic!("resolved question event did not arrive"),
        }
    }
}

/// A native resolution records a terminal alias outcome without a device
/// answer. A stale answer submitted from a card the device had cached before
/// resolution must be refused at the Hub boundary instead of being admitted,
/// dispatched to the adapter, and reported as confirmed.
#[tokio::test]
async fn ac26_natively_resolved_question_rejects_a_stale_answer() {
    let request = question_fixture("question-1", "native-shared", "q-guard");
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-shared", "Session", true, true, None))
        .with_question(request.clone());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    fixture
        .adapter
        .emit("reg-a", SourceEvent::QuestionRequested(request));
    let question = next_question(&mut events).await;
    assert_eq!(
        fixture
            .hub
            .questions(&device(PHONE), Some(&session))
            .expect("pending questions")
            .len(),
        1,
        "the unresolved question is pending before the native resolution"
    );

    // The desktop resolves the native question; no device answered it.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionResolved {
            native_id: "question-1".into(),
        },
    );
    assert_eq!(
        wait_for_question_resolved(&mut events).await,
        question.question_id
    );

    let stale = fixture
        .hub
        .dispatch(
            &device(PHONE),
            question_op(
                &question.question_id,
                &session,
                QuestionAnswer {
                    selected: vec!["a".into()],
                    free_text: None,
                },
                "op-stale-answer",
            ),
        )
        .await
        .expect("dispatch");
    assert_eq!(
        stale.state,
        ReceiptState::Denied,
        "a natively resolved question must deny a stale answer: {stale:?}"
    );
    assert_eq!(
        fixture.adapter.answer_count("reg-a"),
        0,
        "a stale answer must not reach the adapter after a native resolution"
    );
}

/// A native approval resolution records only the alias outcome; it must drop
/// the alias from the pending list (the same pending-view invariant as
/// questions). The wire projection reports the still-readable card as terminal
/// state; `transport::router` tests pin `UNAVAILABLE`/`EXPIRED`.
#[tokio::test]
async fn ac26_natively_resolved_approval_is_not_listed_as_pending() {
    let request = approval_fixture("approval-1", "native-shared", "guard-1");
    let spec = SyntheticInstanceSpec::new("reg-a", "reg-a", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-shared", "Session", true, true, None))
        .with_approval(request.clone());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    fixture
        .adapter
        .emit("reg-a", SourceEvent::ApprovalRequested(request));
    let approval = next_approval(&mut events).await;
    assert_eq!(
        fixture
            .hub
            .approvals(&device(PHONE), Some(&session))
            .await
            .expect("pending approvals")
            .len(),
        1,
        "the unresolved approval is pending before the native resolution"
    );

    // The desktop resolves the native approval; no device decided it.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::ApprovalResolved {
            native_id: "approval-1".into(),
        },
    );
    assert_eq!(
        wait_for_approval_resolved(&mut events).await,
        approval.approval_id
    );

    let pending = fixture
        .hub
        .approvals(&device(PHONE), Some(&session))
        .await
        .expect("pending approvals");
    assert!(
        pending.is_empty(),
        "a natively resolved approval must not list as pending: {pending:?}"
    );
}

/// A stale decision for a natively resolved approval must be refused at the
/// Hub boundary instead of being admitted, dispatched to the adapter and
/// reported as confirmed.
#[tokio::test]
async fn ac26_natively_resolved_approval_rejects_a_stale_decision() {
    let request = approval_fixture("approval-1", "native-shared", "guard-1");
    let spec = SyntheticInstanceSpec::new("reg-a", "reg-a", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-shared", "Session", true, true, None))
        .with_approval(request.clone());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    fixture
        .adapter
        .emit("reg-a", SourceEvent::ApprovalRequested(request));
    let approval = next_approval(&mut events).await;

    // The desktop resolves the native approval; no device decided it.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::ApprovalResolved {
            native_id: "approval-1".into(),
        },
    );
    assert_eq!(
        wait_for_approval_resolved(&mut events).await,
        approval.approval_id
    );

    let digest = approval_digest(&approval);
    let stale = fixture
        .hub
        .dispatch(
            &device(PHONE),
            approval_op(&approval, Decision::Approve, &digest, 1, "op-stale-approve"),
        )
        .await
        .expect("dispatch");
    assert_eq!(
        stale.state,
        ReceiptState::Denied,
        "a natively resolved approval must deny a stale decision: {stale:?}"
    );
    assert_eq!(
        fixture.adapter.resolve_count("reg-a"),
        0,
        "a stale decision must not reach the adapter after a native resolution"
    );
}

// An unscoped inbox aggregates every shared Agent. If one Agent is unchecked
// (or re-attached to a new generation/incarnation) while its approvals read is
// in flight, the post-RPC publishability revalidation fails for that instance.
// It must only skip that one Agent, like a fenced/busy/failing sibling; the
// healthy B approval must survive. A scoped read of the changed Agent stays a
// typed fatal error.
#[tokio::test]
async fn ac26_unscoped_approvals_skip_agent_unchecked_during_read_and_keep_scoped_fatal() {
    let gate = Gate::new();
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("reg-a", "reg-a", "fp-a", isolated_store())
            .with_send()
            .with_session(session("native-a", "Session A", true, true, None))
            .with_approval_list_gate(gate.clone()),
        approval_spec("reg-b", "fp-b"),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let phone = device(PHONE);
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&phone, &a.public_id)
            .expect("sessions a"),
    );
    let session_b = session_id(
        &fixture
            .hub
            .sessions(&phone, &b.public_id)
            .expect("sessions b"),
    );

    let hub = fixture.hub.clone();
    let reader = tokio::spawn({
        let hub = hub.clone();
        let phone = phone.clone();
        async move { hub.approvals(&phone, None).await }
    });
    gate.wait_entered().await;
    // Uncheck A while it holds the in-flight unscoped approvals RPC.
    hub.set_checked(&a.public_id, false).expect("uncheck a");
    gate.release();
    let rows = reader
        .await
        .expect("join")
        .expect("unscoped approvals must skip the Agent whose publishability changed mid-read");
    assert!(
        rows.iter()
            .any(|row| row.session == session_b && row.instance == b.public_id),
        "healthy B's pending approval must survive A's fence failure: session_b={session_b} rows={rows:?}"
    );
    assert!(
        rows.iter().all(|row| row.instance == b.public_id),
        "only B's rows belong in this inbox: b={} rows={rows:?}",
        b.public_id
    );
    assert!(!rows.is_empty());

    let scoped = hub.approvals(&phone, Some(&session_a)).await;
    assert!(
        matches!(scoped, Err(whalerein_hub::HubError::ScopeDenied)),
        "a scoped read of the unchecked Agent keeps its typed fatal denial: {scoped:?}"
    );
}

// A partial inventory crawl marks the unobserved tail stale while those rows
// remain active and device-visible (the session list and alert monitor treat
// online-or-stale as live). Pending approvals materialized from the adapter's
// inventory must not disappear for those stale sessions during the up-to-300 s
// window before the next complete crawl; scoped reads must work too. Once a
// complete crawl removes the session from membership, the denial returns.
#[tokio::test]
async fn ac26_pending_approvals_for_stale_sessions_stay_listed_until_removed() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-s1", "S1", true, true, None))
    .with_session(session("native-s2", "S2", true, true, None))
    .with_approval(approval_fixture("approval-s2", "native-s2", "guard-s2"))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let phone = device(PHONE);
    let sessions = fixture
        .hub
        .sessions(&phone, &instance.public_id)
        .expect("sessions");
    let s2 = sessions
        .sessions
        .iter()
        .find(|row| row.title == "S2")
        .expect("S2 listed")
        .session_id
        .clone();

    // Partial crawl observes only S1; S2 remains active but marked stale.
    fixture
        .adapter
        .set_inventory_mode("reg-a", InventoryMode::Partial);
    fixture
        .adapter
        .set_inventory("reg-a", vec![session("native-s1", "S1", true, true, None)]);
    let apply = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("partial refresh");
    assert!(!apply.replaced_membership);
    assert_eq!(apply.reason, "partial");
    let listed = fixture
        .hub
        .sessions(&phone, &instance.public_id)
        .expect("sessions after partial");
    let row_s2 = listed
        .sessions
        .iter()
        .find(|row| row.title == "S2")
        .expect("S2 remains in the visible session list");
    assert!(row_s2.stale, "S2 is the unobserved partial-crawl tail");

    let rows = fixture
        .hub
        .approvals(&phone, None)
        .await
        .expect("stale-tail pending approval must stay in the unscoped inbox");
    assert!(
        rows.iter()
            .any(|row| row.session == s2 && row.instance == instance.public_id),
        "stale S2's pending approval must be listed: s2={s2} rows={rows:?}"
    );
    assert_eq!(rows.len(), 1);
    let scoped = fixture
        .hub
        .approvals(&phone, Some(&s2))
        .await
        .expect("a stale session's scoped pending approvals must be readable");
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].session, s2);
    assert_eq!(scoped[0].instance, instance.public_id);

    // A complete crawl without S2 removes its membership. Denial stays for
    // genuinely removed (or unauthorized) sessions.
    fixture
        .adapter
        .set_inventory_mode("reg-a", InventoryMode::Complete);
    fixture
        .adapter
        .set_inventory("reg-a", vec![session("native-s1", "S1", true, true, None)]);
    fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("complete refresh");
    let rows = fixture
        .hub
        .approvals(&phone, None)
        .await
        .expect("unscoped after removal");
    assert!(
        rows.iter().all(|row| row.session != s2),
        "a removed S2 must not be listed: {rows:?}"
    );
    let scoped = fixture.hub.approvals(&phone, Some(&s2)).await;
    assert!(
        matches!(scoped, Err(whalerein_hub::HubError::ScopeDenied)),
        "a removed session's scoped approval read stays denied: {scoped:?}"
    );
}
