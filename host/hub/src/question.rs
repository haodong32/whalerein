//! Data exchanged with a source that owns question batches.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::NativeSessionId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeQuestionPhase {
    Open,
    Continued,
    ReplyQueued,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeQuestionOption {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeQuestionSubject {
    pub name: String,
    pub icon: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeQuestionDisplay {
    pub question: Option<HashMap<String, String>>,
    pub detail: Option<HashMap<String, String>>,
    pub approve: Option<HashMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeQuestionIntent {
    pub kind: String,
    pub approve: String,
    pub reject: Option<String>,
    pub always: Option<String>,
    pub call_id: Option<String>,
    pub subject: Option<NativeQuestionSubject>,
    pub display: Option<NativeQuestionDisplay>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeQuestionItem {
    pub id: String,
    pub question: String,
    pub detail: Option<String>,
    pub header: Option<String>,
    #[serde(default)]
    pub options: Vec<NativeQuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    pub intent: Option<NativeQuestionIntent>,
}

/// The source guard stays on the Host. A client receives a digest scoped to
/// its public target and never supplies a native ID to an adapter.
#[derive(Clone, Debug)]
pub struct NativeQuestionBatch {
    pub native_id: String,
    pub session: NativeSessionId,
    pub source_epoch: String,
    pub native_guard: String,
    pub version: u64,
    pub phase: NativeQuestionPhase,
    pub answerable: bool,
    pub questions: Vec<NativeQuestionItem>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestionInventoryStamp {
    pub observation_epoch: String,
    pub revision: u64,
}

#[derive(Clone, Debug)]
pub struct NativeQuestionInventory {
    pub stamp: QuestionInventoryStamp,
    pub batches: Vec<NativeQuestionBatch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchAnswerItem {
    pub id: String,
    pub selected: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
}

/// The exact public guard supplied by the client. It is recorded in the
/// operation digest so retrying an ID cannot change the requested answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchAnswer {
    pub batch_id: crate::PublicQuestionId,
    pub source_epoch: String,
    pub version: u64,
    pub digest: Vec<u8>,
    pub phase: NativeQuestionPhase,
    pub answers: Vec<BatchAnswerItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionAnswerPhase {
    Settled,
    ReplyQueued,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QuestionCommandReceipt {
    pub batch_id: crate::PublicQuestionId,
    pub phase: QuestionAnswerPhase,
}
