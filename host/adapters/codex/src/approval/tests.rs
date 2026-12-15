use super::*;
use crate::protocol::JsonId;
use crate::types::NativeTurnId;

fn approval(native_id: &str, version: i64) -> ApprovalRequest {
    let mut request = ApprovalRequest {
        native_id: native_id.into(),
        session: NativeSessionId("s1".into()),
        turn: Some(NativeTurnId("t1".into())),
        tool_name: "commandExecution".into(),
        call_id: "item-1".into(),
        reason: "run".into(),
        version,
        expires_at_unix_ms: 1_000,
        native_guard: String::new(),
    };
    request.native_guard = approval_guard(&request);
    request
}

#[tokio::test]
async fn resolve_writes_once_and_rejects_duplicate_settlement() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    let action = registry
        .resolve(&request, Decision::Approve, 10)
        .await
        .unwrap();
    match action {
        ResolveAction::Write { result, .. } => {
            assert_eq!(result["decision"], "accept");
        }
    }
    registry.finish("a", true).await;
    let duplicate = registry
        .resolve(&request, Decision::Reject, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        duplicate,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn expired_request_is_rejected_without_writing() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    let expired = registry
        .resolve(&request, Decision::Approve, 2_000)
        .await
        .unwrap_err();
    assert!(matches!(
        expired,
        ExecutionOutcome::Rejected {
            code: RejectCode::Expired,
            ..
        }
    ));
}

#[tokio::test]
async fn tampered_guard_is_rejected() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    let mut tampered = request.clone();
    tampered.native_guard = "different".into();
    let result = registry
        .resolve(&tampered, Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        result,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));
}

#[tokio::test]
async fn stale_version_is_rejected() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    let mut stale = request.clone();
    stale.version = 0;
    let result = registry
        .resolve(&stale, Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        result,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
}

#[tokio::test]
async fn native_resolution_makes_the_request_unusable() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    registry.native_resolved(&JsonId::Number(1), None).await;
    let result = registry
        .resolve(&request, Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        result,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn lost_write_leaves_the_outcome_uncertain() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    let _ = registry
        .resolve(&request, Decision::Approve, 10)
        .await
        .unwrap();
    registry.finish("a", false).await;
    let retry = registry
        .resolve(&request, Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(retry, ExecutionOutcome::Unknown { .. }));
}

fn question(native_id: &str) -> QuestionRequest {
    let mut request = QuestionRequest {
        native_id: native_id.into(),
        session: NativeSessionId("s1".into()),
        turn: Some(NativeTurnId("t1".into())),
        prompt: "pick".into(),
        options: vec![crate::types::QuestionOption {
            id: "yes".into(),
            label: "Yes".into(),
        }],
        allows_free_text: true,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: 1_000,
        native_guard: String::new(),
    };
    request.native_guard = question_guard(&request);
    request
}

#[test]
fn answer_validation_rejects_unknown_option() {
    let answer = QuestionAnswer {
        selected: vec!["nope".into()],
        free_text: None,
    };
    assert!(validate_answer(&answer, &["yes".to_string()], true).is_err());
    let valid = QuestionAnswer {
        selected: vec!["yes".into()],
        free_text: None,
    };
    assert!(validate_answer(&valid, &["yes".to_string()], true).is_ok());
}

#[test]
fn free_text_is_only_allowed_when_declared() {
    let answer = QuestionAnswer {
        selected: vec![],
        free_text: Some("custom".into()),
    };
    assert!(validate_answer(&answer, &["yes".to_string()], false).is_err());
    assert!(validate_answer(&answer, &["yes".to_string()], true).is_ok());
}

