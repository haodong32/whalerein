//! Data exchanged with a source that owns question batches.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use whalerein_proto::{
    QuestionDisplay, QuestionIntent, QuestionItem, QuestionLocalizedText, QuestionOption,
    QuestionSubject,
};

use crate::NativeSessionId;

/// Leave room in the 16 MiB logical relay result for scope, cursor and
/// encryption framing. The page target for ordinary batching is smaller.
pub const QUESTION_DETAIL_BYTES: usize = 16 * 1024 * 1024 - 64 * 1024;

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
    pub deferred_content: Option<NativeQuestionContent>,
}

/// A detail omitted from the source inventory to keep that RPC bounded.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct NativeQuestionContent {
    pub serialized_bytes: usize,
    pub minimum_wire_bytes: usize,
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

/// The exact public guard supplied by the client to cancel an open question batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchCancel {
    pub batch_id: crate::PublicQuestionId,
    pub source_epoch: String,
    pub version: u64,
    pub digest: Vec<u8>,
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

/// Encode and measure the exact detail the client will receive.
pub(crate) fn wire_question_items(questions: &[NativeQuestionItem]) -> Option<Vec<QuestionItem>> {
    let items: Vec<_> = questions
        .iter()
        .map(|item| QuestionItem {
            id: item.id.clone(),
            question: item.question.clone(),
            detail: item.detail.clone(),
            header: item.header.clone(),
            multi_select: item.multi_select,
            options: item
                .options
                .iter()
                .map(|option| QuestionOption {
                    label: option.label.clone(),
                    description: option.description.clone(),
                })
                .collect(),
            intent: item.intent.as_ref().map(|intent| QuestionIntent {
                kind: intent.kind.clone(),
                approve: intent.approve.clone(),
                reject: intent.reject.clone(),
                always: intent.always.clone(),
                call_id: intent.call_id.clone(),
                subject: intent.subject.as_ref().map(|subject| QuestionSubject {
                    name: subject.name.clone(),
                    icon: subject.icon.clone(),
                }),
                display: intent.display.as_ref().map(question_display),
            }),
        })
        .collect();
    let bytes: usize = items
        .iter()
        .map(|item| prost::encoding::message::encoded_len(7, item))
        .sum();
    (bytes <= QUESTION_DETAIL_BYTES).then_some(items)
}

fn question_display(display: &NativeQuestionDisplay) -> QuestionDisplay {
    fn localized(value: Option<&HashMap<String, String>>) -> Option<QuestionLocalizedText> {
        value.map(|translations| QuestionLocalizedText {
            translations: translations.clone(),
        })
    }
    QuestionDisplay {
        question: localized(display.question.as_ref()),
        detail: localized(display.detail.as_ref()),
        approve: localized(display.approve.as_ref()),
    }
}
