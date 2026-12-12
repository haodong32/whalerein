//! Native approval and interactive-question guards.
//!
//! Each public-facing request keeps an adapter-private native guard. Resolution
//! re-checks the exact request, session, turn, version and expiry before writing
//! the native response. Duplicate native JSON-RPC ids in different sessions
//! produce different native references, so one request can never settle another.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::identity::sha256_hex;
use crate::protocol::JsonId;
use crate::types::{
    ApprovalRequest, Decision, ExecutionOutcome, NativeSessionId, QuestionAnswer, QuestionRequest,
    RejectCode,
};

const APPROVAL_GUARD_DOMAIN: &str = "whalerein/codex/approval-guard/v1";
const QUESTION_GUARD_DOMAIN: &str = "whalerein/codex/question-guard/v1";

pub(crate) fn newcomer_approval_id(
    method: &str,
    session: &str,
    turn: &str,
    item: &str,
    json_id: &JsonId,
    extra: Option<&str>,
) -> String {
    let mut id = format!("codex:{method}:{session}:{turn}:{item}:{json_id}");
    if let Some(extra) = extra {
        id.push(':');
        id.push_str(extra);
    }
    id
}

pub(crate) fn newcomer_question_id(
    session: &str,
    turn: &str,
    item: &str,
    json_id: &JsonId,
    question: &str,
) -> String {
    format!("codex:question:{session}:{turn}:{item}:{json_id}:{question}")
}

/// Deterministic private guard. The Host never forwards this value.
pub(crate) fn approval_guard(request: &ApprovalRequest) -> String {
    sha256_hex(&[
        APPROVAL_GUARD_DOMAIN,
        &request.native_id,
        request.session.0.as_str(),
        request
            .turn
            .as_ref()
            .map(|turn| turn.0.as_str())
            .unwrap_or(""),
        request.call_id.as_str(),
        &request.version.to_string(),
        &request.expires_at_unix_ms.to_string(),
    ])
}

pub(crate) fn question_guard(request: &QuestionRequest) -> String {
    sha256_hex(&[
        QUESTION_GUARD_DOMAIN,
        &request.native_id,
        request.session.0.as_str(),
        request
            .turn
            .as_ref()
            .map(|turn| turn.0.as_str())
            .unwrap_or(""),
        &request.version.to_string(),
        &request.expires_at_unix_ms.to_string(),
        &request.prompt,
    ])
}

struct PendingApproval {
    request: ApprovalRequest,
    json_id: JsonId,
}

#[derive(Default)]
struct ApprovalState {
    pending: HashMap<String, PendingApproval>,
    settling: HashSet<String>,
    resolved: HashSet<String>,
    retired: HashSet<String>,
    uncertain: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct ApprovalRegistry {
    state: Mutex<ApprovalState>,
}

#[derive(Debug)]
pub(crate) enum ResolveAction {
    /// The caller must write this native response. `finish` records the result.
    Write {
        json_id: JsonId,
        result: Value,
        receipt: String,
    },
}

impl ApprovalRegistry {
    pub(crate) async fn insert(&self, request: ApprovalRequest, json_id: JsonId) {
        let mut state = self.state.lock().await;
        let id = request.native_id.clone();
        // A recycled request ID must never allow an old review to approve
        // the replacement request.
        if state.pending.remove(&id).is_some() {
            state.retired.insert(id.clone());
        }
        state.settling.remove(&id);
        state.resolved.remove(&id);
        state.uncertain.remove(&id);
        state
            .pending
            .insert(id, PendingApproval { request, json_id });
    }

    pub(crate) async fn snapshot(&self, session: Option<&NativeSessionId>) -> Vec<ApprovalRequest> {
        let state = self.state.lock().await;
        let mut requests: Vec<ApprovalRequest> = state
            .pending
            .values()
            .filter(|entry| match session {
                Some(session) => &entry.request.session == session,
                None => true,
            })
            .map(|entry| entry.request.clone())
            .collect();
        requests.sort_by(|left, right| left.native_id.cmp(&right.native_id));
        requests
    }

