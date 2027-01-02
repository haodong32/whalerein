//! Native approval and interactive-question guards.
//!
//! Each public-facing request keeps an adapter-private native guard. Resolution
//! re-checks the exact request, session, turn, version and expiry before writing
//! the native response. Duplicate native JSON-RPC ids in different sessions
//! produce different native references, so one request can never settle another.
//!
//! The pending lifecycle itself (one settle per key, recycling tombstones,
//! uncertain/retired keys) lives in [`whalerein_hub::approval::Registry`]; this
//! module keeps only the Codex protocol values, guard validation and the native
//! JSON-RPC writes.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Mutex;

use serde_json::{json, Value};

use whalerein_hub::approval::{Registry, SettleError, Step};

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

#[derive(Clone)]
struct PendingApproval {
    request: ApprovalRequest,
    json_id: JsonId,
}

#[derive(Default)]
pub(crate) struct ApprovalRegistry {
    pending: Registry<String, PendingApproval>,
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
        self.pending
            .insert(
                request.native_id.clone(),
                PendingApproval { request, json_id },
            )
            .await;
    }

    pub(crate) async fn snapshot(&self, session: Option<&NativeSessionId>) -> Vec<ApprovalRequest> {
        let mut requests: Vec<ApprovalRequest> = self
            .pending
            .snapshot(|entry| session.is_none_or(|session| &entry.request.session == session))
            .await
            .into_iter()
            .map(|entry| entry.request)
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
        let mut matches: Vec<String> = self
            .pending
            .settle_matching(|entry| {
                &entry.json_id == json_id
                    && thread.is_none_or(|thread| entry.request.session.0 == thread)
            })
            .await
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        matches.sort();
        matches
    }

    pub(crate) async fn resolve(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
        now_unix_ms: i64,
    ) -> Result<ResolveAction, ExecutionOutcome> {
        let id = &request.native_id;
        let settled = self
            .pending
            .settle::<ExecutionOutcome, _>(id, |entry| {
                if entry.request.native_guard != request.native_guard
                    || entry.request.native_guard != approval_guard(&entry.request)
                    || entry.request.session != request.session
                    || entry.request.turn != request.turn
                    || entry.request.call_id != request.call_id
                {
                    return Step::Reject(rejected(
                        RejectCode::InvalidRequest,
                        "native guard does not match the stored request",
                    ));
                }
                if entry.request.version != request.version {
                    return Step::Reject(rejected(
                        RejectCode::StaleTarget,
                        "stale approval version",
                    ));
                }
                if now_unix_ms >= entry.request.expires_at_unix_ms {
                    return Step::Retire(rejected(
                        RejectCode::Expired,
                        "approval expired before resolution",
                    ));
                }
                Step::Settle
            })
            .await;
        let entry = match settled {
            Ok(Some(entry)) => entry,
            Ok(None) => unreachable!("approval settlement always settles or refuses"),
            Err(SettleError::Rejected(outcome)) => return Err(outcome),
            Err(error) => return Err(approval_settle_outcome(error)),
        };
        let decision_wire = match decision {
            Decision::Approve => "accept",
            Decision::Reject => "decline",
        };
        Ok(ResolveAction::Write {
            json_id: entry.json_id,
            result: json!({ "decision": decision_wire }),
            receipt: format!("approval:{id}"),
        })
    }

    pub(crate) async fn finish(&self, native_id: &str, written: bool) {
        self.pending.finish(&native_id.to_string(), written).await;
    }

    /// Drop everything when the transport dies: nothing may be replayed onto a
    /// replacement connection.
    pub(crate) async fn retire_all(&self) {
        self.pending.retire_all().await;
    }
}

