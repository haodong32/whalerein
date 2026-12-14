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
const QUESTION_BATCH_GUARD_DOMAIN: &str = "whalerein/codex/question-batch-guard/v1";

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

pub(crate) fn newcomer_question_batch_id(
    session: &str,
    turn: &str,
    item: &str,
    json_id: &JsonId,
) -> String {
    format!("codex:question-batch:{session}:{turn}:{item}:{json_id}")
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

#[derive(Clone, Debug)]
pub(crate) struct QuestionBatchEntry {
    pub request: QuestionRequest,
    pub option_ids: Vec<String>,
    pub question_key: String,
    pub header: String,
    pub question_text: String,
    pub option_descriptions: Vec<(String, Option<String>)>,
}

#[derive(Debug)]
pub(crate) enum QuestionResolveAction {
    /// Answer recorded for one question in a multi-question batch; waiting for
    /// the remaining questions before writing the single native JSON-RPC reply.
    Deferred { receipt: String },
    /// Every question in the batch has been answered; write the single native
    /// JSON-RPC response and then call `finish_batch`.
    Write {
        json_id: JsonId,
        result: Value,
        receipt: String,
        batch_id: String,
    },
}

#[derive(Debug)]
pub(crate) enum QuestionCancelAction {
    /// Cancel the open batch by writing a native JSON-RPC error response and
    /// then calling `finish_batch`.
    WriteError {
        json_id: JsonId,
        receipt: String,
        batch_id: String,
        member_ids: Vec<String>,
    },
}

struct PendingBatchItem {
    request: QuestionRequest,
    question_key: String,
    header: String,
    question: String,
    options: Vec<(String, Option<String>)>,
    option_ids: Vec<String>,
}

struct PendingBatch {
    batch_id: String,
    session: NativeSessionId,
    json_id: JsonId,
    version: u64,
    expires_at_unix_ms: i64,
    native_guard: String,
    items: Vec<PendingBatchItem>,
    answers: HashMap<String, Vec<String>>,
    answered_ids: HashSet<String>,
    /// True when this batch overwrote an already-open batch with the same id.
    recycled: bool,
}

impl PendingBatch {
    fn member_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|item| item.request.native_id.clone())
            .collect()
    }
}

enum BatchState {
    Open(Box<PendingBatch>),
    Settling,
    Resolved,
    Retired,
    Uncertain,
}

#[derive(Default)]
struct QuestionState {
    /// Single source of truth for every question batch (open or terminal).
    batches: HashMap<String, BatchState>,
    /// Index from individual question `native_id` to its owning `batch_id`.
    question_to_batch: HashMap<String, String>,
    revision: u64,
}

fn question_batch_guard(
    batch_id: &str,
    session: &NativeSessionId,
    version: u64,
    expires_at_unix_ms: i64,
    items: &[PendingBatchItem],
) -> String {
    let version = version.to_string();
    let expires = expires_at_unix_ms.to_string();
    let mut parts: Vec<&str> = Vec::with_capacity(5 + items.len() * 2);
    parts.push(QUESTION_BATCH_GUARD_DOMAIN);
    parts.push(batch_id);
    parts.push(session.0.as_str());
    parts.push(&version);
    parts.push(&expires);
    for item in items {
        parts.push(item.request.native_id.as_str());
        parts.push(item.question_key.as_str());
    }
    sha256_hex(&parts)
}

fn build_answers_payload(answers: &HashMap<String, Vec<String>>) -> Value {
    let mut map = serde_json::Map::with_capacity(answers.len());
    let mut keys: Vec<&String> = answers.keys().collect();
    keys.sort();
    for key in keys {
        map.insert(key.clone(), json!({ "answers": answers[key] }));
    }
    json!({ "answers": Value::Object(map) })
}

fn retire_batch(state: &mut QuestionState, batch_id: &str) {
    if matches!(state.batches.get(batch_id), Some(BatchState::Open(_))) {
        state
            .batches
            .insert(batch_id.to_string(), BatchState::Retired);
        state.revision += 1;
    }
}

fn terminal_batch_outcome(state: &BatchState, noun: &str) -> ExecutionOutcome {
    match state {
        BatchState::Retired => ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            detail: format!("native {noun} was retired"),
        },
        BatchState::Settling => ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            detail: format!("another operation is in flight for this {noun}"),
        },
        BatchState::Uncertain => ExecutionOutcome::Unknown {
            detail: format!("the earlier {noun} acknowledgement was lost"),
        },
        BatchState::Resolved => ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            detail: format!("the {noun} was already resolved"),
        },
        BatchState::Open(_) => unreachable!("open batch is not terminal"),
    }
}

#[derive(Default)]
pub(crate) struct QuestionRegistry {
    state: Mutex<QuestionState>,
}