    /// Mark a request resolved through native evidence
    /// (`serverRequest/resolved`). Any pending copy becomes unusable.
    /// Returns the matched `native_id`s in deterministic order.
    pub(crate) async fn native_resolved(
        &self,
        json_id: &JsonId,
        thread: Option<&str>,
    ) -> Vec<String> {
        let mut state = self.state.lock().await;
        let mut matches: Vec<String> = state
            .pending
            .iter()
            .filter(|(_, entry)| {
                &entry.json_id == json_id
                    && thread
                        .map(|thread| entry.request.session.0 == thread)
                        .unwrap_or(true)
            })
            .map(|(id, _)| id.clone())
            .collect();
        matches.sort();
        for id in &matches {
            state.pending.remove(id);
            state.settling.remove(id);
            state.resolved.insert(id.clone());
        }
        matches
    }

    pub(crate) async fn resolve(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
        now_unix_ms: i64,
    ) -> Result<ResolveAction, ExecutionOutcome> {
        let mut state = self.state.lock().await;
        let id = &request.native_id;

        if state.retired.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "native approval was retired by a recycled request id".into(),
            });
        }
        if state.settling.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Conflict,
                detail: "another resolution is in flight for this approval".into(),
            });
        }
        if state.uncertain.contains(id) {
            return Err(ExecutionOutcome::Unknown {
                detail: "the earlier response was lost; the outcome is not proved".into(),
            });
        }
        if state.resolved.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Conflict,
                detail: "the approval was already resolved".into(),
            });
        }
        let Some(entry) = state.pending.get(id) else {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "unknown approval reference".into(),
            });
        };
        if entry.request.native_guard != request.native_guard
            || entry.request.native_guard != approval_guard(&entry.request)
            || entry.request.session != request.session
            || entry.request.turn != request.turn
            || entry.request.call_id != request.call_id
        {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail: "native guard does not match the stored request".into(),
            });
        }
        if entry.request.version != request.version {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "stale approval version".into(),
            });
        }
        if now_unix_ms >= entry.request.expires_at_unix_ms {
            state.pending.remove(id);
            state.retired.insert(id.clone());
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Expired,
                detail: "approval expired before resolution".into(),
            });
        }
        let json_id = entry.json_id.clone();
        let decision_wire = match decision {
            Decision::Approve => "accept",
            Decision::Reject => "decline",
        };
        state.pending.remove(id);
        state.settling.insert(id.clone());
        Ok(ResolveAction::Write {
            json_id,
            result: json!({ "decision": decision_wire }),
            receipt: format!("approval:{id}"),
        })
    }

    pub(crate) async fn finish(&self, native_id: &str, written: bool) {
        let mut state = self.state.lock().await;
        state.settling.remove(native_id);
        if written {
            state.resolved.insert(native_id.to_string());
        } else {
            state.uncertain.insert(native_id.to_string());
        }
    }

    /// Drop everything when the transport dies: nothing may be replayed onto a
    /// replacement connection.
    pub(crate) async fn retire_all(&self) {
        let mut state = self.state.lock().await;
        let ids: Vec<String> = state.pending.keys().cloned().collect();
        for id in ids {
            state.pending.remove(&id);
            state.retired.insert(id);
        }
        state.settling.clear();
    }
}

struct PendingQuestion {
    request: QuestionRequest,
    json_id: JsonId,
    option_ids: Vec<String>,
    question_key: String,
}

#[derive(Default)]
struct QuestionState {
    pending: HashMap<String, PendingQuestion>,
    settling: HashSet<String>,
    resolved: HashSet<String>,
    retired: HashSet<String>,
    uncertain: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct QuestionRegistry {
    state: Mutex<QuestionState>,
}

impl QuestionRegistry {
    pub(crate) async fn insert(
        &self,
        request: QuestionRequest,
        json_id: JsonId,
        option_ids: Vec<String>,
        question_key: String,
    ) {
        let mut state = self.state.lock().await;
        let id = request.native_id.clone();
        if state.pending.remove(&id).is_some() {
            state.retired.insert(id.clone());
        }
        state.settling.remove(&id);
        state.resolved.remove(&id);
        state.uncertain.remove(&id);
        state.pending.insert(
            id,
            PendingQuestion {
                request,
                json_id,
                option_ids,
                question_key,
            },
        );
    }

    pub(crate) async fn snapshot(&self, session: Option<&NativeSessionId>) -> Vec<QuestionRequest> {
        let state = self.state.lock().await;
        let mut requests: Vec<QuestionRequest> = state
            .pending
            .values()
            .filter(|entry| match session {
                Some(session) => &entry.request.session == session,
                None => true,
            })
            .map(|entry| entry.request.clone())
            .collect();
        requests.sort_by(|left, right| left.native_id.cmp(&right.native_id));
        requests
    }