fn approval_settle_outcome(error: SettleError<ExecutionOutcome>) -> ExecutionOutcome {
    match error {
        SettleError::Rejected(outcome) => outcome,
        SettleError::Retired => rejected(
            RejectCode::StaleTarget,
            "native approval was retired by a recycled request id",
        ),
        SettleError::Settling => rejected(
            RejectCode::Conflict,
            "another resolution is in flight for this approval",
        ),
        SettleError::Uncertain => ExecutionOutcome::Unknown {
            detail: "the earlier response was lost; the outcome is not proved".into(),
        },
        SettleError::Resolved => {
            rejected(RejectCode::Conflict, "the approval was already resolved")
        }
        SettleError::Missing => rejected(RejectCode::StaleTarget, "unknown approval reference"),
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
        /// Every question in the settled batch. The caller publishes one
        /// `QuestionResolved` per member after the native write is confirmed,
        /// mirroring cancellation: native `serverRequest/resolved` arrives only
        /// after the batch left the pending set and cannot announce it.
        member_ids: Vec<String>,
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

#[derive(Clone)]
struct PendingBatchItem {
    request: QuestionRequest,
    question_key: String,
    header: String,
    question: String,
    options: Vec<(String, Option<String>)>,
    option_ids: Vec<String>,
}

#[derive(Clone)]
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

#[derive(Default)]
pub(crate) struct QuestionRegistry {
    /// Single source of truth for every question batch (open or terminal).
    batches: Registry<String, PendingBatch>,
    /// Address book from one question `native_id` to its owning batch, so a
    /// terminal batch still answers with its own conflict instead of looking
    /// like an unknown reference.
    question_to_batch: Mutex<HashMap<String, String>>,
    revision: AtomicU64,
}

impl QuestionRegistry {
    fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub(crate) async fn insert_batch(
        &self,
        batch_id: String,
        json_id: JsonId,
        session: NativeSessionId,
        version: u64,
        expires_at_unix_ms: i64,
        entries: Vec<QuestionBatchEntry>,
    ) {
        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = entry.request.native_id.clone();
            if let Some(previous) = self
                .batches
                .key_where(|batch| batch.items.iter().any(|item| item.request.native_id == id))
                .await
            {
                if previous != batch_id && self.batches.retire(&previous).await {
                    self.bump_revision();
                }
            }
            self.question_to_batch
                .lock()
                .await
                .insert(id, batch_id.clone());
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
        // A batch inserted over an open batch with the same id is a recycled
        // tombstone: it stays visible in the inventory but is never answerable.
        let recycled = self.batches.keys().await.iter().any(|key| key == &batch_id);
        self.batches
            .insert(
                batch_id.clone(),
                PendingBatch {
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
                },
            )
            .await;
        self.bump_revision();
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
        let mut requests: Vec<QuestionRequest> = self
            .batches
            .snapshot(|batch| session.is_none_or(|target| &batch.session == target))
            .await
            .into_iter()
            .flat_map(|batch| {
                let answered = batch.answered_ids;
                batch
                    .items
                    .into_iter()
                    .filter(|item| !answered.contains(&item.request.native_id))
                    .map(|item| item.request)
                    .collect::<Vec<_>>()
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
        let expired = self
            .batches
            .retire_matching(|batch| now_unix_ms >= batch.expires_at_unix_ms)
            .await;
        if !expired.is_empty() {
            self.bump_revision();
        }
        let mut batches: Vec<whalerein_hub::question::NativeQuestionBatch> = self
            .batches
            .snapshot(|batch| &batch.session == session)
            .await
            .into_iter()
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
                revision: self.revision(),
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
        let matched = self
            .batches
            .settle_matching(|batch| {
                &batch.json_id == json_id && thread.is_none_or(|thread| batch.session.0 == thread)
            })
            .await;
        let mut matches: Vec<String> = matched
            .into_iter()
            .flat_map(|(_, batch)| batch.member_ids())
            .collect();
        matches.sort();
        matches.dedup();
        if !matches.is_empty() {
            self.bump_revision();
        }
        matches
    }

    pub(crate) async fn answer(
        &self,
        request: &QuestionRequest,
        answer: &QuestionAnswer,
        now_unix_ms: i64,
    ) -> Result<QuestionResolveAction, ExecutionOutcome> {
        let id = &request.native_id;
        let Some(batch_id) = self.question_to_batch.lock().await.get(id).cloned() else {
            return Err(rejected(
                RejectCode::StaleTarget,
                "unknown question reference",
            ));
        };
        let settled = self
            .batches
            .settle::<ExecutionOutcome, _>(&batch_id, |batch| {
                let Some(item) = batch
                    .items
                    .iter()
                    .find(|item| item.request.native_id == *id)
                else {
                    return Step::Reject(rejected(
                        RejectCode::StaleTarget,
                        "unknown question reference",
                    ));
                };
                if batch.answered_ids.contains(id) {
                    return Step::Reject(rejected(
                        RejectCode::Conflict,
                        "the question was already answered",
                    ));
                }
                if item.request.native_guard != request.native_guard
                    || item.request.native_guard != question_guard(&item.request)
                    || item.request.session != request.session
                    || item.request.turn != request.turn
                {
                    return Step::Reject(rejected(
                        RejectCode::InvalidRequest,
                        "native guard does not match the stored question",
                    ));
                }
                if item.request.version != request.version {
                    return Step::Reject(rejected(
                        RejectCode::StaleTarget,
                        "stale question version",
                    ));
                }
                if now_unix_ms >= item.request.expires_at_unix_ms {
                    return Step::Retire(rejected(
                        RejectCode::Expired,
                        "question expired before answer",
                    ));
                }
                if let Err(detail) =
                    validate_answer(answer, &item.option_ids, item.request.allows_free_text)
                {
                    return Step::Reject(rejected(RejectCode::InvalidRequest, detail));
                }
                let mut values = answer.selected.clone();
                if let Some(text) = &answer.free_text {
                    values.push(text.clone());
                }
                batch.answers.insert(item.question_key.clone(), values);
                batch.answered_ids.insert(id.clone());
                if batch.answered_ids.len() >= batch.items.len() {
                    Step::Settle
                } else {
                    Step::Keep
                }
            })
            .await;
        match settled {
            Ok(Some(batch)) => {
                let member_ids = batch.member_ids();
                Ok(QuestionResolveAction::Write {
                    json_id: batch.json_id,
                    result: build_answers_payload(&batch.answers),
                    receipt: format!("question:{id}"),
                    batch_id,
                    member_ids,
                })
            }
            Ok(None) => {
                self.bump_revision();
                Ok(QuestionResolveAction::Deferred {
                    receipt: format!("question:{id}"),
                })
            }
            Err(SettleError::Rejected(outcome)) => Err(outcome),
            Err(error) => Err(question_settle_outcome(error, "question")),
        }
    }

    pub(crate) async fn answer_batch(
        &self,
        batch: &whalerein_hub::question::NativeQuestionBatch,
        answers: &[whalerein_hub::question::BatchAnswerItem],
        now_unix_ms: i64,
    ) -> Result<QuestionResolveAction, ExecutionOutcome> {
        let batch_id = batch.native_id.clone();
        let mut collected: Option<HashMap<String, Vec<String>>> = None;
        let settled = self
            .batches
            .settle::<ExecutionOutcome, _>(&batch_id, |entry| {
                if entry.native_guard != batch.native_guard
                    || entry.session != batch.session
                    || entry.version != batch.version
                {
                    return Step::Reject(rejected(
                        RejectCode::Conflict,
                        "native guard does not match the stored question batch",
                    ));
                }
                if now_unix_ms >= entry.expires_at_unix_ms {
                    return Step::Retire(rejected(
                        RejectCode::Expired,
                        "question batch expired before answer",
                    ));
                }
                if answers.len() != entry.items.len() {
                    return Step::Reject(rejected(
                        RejectCode::InvalidRequest,
                        "every question in the batch must be answered",
                    ));
                }
                let mut answers_by_key = HashMap::with_capacity(entry.items.len());
                for answer in answers {
                    let Some(item) = entry
                        .items
                        .iter()
                        .find(|item| item.question_key == answer.id)
                    else {
                        return Step::Reject(rejected(
                            RejectCode::InvalidRequest,
                            format!("unknown question id {}", answer.id),
                        ));
                    };
                    if answers_by_key.contains_key(&answer.id) {
                        return Step::Reject(rejected(
                            RejectCode::InvalidRequest,
                            format!("duplicate answer for question {}", answer.id),
                        ));
                    }
                    let single = QuestionAnswer {
                        selected: answer.selected.clone(),
                        free_text: answer.custom.clone(),
                    };
                    if let Err(detail) =
                        validate_answer(&single, &item.option_ids, item.request.allows_free_text)
                    {
                        return Step::Reject(rejected(RejectCode::InvalidRequest, detail));
                    }
                    let mut values = answer.selected.clone();
                    if let Some(text) = &answer.custom {
                        values.push(text.clone());
                    }
                    answers_by_key.insert(answer.id.clone(), values);
                }
                collected = Some(answers_by_key);
                Step::Settle
            })
            .await;
        match settled {
            Ok(Some(entry)) => {
                self.bump_revision();
                let member_ids = entry.member_ids();
                Ok(QuestionResolveAction::Write {
                    json_id: entry.json_id,
                    result: build_answers_payload(
                        collected
                            .as_ref()
                            .expect("batch answers were collected before settling"),
                    ),
                    receipt: format!("question:{batch_id}"),
                    batch_id,
                    member_ids,
                })
            }
            Ok(None) => unreachable!("batch settlement always settles or refuses"),
            Err(SettleError::Rejected(outcome)) => Err(outcome),
            Err(error) => Err(question_settle_outcome(error, "question batch")),
        }
    }

    pub(crate) async fn cancel_batch(
        &self,
        batch: &whalerein_hub::question::NativeQuestionBatch,
        now_unix_ms: i64,
    ) -> Result<QuestionCancelAction, ExecutionOutcome> {
        let batch_id = batch.native_id.clone();
        let settled = self
            .batches
            .settle::<ExecutionOutcome, _>(&batch_id, |entry| {
                if entry.native_guard != batch.native_guard
                    || entry.session != batch.session
                    || entry.version != batch.version
                {
                    return Step::Reject(rejected(
                        RejectCode::Conflict,
                        "native guard does not match the stored question batch",
                    ));
                }
                if now_unix_ms >= entry.expires_at_unix_ms {
                    return Step::Retire(rejected(
                        RejectCode::Expired,
                        "question batch expired before cancellation",
                    ));
                }
                Step::Settle
            })
            .await;
        match settled {
            Ok(Some(entry)) => {
                self.bump_revision();
                let member_ids = entry.member_ids();
                Ok(QuestionCancelAction::WriteError {
                    json_id: entry.json_id,
                    receipt: format!("question-cancel:{batch_id}"),
                    batch_id,
                    member_ids,
                })
            }
            Ok(None) => unreachable!("batch cancellation always settles or refuses"),
            Err(SettleError::Rejected(outcome)) => Err(outcome),
            Err(error) => Err(question_settle_outcome(error, "question batch")),
        }
    }

    pub(crate) async fn finish_batch(&self, batch_id: &str, written: bool) {
        self.batches.finish(&batch_id.to_string(), written).await;
    }

    #[cfg(test)]
    pub(crate) async fn finish(&self, native_id: &str, written: bool) {
        self.finish_batch(native_id, written).await;
    }

    pub(crate) async fn retire_all(&self) {
        self.batches.retire_all().await;
        self.bump_revision();
    }
}

fn question_settle_outcome(error: SettleError<ExecutionOutcome>, noun: &str) -> ExecutionOutcome {
    match error {
        SettleError::Rejected(outcome) => outcome,
        SettleError::Retired => rejected(
            RejectCode::StaleTarget,
            format!("native {noun} was retired"),
        ),
        SettleError::Settling => rejected(
            RejectCode::Conflict,
            format!("another operation is in flight for this {noun}"),
        ),
        SettleError::Uncertain => ExecutionOutcome::Unknown {
            detail: format!("the earlier {noun} acknowledgement was lost"),
        },
        SettleError::Resolved => rejected(
            RejectCode::Conflict,
            format!("the {noun} was already resolved"),
        ),
        SettleError::Missing => {
            rejected(RejectCode::StaleTarget, format!("unknown {noun} reference"))
        }
    }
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