impl QuestionRegistry {
    pub(crate) async fn insert_batch(
        &self,
        batch_id: String,
        json_id: JsonId,
        session: NativeSessionId,
        version: u64,
        expires_at_unix_ms: i64,
        entries: Vec<QuestionBatchEntry>,
    ) {
        let mut state = self.state.lock().await;
        let recycled = matches!(state.batches.get(&batch_id), Some(BatchState::Open(_)));
        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = entry.request.native_id.clone();
            if let Some(previous_batch) = state.question_to_batch.get(&id).cloned() {
                if previous_batch != batch_id {
                    retire_batch(&mut state, &previous_batch);
                }
            }
            state.question_to_batch.insert(id, batch_id.clone());
            items.push(PendingBatchItem {
                request: entry.request,
                question_key: entry.question_key,
                header: entry.header,
                question: entry.question_text,
                options: entry.option_descriptions,
                option_ids: entry.option_ids,
            });
        }
        let native_guard =
            question_batch_guard(&batch_id, &session, version, expires_at_unix_ms, &items);
        state.batches.insert(
            batch_id.clone(),
            BatchState::Open(Box::new(PendingBatch {
                batch_id,
                session,
                json_id,
                version,
                expires_at_unix_ms,
                native_guard,
                items,
                answers: HashMap::new(),
                answered_ids: HashSet::new(),
                recycled,
            })),
        );
        state.revision += 1;
    }

    #[cfg(test)]
    pub(crate) async fn insert(
        &self,
        request: QuestionRequest,
        json_id: JsonId,
        option_ids: Vec<String>,
        question_key: String,
    ) {
        let batch_id = request.native_id.clone();
        let session = request.session.clone();
        let version = request.version.max(0) as u64;
        let expires_at = request.expires_at_unix_ms;
        let option_descriptions = request
            .options
            .iter()
            .map(|option| (option.label.clone(), None))
            .collect();
        let question_text = request.prompt.clone();
        self.insert_batch(
            batch_id,
            json_id,
            session,
            version,
            expires_at,
            vec![QuestionBatchEntry {
                request,
                option_ids,
                question_key,
                header: String::new(),
                question_text,
                option_descriptions,
            }],
        )
        .await;
    }

    pub(crate) async fn snapshot(&self, session: Option<&NativeSessionId>) -> Vec<QuestionRequest> {
        let state = self.state.lock().await;
        let mut requests: Vec<QuestionRequest> = state
            .batches
            .values()
            .filter_map(|entry| match entry {
                BatchState::Open(batch) => Some(batch),
                _ => None,
            })
            .filter(|batch| session.is_none_or(|target| &batch.session == target))
            .flat_map(|batch| {
                batch
                    .items
                    .iter()
                    .filter(|item| !batch.answered_ids.contains(&item.request.native_id))
                    .map(|item| item.request.clone())
            })
            .collect();
        requests.sort_by(|left, right| left.native_id.cmp(&right.native_id));
        requests
    }

    pub(crate) async fn batches_snapshot(
        &self,
        session: &NativeSessionId,
        source_epoch: &str,
        now_unix_ms: i64,
    ) -> whalerein_hub::question::NativeQuestionInventory {
        let mut state = self.state.lock().await;
        let expired: Vec<String> = state
            .batches
            .iter()
            .filter_map(|(id, entry)| match entry {
                BatchState::Open(batch) if now_unix_ms >= batch.expires_at_unix_ms => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for batch_id in expired {
            retire_batch(&mut state, &batch_id);
        }
        let mut batches: Vec<whalerein_hub::question::NativeQuestionBatch> = state
            .batches
            .values()
            .filter_map(|entry| match entry {
                BatchState::Open(batch) if &batch.session == session => Some(batch),
                _ => None,
            })
            .map(|batch| whalerein_hub::question::NativeQuestionBatch {
                native_id: batch.batch_id.clone(),
                session: batch.session.clone(),
                source_epoch: source_epoch.to_string(),
                native_guard: batch.native_guard.clone(),
                version: batch.version,
                phase: whalerein_hub::question::NativeQuestionPhase::Open,
                answerable: !batch.recycled,
                questions: batch
                    .items
                    .iter()
                    .map(|item| whalerein_hub::question::NativeQuestionItem {
                        id: item.question_key.clone(),
                        question: item.question.clone(),
                        detail: None,
                        header: (!item.header.is_empty()).then(|| item.header.clone()),
                        options: item
                            .options
                            .iter()
                            .map(|(label, description)| {
                                whalerein_hub::question::NativeQuestionOption {
                                    label: label.clone(),
                                    description: description.clone(),
                                }
                            })
                            .collect(),
                        multi_select: false,
                        intent: None,
                    })
                    .collect(),
                deferred_content: None,
            })
            .collect();
        batches.sort_by(|left, right| left.native_id.cmp(&right.native_id));
        whalerein_hub::question::NativeQuestionInventory {
            stamp: whalerein_hub::question::QuestionInventoryStamp {
                observation_epoch: source_epoch.to_string(),
                revision: state.revision,
            },
            batches,
        }
    }

    /// Returns the matched `native_id`s in deterministic order when pending or
    /// partially-answered questions matched the native resolution notification.
    pub(crate) async fn native_resolved(
        &self,
        json_id: &JsonId,
        thread: Option<&str>,
    ) -> Vec<String> {
        let mut state = self.state.lock().await;
        let matching_batches: Vec<String> = state
            .batches
            .iter()
            .filter_map(|(id, entry)| match entry {
                BatchState::Open(batch)
                    if &batch.json_id == json_id
                        && thread.is_none_or(|thread| batch.session.0 == thread) =>
                {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        let mut matches = Vec::new();
        for batch_id in matching_batches {
            if let Some(BatchState::Open(batch)) =
                state.batches.insert(batch_id, BatchState::Resolved)
            {
                matches.extend(batch.member_ids());
            }
        }
        matches.sort();
        matches.dedup();
        if !matches.is_empty() {
            state.revision += 1;
        }
        matches
    }

    pub(crate) async fn answer(
        &self,
        request: &QuestionRequest,
        answer: &QuestionAnswer,
        now_unix_ms: i64,
    ) -> Result<QuestionResolveAction, ExecutionOutcome> {
        let mut state = self.state.lock().await;
        let id = &request.native_id;
        let Some(batch_id) = state.question_to_batch.get(id).cloned() else {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "unknown question reference".into(),
            });
        };
        let batch = match state.batches.get(&batch_id) {
            Some(BatchState::Open(batch)) if batch.recycled => {
                return Err(ExecutionOutcome::Rejected {
                    code: RejectCode::StaleTarget,
                    detail: "native question was retired by a recycled request id".into(),
                });
            }
            Some(BatchState::Open(batch)) => batch,
            Some(terminal) => return Err(terminal_batch_outcome(terminal, "question")),
            None => {
                return Err(ExecutionOutcome::Rejected {
                    code: RejectCode::StaleTarget,
                    detail: "unknown question reference".into(),
                });
            }
        };
        if batch.answered_ids.contains(id) {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Conflict,
                detail: "the question was already answered".into(),
            });
        }
        let Some(item) = batch
            .items
            .iter()
            .find(|item| item.request.native_id == *id)
        else {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "unknown question reference".into(),
            });
        };
        if item.request.native_guard != request.native_guard
            || item.request.native_guard != question_guard(&item.request)
            || item.request.session != request.session
            || item.request.turn != request.turn
        {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail: "native guard does not match the stored question".into(),
            });
        }
        if item.request.version != request.version {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: "stale question version".into(),
            });
        }
        if now_unix_ms >= item.request.expires_at_unix_ms {
            retire_batch(&mut state, &batch_id);
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Expired,
                detail: "question expired before answer".into(),
            });
        }
        if let Err(detail) =
            validate_answer(answer, &item.option_ids, item.request.allows_free_text)
        {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail,
            });
        }
        let mut values = answer.selected.clone();
        if let Some(text) = &answer.free_text {
            values.push(text.clone());
        }
        let question_key = item.question_key.clone();
        let ready_to_write = match state.batches.get_mut(&batch_id) {
            Some(BatchState::Open(batch)) => {
                batch.answers.insert(question_key, values);
                batch.answered_ids.insert(id.clone());
                batch.answered_ids.len() >= batch.items.len()
            }
            _ => unreachable!("batch verified open above"),
        };
        state.revision += 1;
        if !ready_to_write {
            return Ok(QuestionResolveAction::Deferred {
                receipt: format!("question:{id}"),
            });
        }
        let Some(BatchState::Open(batch)) =
            state.batches.insert(batch_id.clone(), BatchState::Settling)
        else {
            unreachable!("batch verified open above");
        };
        Ok(QuestionResolveAction::Write {
            json_id: batch.json_id,
            result: build_answers_payload(&batch.answers),
            receipt: format!("question:{id}"),
            batch_id,
        })
    }

    fn validate_open_batch<'a>(
        state: &'a mut QuestionState,
        batch: &whalerein_hub::question::NativeQuestionBatch,
        now_unix_ms: i64,
        action: &str,
    ) -> Result<&'a PendingBatch, ExecutionOutcome> {
        let batch_id = &batch.native_id;
        let expired = match state.batches.get(batch_id) {
            Some(BatchState::Open(entry)) => {
                if entry.recycled {
                    return Err(ExecutionOutcome::Rejected {
                        code: RejectCode::StaleTarget,
                        detail: "question batch id was recycled".into(),
                    });
                }
                if entry.native_guard != batch.native_guard
                    || entry.session != batch.session
                    || entry.version != batch.version
                {
                    return Err(ExecutionOutcome::Rejected {
                        code: RejectCode::Conflict,
                        detail: "native guard does not match the stored question batch".into(),
                    });
                }
                now_unix_ms >= entry.expires_at_unix_ms
            }
            Some(terminal) => return Err(terminal_batch_outcome(terminal, "question batch")),
            None => {
                return Err(ExecutionOutcome::Rejected {
                    code: RejectCode::StaleTarget,
                    detail: "unknown question batch reference".into(),
                });
            }
        };
        if expired {
            retire_batch(state, batch_id);
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::Expired,
                detail: format!("question batch expired before {action}"),
            });
        }
        match state.batches.get(batch_id) {
            Some(BatchState::Open(entry)) => Ok(entry),
            _ => unreachable!("batch verified open above"),
        }
    }

    pub(crate) async fn answer_batch(
        &self,
        batch: &whalerein_hub::question::NativeQuestionBatch,
        answers: &[whalerein_hub::question::BatchAnswerItem],
        now_unix_ms: i64,
    ) -> Result<QuestionResolveAction, ExecutionOutcome> {
        let mut state = self.state.lock().await;
        let entry = Self::validate_open_batch(&mut state, batch, now_unix_ms, "answer")?;
        if answers.len() != entry.items.len() {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail: "every question in the batch must be answered".into(),
            });
        }
        let mut collected = HashMap::with_capacity(entry.items.len());
        for answer in answers {
            let Some(item) = entry
                .items
                .iter()
                .find(|item| item.question_key == answer.id)
            else {
                return Err(ExecutionOutcome::Rejected {
                    code: RejectCode::InvalidRequest,
                    detail: format!("unknown question id {}", answer.id),
                });
            };
            if collected.contains_key(&answer.id) {
                return Err(ExecutionOutcome::Rejected {
                    code: RejectCode::InvalidRequest,
                    detail: format!("duplicate answer for question {}", answer.id),
                });
            }
            let single = QuestionAnswer {
                selected: answer.selected.clone(),
                free_text: answer.custom.clone(),
            };
            if let Err(detail) =
                validate_answer(&single, &item.option_ids, item.request.allows_free_text)
            {
                return Err(ExecutionOutcome::Rejected {
                    code: RejectCode::InvalidRequest,
                    detail,
                });
            }
            let mut values = answer.selected.clone();
            if let Some(text) = &answer.custom {
                values.push(text.clone());
            }
            collected.insert(answer.id.clone(), values);
        }
        let batch_id = batch.native_id.clone();
        let Some(BatchState::Open(pending)) =
            state.batches.insert(batch_id.clone(), BatchState::Settling)
        else {
            unreachable!("batch verified open above");
        };
        state.revision += 1;
        Ok(QuestionResolveAction::Write {
            json_id: pending.json_id,
            result: build_answers_payload(&collected),
            receipt: format!("question:{batch_id}"),
            batch_id,
        })
    }

    pub(crate) async fn cancel_batch(
        &self,
        batch: &whalerein_hub::question::NativeQuestionBatch,
        now_unix_ms: i64,
    ) -> Result<QuestionCancelAction, ExecutionOutcome> {
        let mut state = self.state.lock().await;
        Self::validate_open_batch(&mut state, batch, now_unix_ms, "cancellation")?;
        let batch_id = batch.native_id.clone();
        let Some(BatchState::Open(pending)) =
            state.batches.insert(batch_id.clone(), BatchState::Settling)
        else {
            unreachable!("batch verified open above");
        };
        state.revision += 1;
        let member_ids = pending.member_ids();
        Ok(QuestionCancelAction::WriteError {
            json_id: pending.json_id,
            receipt: format!("question-cancel:{batch_id}"),
            batch_id,
            member_ids,
        })
    }

    pub(crate) async fn finish_batch(&self, batch_id: &str, written: bool) {
        let mut state = self.state.lock().await;
        state.batches.insert(
            batch_id.to_string(),
            if written {
                BatchState::Resolved
            } else {
                BatchState::Uncertain
            },
        );
    }

    #[cfg(test)]
    pub(crate) async fn finish(&self, native_id: &str, written: bool) {
        self.finish_batch(native_id, written).await;
    }

    pub(crate) async fn retire_all(&self) {
        let mut state = self.state.lock().await;
        for entry in state.batches.values_mut() {
            if matches!(entry, BatchState::Open(_) | BatchState::Settling) {
                *entry = BatchState::Retired;
            }
        }
        state.revision += 1;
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
mod tests;