    /// Returns the matched `native_id`s in deterministic order when pending
    /// questions matched the native resolution notification.
    pub(crate) async fn native_resolved(
        &self,
        json_id: &JsonId,
        thread: Option<&str>,
    ) -> Vec<String> {
        let mut state = self.state.lock().await;
        let mut matches: Vec<String> = state
            .pending
            .iter()
            .filter(|(_, entry)| {
                &entry.json_id == json_id
                    && thread
                        .map(|thread| entry.request.session.0 == thread)
                        .unwrap_or(true)
            })
            .map(|(id, _)| id.clone())
            .collect();
        matches.sort();
        for id in &matches {
            state.pending.remove(id);
            state.settling.remove(id);
            state.resolved.insert(id.clone());
        }
        matches
    }

    pub(crate) async fn answer(
        &self,
        request: &QuestionRequest,
        answer: &QuestionAnswer,
        now_unix_ms: i64,
    ) -> Result<ResolveAction, ExecutionOutcome> {
        let mut state = self.state.lock().await;
        let id = &request.native_id;
        if state.retired.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "native question was retired by a recycled request id".into(),
            });
        }
        if state.settling.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Conflict,
                detail: "another answer is in flight for this question".into(),
            });
        }
        if state.uncertain.contains(id) {
            return Err(ExecutionOutcome::Unknown {
                detail: "the earlier answer acknowledgement was lost".into(),
            });
        }
        if state.resolved.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Conflict,
                detail: "the question was already answered".into(),
            });
        }
        let Some(entry) = state.pending.get(id) else {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "unknown question reference".into(),
            });
        };
        if entry.request.native_guard != request.native_guard
            || entry.request.native_guard != question_guard(&entry.request)
            || entry.request.session != request.session
            || entry.request.turn != request.turn
        {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail: "native guard does not match the stored question".into(),
            });
        }
        if entry.request.version != request.version {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "stale question version".into(),
            });
        }
        if now_unix_ms >= entry.request.expires_at_unix_ms {
            state.pending.remove(id);
            state.retired.insert(id.clone());
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Expired,
                detail: "question expired before answer".into(),
            });
        }
        let option_ids = entry.option_ids.clone();
        if let Err(detail) = validate_answer(answer, &option_ids, entry.request.allows_free_text) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail,
            });
        }
        let mut values = answer.selected.clone();
        if let Some(text) = &answer.free_text {
            values.push(text.clone());
        }
        let json_id = entry.json_id.clone();
        let question_key = entry.question_key.clone();
        state.pending.remove(id);
        state.settling.insert(id.clone());
        Ok(ResolveAction::Write {
            json_id,
            result: json!({
                "answers": {
                    question_key: { "answers": values }
                }
            }),
            receipt: format!("question:{id}"),
        })
    }

    pub(crate) async fn finish(&self, native_id: &str, written: bool) {
        let mut state = self.state.lock().await;
        state.settling.remove(native_id);
        if written {
            state.resolved.insert(native_id.to_string());
        } else {
            state.uncertain.insert(native_id.to_string());
        }
    }

    pub(crate) async fn retire_all(&self) {
        let mut state = self.state.lock().await;
        let ids: Vec<String> = state.pending.keys().cloned().collect();
        for id in ids {
            state.pending.remove(&id);
            state.retired.insert(id);
        }
        state.settling.clear();
    }
}

pub(crate) fn validate_answer(
    answer: &QuestionAnswer,
    option_ids: &[String],
    allows_free_text: bool,
) -> Result<(), String> {
    if answer.selected.is_empty() && answer.free_text.is_none() {
        return Err("an answer must select an option or provide free text".into());
    }
    if answer.free_text.is_some() && !allows_free_text {
        return Err("this question does not accept free text".into());
    }
    for selected in &answer.selected {
        if !option_ids.iter().any(|option| option == selected) {
            return Err(format!("unknown question option {selected}"));
        }
    }
    Ok(())
}

pub(crate) fn rejected(code: RejectCode, detail: impl Into<String>) -> ExecutionOutcome {
    ExecutionOutcome::Rejected {
        code,
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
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
            ResolveAction::Write { result, .. } => {
                assert_eq!(result["answers"]["q1"]["answers"][0], "yes");
            }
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
            ResolveAction::Write { result, .. } => {
                assert_eq!(result["answers"]["q"]["answers"][0], "yes");
                assert_eq!(result["answers"]["q"]["answers"][1], "more detail");
            }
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
}
