//! DSH App Server v1 wire types and native DSH projections.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;
use whalerein_hub::{CapabilitySet, OperationKind, SourceFeatures};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Initialize {
    pub protocol_version: u32,
    pub server_version: String,
    pub profile: String,
    pub profile_id: String,
    pub profile_dir: PathBuf,
    pub dsh_home: PathBuf,
    pub incarnation_id: String,
    pub capabilities: Vec<String>,
    pub features: Features,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Features {
    pub live_text: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
    pub conversation_notices: bool,
    pub attachments: bool,
}

impl Initialize {
    pub fn supports(&self, method: &str) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability == method)
    }

    pub fn operations(&self) -> CapabilitySet {
        use OperationKind::*;
        [
            ("session.list", ListSessions),
            ("session.create", CreateSession),
            ("session.history", ReadHistory),
            ("session.state", ReadState),
            ("session.wait_ids", Wait),
            ("session.watch", Watch),
            ("session.send", Send),
            ("session.cancel", Interrupt),
            ("session.fork", Fork),
            ("model.list", ListModels),
            ("model.read", ReadModel),
            ("model.select", SetModel),
            ("approval.decide", Approve),
            ("question.answer", AnswerQuestion),
            ("queue.read", QueueList),
            ("queue.update", QueueEdit),
            ("queue.update", QueueRemove),
            ("queue.update", QueuePromote),
            ("attachment.open", AttachmentOpen),
            ("attachment.pull", AttachmentPull),
            ("attachment.close", AttachmentClose),
        ]
        .into_iter()
        .filter(|(method, _)| self.supports(method))
        .map(|(_, operation)| operation)
        .collect()
    }

    pub fn source_features(&self) -> SourceFeatures {
        SourceFeatures {
            live_text: self.features.live_text && self.supports("session.watch"),
            live_reasoning: self.features.live_reasoning && self.supports("session.watch"),
            tool_activity: self.features.tool_activity,
            conversation_notices: self.features.conversation_notices,
            attachments: self.features.attachments
                && self.supports("attachment.open")
                && self.supports("attachment.pull")
                && self.supports("attachment.close"),
            history_exact: self.supports("session.history"),
            questions_read: self.supports("question.list"),
            questions_answer_continued: self.supports("question.answer")
                && self.supports("question.answer_admission"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Notification {
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RpcError {
    pub code: i32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HistoryResult {
    pub events: Vec<WireSessionEvent>,
    pub head_seq: Option<i64>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ApprovalItem {
    pub approval_id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub guard: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct QuestionItem {
    pub source_epoch: Option<String>,
    pub answerable: Option<bool>,
    pub question_id: String,
    pub session_id: String,
    pub guard: String,
    pub version: i64,
    #[serde(default)]
    pub state: String,
    pub expires_at_unix_ms: Option<i64>,
    #[serde(default)]
    pub questions: Vec<whalerein_hub::question::NativeQuestionItem>,
    pub content: Option<whalerein_hub::question::NativeQuestionContent>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionSummary {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: i64,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub projections: Option<WireProjectionHints>,
    #[serde(default)]
    pub running: bool,
    #[serde(default, alias = "queuedPrompts")]
    pub queued_prompts: u32,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, alias = "needsConfirmation")]
    pub needs_confirmation: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireProjectionHints {
    #[serde(default)]
    pub values: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionList {
    pub items: Vec<WireSessionSummary>,
    pub next_cursor: Option<String>,
    pub complete: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionEvent {
    #[serde(rename = "type")]
    pub kind: String,
    // DSH journals use `time` for the append timestamp. Keep reading
    // records from connectors that emitted the earlier field spelling.
    #[serde(default, rename = "time", alias = "createdAt")]
    pub created_at_unix_ms: i64,
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub data: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionState {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(rename = "turnId", default)]
    pub turn_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireWaitState {
    pub active: bool,
    pub running: bool,
    pub queue: Option<serde::de::IgnoredAny>,
    #[serde(rename = "pendingInput", default)]
    pub pending_input: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireWaitResult {
    pub state: WireWaitState,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireQueuedItem {
    pub id: String,
    #[serde(default)]
    pub placement: String,
    #[serde(rename = "rpcId", default)]
    pub rpc_id: Option<String>,
    #[serde(default)]
    pub content: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModelCatalog {
    #[serde(default)]
    pub groups: Vec<WireModelGroup>,
    pub default_selection: Option<WireModelSelection>,
    #[serde(default)]
    pub failures: Vec<WireModelProviderFailure>,
    pub effect_scope: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModelProviderFailure {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModelGroup {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub models: Vec<WireModel>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub reasoning: Option<WireReasoning>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireReasoning {
    #[serde(default)]
    pub efforts: Vec<WireEffort>,
    #[serde(rename = "defaultEffort", default)]
    pub default_effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireEffort {
    pub id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModelSelection {
    pub provider: String,
    pub model: String,
    #[serde(alias = "reasoningEffort", default)]
    pub effort: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn initialize(capabilities: &[&str]) -> Initialize {
        Initialize {
            protocol_version: PROTOCOL_VERSION,
            server_version: "1.0.0".into(),
            profile: "default".into(),
            profile_id: "profile-1".into(),
            profile_dir: PathBuf::from("/tmp/profile"),
            dsh_home: PathBuf::from("/tmp/dsh"),
            incarnation_id: "inc-1".into(),
            capabilities: capabilities.iter().map(|s| (*s).to_owned()).collect(),
            features: Features {
                live_text: true,
                live_reasoning: true,
                tool_activity: true,
                conversation_notices: true,
                attachments: true,
            },
        }
    }

    #[test]
    fn source_features_map_history_and_question_capabilities_accurately() {
        let full = initialize(&[
            "session.watch",
            "session.history",
            "question.list",
            "question.answer",
            "question.answer_admission",
            "attachment.open",
            "attachment.pull",
            "attachment.close",
        ])
        .source_features();
        assert!(full.history_exact);
        assert!(full.questions_read);
        assert!(full.questions_answer_continued);

        // Answering without admission support does not advertise continued mode.
        let open_only = initialize(&["question.list", "question.answer"]).source_features();
        assert!(!open_only.history_exact);
        assert!(open_only.questions_read);
        assert!(!open_only.questions_answer_continued);

        // Absent capabilities stay false.
        let minimal = initialize(&[]).source_features();
        assert!(!minimal.history_exact);
        assert!(!minimal.questions_read);
        assert!(!minimal.questions_answer_continued);
    }
}