#[tokio::test]
async fn question_answer_is_written_exactly_once() {
    let registry = QuestionRegistry::default();
    let request = question("codex:question:s1:t1:item-1:7:q1");
    registry
        .insert(
            request.clone(),
            JsonId::Number(7),
            vec!["yes".into()],
            "q1".into(),
        )
        .await;
    let action = registry
        .answer(
            &request,
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap();
    match action {
        QuestionResolveAction::Write { result, .. } => {
            assert_eq!(result["answers"]["q1"]["answers"][0], "yes");
        }
        other => panic!("expected Write, got {other:?}"),
    }
    registry.finish(&request.native_id, true).await;
    let second = registry
        .answer(
            &request,
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        second,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[test]
fn native_references_and_guards_bind_every_identity_field() {
    let with_extra = newcomer_approval_id(
        "commandExecution",
        "s",
        "t",
        "i",
        &JsonId::Number(1),
        Some("approval"),
    );
    let without_extra =
        newcomer_approval_id("commandExecution", "s", "t", "i", &JsonId::Number(1), None);
    assert!(with_extra.ends_with(":approval"));
    assert!(!without_extra.ends_with(":approval"));
    assert_eq!(
        newcomer_question_id("s", "t", "i", &JsonId::Text("q".into()), "question"),
        "codex:question:s:t:i:q:question"
    );

    let base = approval("a", 1);
    let mut changed = base.clone();
    changed.call_id = "other".into();
    assert_ne!(approval_guard(&base), approval_guard(&changed));
    let mut changed = base.clone();
    changed.expires_at_unix_ms += 1;
    assert_ne!(approval_guard(&base), approval_guard(&changed));
    let mut no_turn = base.clone();
    no_turn.turn = None;
    assert_ne!(approval_guard(&base), approval_guard(&no_turn));

    let question = question("q");
    let mut changed = question.clone();
    changed.prompt = "different".into();
    assert_ne!(question_guard(&question), question_guard(&changed));
}

#[tokio::test]
async fn approval_snapshot_filters_sessions_and_sorts_by_native_id() {
    let registry = ApprovalRegistry::default();
    let mut second = approval("b", 1);
    second.session = NativeSessionId("s2".into());
    registry.insert(approval("a", 1), JsonId::Number(1)).await;
    registry.insert(second, JsonId::Number(2)).await;
    let all = registry.snapshot(None).await;
    assert_eq!(
        all.iter()
            .map(|entry| entry.native_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    let scoped = registry.snapshot(Some(&NativeSessionId("s1".into()))).await;
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].native_id, "a");
    assert!(registry
        .snapshot(Some(&NativeSessionId("absent".into())))
        .await
        .is_empty());
}

#[tokio::test]
async fn recycled_approval_ids_retire_the_previous_request() {
    let registry = ApprovalRegistry::default();
    let first = approval("a", 1);
    registry.insert(first.clone(), JsonId::Number(1)).await;
    let mut second = first.clone();
    second.version = 2;
    second.native_guard = approval_guard(&second);
    registry.insert(second.clone(), JsonId::Number(2)).await;
    assert_eq!(registry.snapshot(None).await.len(), 1);
    let stale = registry
        .resolve(&first, Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        stale,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
    // A recycled native id is a permanent tombstone on this registry.
    assert!(matches!(
        registry.resolve(&second, Decision::Approve, 10).await,
        Err(ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        })
    ));
    let mut fresh = second.clone();
    fresh.native_id = "fresh".into();
    fresh.native_guard = approval_guard(&fresh);
    registry.insert(fresh.clone(), JsonId::Number(3)).await;
    assert!(matches!(
        registry.resolve(&fresh, Decision::Approve, 10).await,
        Ok(ResolveAction::Write { .. })
    ));
}

#[tokio::test]
async fn an_in_flight_approval_resolution_conflicts_with_a_second_attempt() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    assert!(registry
        .resolve(&request, Decision::Approve, 10)
        .await
        .is_ok());
    let conflict = registry
        .resolve(&request, Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        conflict,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn unknown_and_retired_approvals_are_stale_targets() {
    let registry = ApprovalRegistry::default();
    let unknown = registry
        .resolve(&approval("absent", 1), Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        unknown,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
    registry.insert(approval("a", 1), JsonId::Number(1)).await;
    registry.retire_all().await;
    assert!(registry.snapshot(None).await.is_empty());
    let retired = registry
        .resolve(&approval("a", 1), Decision::Approve, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        retired,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
}

#[tokio::test]
async fn reject_decisions_are_written_as_decline() {
    let registry = ApprovalRegistry::default();
    let request = approval("a", 1);
    registry.insert(request.clone(), JsonId::Number(1)).await;
    match registry
        .resolve(&request, Decision::Reject, 10)
        .await
        .unwrap()
    {
        ResolveAction::Write {
            result, receipt, ..
        } => {
            assert_eq!(result["decision"], "decline");
            assert_eq!(receipt, "approval:a");
        }
    }
}

#[tokio::test]
async fn native_resolution_honors_the_thread_filter() {
    let registry = ApprovalRegistry::default();
    registry.insert(approval("a", 1), JsonId::Number(1)).await;
    assert!(registry
        .native_resolved(&JsonId::Number(1), Some("other"))
        .await
        .is_empty());
    assert_eq!(registry.snapshot(None).await.len(), 1);
    assert_eq!(
        registry
            .native_resolved(&JsonId::Number(1), Some("s1"))
            .await,
        vec!["a".to_string()]
    );
    assert!(registry
        .native_resolved(&JsonId::Number(1), Some("s1"))
        .await
        .is_empty());
    assert!(registry.snapshot(None).await.is_empty());
}

#[test]
fn rejected_helper_builds_a_typed_outcome() {
    match rejected(RejectCode::Busy, "later") {
        ExecutionOutcome::Rejected { code, detail } => {
            assert_eq!(code, RejectCode::Busy);
            assert_eq!(detail, "later");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn question_snapshot_filters_and_sorts() {
    let registry = QuestionRegistry::default();
    let mut other = question("b");
    other.session = NativeSessionId("s2".into());
    registry
        .insert(question("a"), JsonId::Number(1), vec![], "q".into())
        .await;
    registry
        .insert(other, JsonId::Number(2), vec![], "q".into())
        .await;
    let all = registry.snapshot(None).await;
    assert_eq!(
        all.iter()
            .map(|entry| entry.native_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(
        registry
            .snapshot(Some(&NativeSessionId("s2".into())))
            .await
            .len(),
        1
    );
    assert!(registry
        .snapshot(Some(&NativeSessionId("absent".into())))
        .await
        .is_empty());
}

#[tokio::test]
async fn recycled_question_ids_and_retirement_are_enforced() {
    let registry = QuestionRegistry::default();
    let first = question("a");
    registry
        .insert(first.clone(), JsonId::Number(1), vec![], "q".into())
        .await;
    registry
        .insert(first.clone(), JsonId::Number(2), vec![], "q".into())
        .await;
    assert_eq!(registry.snapshot(None).await.len(), 1);
    let stale = registry
        .answer(
            &first,
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
    registry.retire_all().await;
    assert!(registry.snapshot(None).await.is_empty());
}

#[tokio::test]
async fn recycled_question_batch_is_rejected_and_not_answerable() {
    let registry = QuestionRegistry::default();
    let session = NativeSessionId("s1".into());
    let batch_id = "codex:question-batch:s1:t1:i1:99".to_string();
    let item = batch_entry("codex:question:s1:t1:i1:99:q1", "q1", "yes");
    registry
        .insert_batch(
            batch_id.clone(),
            JsonId::Number(99),
            session.clone(),
            1,
            1_000,
            vec![item.clone()],
        )
        .await;
    // Second insert with the same batch_id while open recycles the native id.
    registry
        .insert_batch(
            batch_id.clone(),
            JsonId::Number(100),
            session.clone(),
            1,
            1_000,
            vec![item],
        )
        .await;
    let batch = registry
        .batches_snapshot(&session, "ep", 10)
        .await
        .batches
        .pop()
        .expect("recycled batch present in snapshot");
    assert!(
        !batch.answerable,
        "recycled question batch must not be advertised as answerable"
    );
    let answer_err = registry
        .answer_batch(
            &batch,
            &[whalerein_hub::question::BatchAnswerItem {
                id: "q1".into(),
                selected: vec!["yes".into()],
                custom: None,
            }],
            10,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            answer_err,
            ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                ..
            }
        ),
        "answer_batch must reject recycled batch as StaleTarget, got {answer_err:?}"
    );
    let cancel_err = registry.cancel_batch(&batch, 10).await.unwrap_err();
    assert!(
        matches!(
            cancel_err,
            ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                ..
            }
        ),
        "cancel_batch must reject recycled batch as StaleTarget, got {cancel_err:?}"
    );
}

#[tokio::test]
async fn question_resolution_states_are_distinguished() {
    let registry = QuestionRegistry::default();
    let unknown = registry
        .answer(
            &question("absent"),
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        unknown,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));

    let settling = question("settling");
    registry
        .insert(
            settling.clone(),
            JsonId::Number(3),
            vec!["yes".into()],
            "q".into(),
        )
        .await;
    let answer = QuestionAnswer {
        selected: vec!["yes".into()],
        free_text: None,
    };
    assert!(registry.answer(&settling, &answer, 10).await.is_ok());
    let conflict = registry.answer(&settling, &answer, 10).await.unwrap_err();
    assert!(matches!(
        conflict,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
    registry.finish(&settling.native_id, false).await;
    let uncertain = registry.answer(&settling, &answer, 10).await.unwrap_err();
    assert!(matches!(uncertain, ExecutionOutcome::Unknown { .. }));

    let resolved = question("resolved");
    registry
        .insert(
            resolved.clone(),
            JsonId::Number(4),
            vec!["yes".into()],
            "q".into(),
        )
        .await;
    assert!(registry.answer(&resolved, &answer, 10).await.is_ok());
    registry.finish(&resolved.native_id, true).await;
    let conflict = registry.answer(&resolved, &answer, 10).await.unwrap_err();
    assert!(matches!(
        conflict,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn question_guards_versions_and_expiry_are_checked() {
    let registry = QuestionRegistry::default();
    let request = question("a");
    registry
        .insert(
            request.clone(),
            JsonId::Number(1),
            vec!["yes".into()],
            "q".into(),
        )
        .await;
    let answer = QuestionAnswer {
        selected: vec!["yes".into()],
        free_text: None,
    };
    let mut tampered = request.clone();
    tampered.native_guard = "different".into();
    let invalid = registry.answer(&tampered, &answer, 10).await.unwrap_err();
    assert!(matches!(
        invalid,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));

    let mut stale = request.clone();
    stale.version = 0;
    let stale = registry.answer(&stale, &answer, 10).await.unwrap_err();
    assert!(matches!(
        stale,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));

    let expired = registry.answer(&request, &answer, 2_000).await.unwrap_err();
    assert!(matches!(
        expired,
        ExecutionOutcome::Rejected {
            code: RejectCode::Expired,
            ..
        }
    ));
    assert!(registry.snapshot(None).await.is_empty());
}

#[tokio::test]
async fn question_answers_validate_options_and_free_text() {
    let registry = QuestionRegistry::default();
    let request = question("a");
    registry
        .insert(
            request.clone(),
            JsonId::Number(1),
            vec!["yes".into()],
            "q".into(),
        )
        .await;
    let invalid = registry
        .answer(
            &request,
            &QuestionAnswer {
                selected: vec!["nope".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        invalid,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));
    // The request is still pending after an invalid answer.
    match registry
        .answer(
            &request,
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: Some("more detail".into()),
            },
            10,
        )
        .await
        .unwrap()
    {
        QuestionResolveAction::Write { result, .. } => {
            assert_eq!(result["answers"]["q"]["answers"][0], "yes");
            assert_eq!(result["answers"]["q"]["answers"][1], "more detail");
        }
        other => panic!("expected Write, got {other:?}"),
    }
}

#[test]
fn empty_answers_are_invalid() {
    let answer = QuestionAnswer {
        selected: vec![],
        free_text: None,
    };
    assert!(validate_answer(&answer, &[], false).is_err());
    assert!(validate_answer(&answer, &[], true).is_err());
}

fn batch_entry(native_id: &str, key: &str, option: &str) -> QuestionBatchEntry {
    let mut req = question(native_id);
    req.options = vec![crate::types::QuestionOption {
        id: option.into(),
        label: option.into(),
    }];
    req.native_guard = question_guard(&req);
    QuestionBatchEntry {
        request: req,
        option_ids: vec![option.into()],
        question_key: key.into(),
        header: String::new(),
        question_text: format!("Question {key}?"),
        option_descriptions: vec![(option.into(), None)],
    }
}

#[tokio::test]
async fn multi_question_batch_defers_write_until_every_question_is_answered() {
    let registry = QuestionRegistry::default();
    let first = batch_entry("codex:question:s1:t1:i1:9:q1", "q1", "yes");
    let second = batch_entry("codex:question:s1:t1:i1:9:q2", "q2", "prod");
    let q1 = first.request.clone();
    let q2 = second.request.clone();
    registry
        .insert_batch(
            "codex:question-batch:s1:t1:i1:9".into(),
            JsonId::Number(9),
            NativeSessionId("s1".into()),
            1,
            1_000,
            vec![first, second],
        )
        .await;

    let first_action = registry
        .answer(
            &q1,
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap();
    assert!(matches!(
        first_action,
        QuestionResolveAction::Deferred { ref receipt } if receipt == &format!("question:{}", q1.native_id)
    ));
    assert_eq!(registry.snapshot(None).await.len(), 1);
    assert_eq!(registry.snapshot(None).await[0].native_id, q2.native_id);

    let dup = registry
        .answer(
            &q1,
            &QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        dup,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));

    let second_action = registry
        .answer(
            &q2,
            &QuestionAnswer {
                selected: vec!["prod".into()],
                free_text: Some("extra".into()),
            },
            10,
        )
        .await
        .unwrap();
    match second_action {
        QuestionResolveAction::Write {
            json_id,
            result,
            batch_id,
            ..
        } => {
            assert_eq!(json_id, JsonId::Number(9));
            assert_eq!(result["answers"]["q1"]["answers"], json!(["yes"]));
            assert_eq!(result["answers"]["q2"]["answers"], json!(["prod", "extra"]));
            registry.finish_batch(&batch_id, true).await;
        }
        other => panic!("expected combined Write, got {other:?}"),
    }

    assert!(registry.snapshot(None).await.is_empty());
    let after = registry
        .answer(
            &q2,
            &QuestionAnswer {
                selected: vec!["prod".into()],
                free_text: None,
            },
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        after,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn multi_question_batch_expiry_and_native_resolution_clear_buffered_answers() {
    let registry = QuestionRegistry::default();
    let first = batch_entry("codex:question:s1:t1:i1:10:q1", "q1", "yes");
    let second = batch_entry("codex:question:s1:t1:i1:10:q2", "q2", "no");
    let q1 = first.request.clone();
    let q2 = second.request.clone();
    registry
        .insert_batch(
            "codex:question-batch:s1:t1:i1:10".into(),
            JsonId::Number(10),
            NativeSessionId("s1".into()),
            1,
            1_000,
            vec![first, second],
        )
        .await;

    assert!(matches!(
        registry
            .answer(
                &q1,
                &QuestionAnswer {
                    selected: vec!["yes".into()],
                    free_text: None,
                },
                10,
            )
            .await
            .unwrap(),
        QuestionResolveAction::Deferred { .. }
    ));
    let expired = registry
        .answer(
            &q2,
            &QuestionAnswer {
                selected: vec!["no".into()],
                free_text: None,
            },
            2_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        expired,
        ExecutionOutcome::Rejected {
            code: RejectCode::Expired,
            ..
        }
    ));
    assert!(registry.snapshot(None).await.is_empty());
    assert!(registry
        .batches_snapshot(&NativeSessionId("s1".into()), "ep", 2_000)
        .await
        .batches
        .is_empty());

    // Native resolution also clears partially buffered batches.
    let first = batch_entry("codex:question:s1:t1:i2:11:q1", "q1", "yes");
    let second = batch_entry("codex:question:s1:t1:i2:11:q2", "q2", "no");
    let q1 = first.request.clone();
    let q2 = second.request.clone();
    registry
        .insert_batch(
            "codex:question-batch:s1:t1:i2:11".into(),
            JsonId::Number(11),
            NativeSessionId("s1".into()),
            2,
            1_000,
            vec![first, second],
        )
        .await;
    assert!(matches!(
        registry
            .answer(
                &q1,
                &QuestionAnswer {
                    selected: vec!["yes".into()],
                    free_text: None,
                },
                10,
            )
            .await
            .unwrap(),
        QuestionResolveAction::Deferred { .. }
    ));
    let resolved = registry
        .native_resolved(&JsonId::Number(11), Some("s1"))
        .await;
    assert_eq!(resolved, vec![q1.native_id.clone(), q2.native_id.clone()]);
    assert!(registry.snapshot(None).await.is_empty());
    assert!(matches!(
        registry
            .answer(
                &q2,
                &QuestionAnswer {
                    selected: vec!["no".into()],
                    free_text: None,
                },
                10,
            )
            .await
            .unwrap_err(),
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn multi_question_batch_answer_and_cancel_validate_and_settle_once() {
    let registry = QuestionRegistry::default();
    let session = NativeSessionId("s1".into());
    let first = batch_entry("codex:question:s1:t1:i1:12:q1", "q1", "yes");
    let second = batch_entry("codex:question:s1:t1:i1:12:q2", "q2", "no");
    registry
        .insert_batch(
            "codex:question-batch:s1:t1:i1:12".into(),
            JsonId::Number(12),
            session.clone(),
            1,
            1_000,
            vec![first, second],
        )
        .await;
    let inventory = registry.batches_snapshot(&session, "ep", 10).await;
    assert_eq!(inventory.batches.len(), 1);
    let batch = inventory.batches[0].clone();
    assert_eq!(batch.questions.len(), 2);

    // Missing answer is rejected without consuming the batch.
    let incomplete = registry
        .answer_batch(
            &batch,
            &[whalerein_hub::question::BatchAnswerItem {
                id: "q1".into(),
                selected: vec!["yes".into()],
                custom: None,
            }],
            10,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        incomplete,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));

    // Full batch answer produces one combined Write.
    let action = registry
        .answer_batch(
            &batch,
            &[
                whalerein_hub::question::BatchAnswerItem {
                    id: "q1".into(),
                    selected: vec!["yes".into()],
                    custom: None,
                },
                whalerein_hub::question::BatchAnswerItem {
                    id: "q2".into(),
                    selected: vec!["no".into()],
                    custom: None,
                },
            ],
            10,
        )
        .await
        .unwrap();
    match action {
        QuestionResolveAction::Write {
            json_id,
            result,
            batch_id,
            ..
        } => {
            assert_eq!(json_id, JsonId::Number(12));
            assert_eq!(result["answers"]["q1"]["answers"], json!(["yes"]));
            assert_eq!(result["answers"]["q2"]["answers"], json!(["no"]));
            registry.finish_batch(&batch_id, true).await;
        }
        other => panic!("expected Write, got {other:?}"),
    }

    // Cancelling a partially-answered batch settles it cleanly.
    let first = batch_entry("codex:question:s1:t1:i2:13:q1", "q1", "yes");
    let second = batch_entry("codex:question:s1:t1:i2:13:q2", "q2", "no");
    let q1 = first.request.clone();
    registry
        .insert_batch(
            "codex:question-batch:s1:t1:i2:13".into(),
            JsonId::Number(13),
            session.clone(),
            2,
            1_000,
            vec![first, second],
        )
        .await;
    let batch = registry
        .batches_snapshot(&session, "ep", 10)
        .await
        .batches
        .pop()
        .unwrap();
    assert!(matches!(
        registry
            .answer(
                &q1,
                &QuestionAnswer {
                    selected: vec!["yes".into()],
                    free_text: None,
                },
                10,
            )
            .await
            .unwrap(),
        QuestionResolveAction::Deferred { .. }
    ));
    let cancel = registry.cancel_batch(&batch, 10).await.unwrap();
    match cancel {
        QuestionCancelAction::WriteError {
            json_id,
            batch_id,
            member_ids,
            ..
        } => {
            assert_eq!(json_id, JsonId::Number(13));
            assert_eq!(member_ids.len(), 2);
            registry.finish_batch(&batch_id, true).await;
        }
    }
    assert!(matches!(
        registry.cancel_batch(&batch, 10).await.unwrap_err(),
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}
