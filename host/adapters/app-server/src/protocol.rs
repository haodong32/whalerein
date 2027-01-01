//! App Server protocol v1 wire types.
//!
//! Every DTO here is product-neutral: the engine only understands the
//! normalized RFC v1 shapes, and a product crate supplies its identity and
//! capability map through [`crate::spec::ProductSpec`].

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;
use whalerein_hub::{CapabilitySet, HistoryMessage, SourceFeatures};

use crate::spec::ProductSpec;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Capability token gating `session.send` `staged_file` content parts.
pub(crate) const STAGED_FILE_CAPABILITY: &str = "session.send.staged_file";
/// Capability token gating `session.send` `remote_ref` content parts.
pub(crate) const REMOTE_REF_CAPABILITY: &str = "session.send.remote_ref";

/// Handshake result. The required identity members are the RFC v1 staleness
/// gate: a pre-v1 App Server that only knows `dsh_home` and no `product`/
/// `projection` cannot deserialize into this DTO, so its handshake fails.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Initialize {
    pub protocol_version: u32,
    pub server_version: String,
    pub product: String,
    pub display_name: String,
    pub projection: String,
    pub profile: String,
    pub profile_id: String,
    pub profile_dir: PathBuf,
    pub home_dir: PathBuf,
    pub incarnation_id: String,
    pub capabilities: Vec<String>,
    pub features: Features,
    /// Optional product package version (for example the installed plugin
    /// version); the engine reports `server_version` to Hub instead.
    #[serde(default)]
    pub product_version: Option<String>,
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

    pub fn operations(&self, spec: &ProductSpec) -> CapabilitySet {
        spec.operation_map
            .iter()
            .filter(|(method, _)| self.supports(method))
            .map(|(_, operation)| operation.clone())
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

/// One normalized RFC v1 history message.
///
/// The message body is exactly the Hub `HistoryMessage` serde shape. RFC v1
/// carries the optional submission identity as a sibling `delivery_id`; it is
/// folded into the Hub message so Hub can project it to clients for user rows.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireMessage {
    #[serde(flatten)]
    pub message: HistoryMessage,
    #[serde(default)]
    pub delivery_id: Option<String>,
}

impl From<WireMessage> for HistoryMessage {
    fn from(mut wire: WireMessage) -> Self {
        wire.message.delivery_id = wire.delivery_id;
        wire.message
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct HistoryResult {
    pub messages: Vec<WireMessage>,
    #[serde(default)]
    pub head_seq: Option<i64>,
    #[serde(default)]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub projection_id: String,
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

/// Normalized session inventory row.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireSessionSummary {
    pub session_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub updated_at_unix_ms: i64,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub queued_prompts: u32,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub needs_confirmation: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireSessionList {
    pub items: Vec<WireSessionSummary>,
    #[serde(default)]
    pub next_cursor: Option<String>,
    pub complete: bool,
}

/// Normalized `session.state` runtime phase.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireSessionState {
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub turn_id: Option<String>,
    pub phase: String,
}

/// Normalized wait state carried by `session.wait_state` and `session.wait`.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireWaitState {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub queue_available: bool,
    #[serde(default)]
    pub pending_input: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireWaitStateReply {
    pub state: WireWaitState,
}

#[derive(Deserialize)]
pub(crate) struct WireWaitResult {
    pub state: WireWaitState,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireQueuedItem {
    pub id: String,
    #[serde(default)]
    pub placement: String,
    #[serde(rename = "rpcId", default)]
    pub rpc_id: Option<String>,
    #[serde(default)]
    pub content: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireModelCatalog {
    #[serde(default)]
    pub groups: Vec<WireModelGroup>,
    pub default_selection: Option<WireModelSelection>,
    #[serde(default)]
    pub failures: Vec<WireModelProviderFailure>,
    pub effect_scope: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireModelProviderFailure {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireModelGroup {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub models: Vec<WireModel>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireModel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub reasoning: Option<WireReasoning>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireReasoning {
    #[serde(default)]
    pub efforts: Vec<WireEffort>,
    #[serde(rename = "defaultEffort", default)]
    pub default_effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireEffort {
    pub id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireModelSelection {
    pub provider: String,
    pub model: String,
    #[serde(alias = "reasoningEffort", default)]
    pub effort: Option<String>,
}

/// Normalized `commands.list` result (RFC v1 section 9.4).
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireCommandList {
    #[serde(default)]
    pub entries: Vec<WireCommandEntry>,
}

/// One composer `/` catalog entry.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireCommandEntry {
    pub id: String,
    pub trigger_name: String,
    #[serde(default)]
    pub description: String,
    pub kind: String,
    #[serde(default)]
    pub instant: bool,
}

/// `history.batch` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireHistoryBatch {
    pub cursor: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub messages: Vec<WireMessage>,
}

/// `live.started` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireLiveStarted {
    pub attempt: String,
    pub turn: u32,
    pub step: u32,
}

/// `live.delta` / `live.reset` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireLiveChunk {
    pub attempt: String,
    pub block_id: String,
    pub kind: String,
    pub text: String,
}

/// `live.ended` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireLiveEnded {
    pub attempt: String,
    #[serde(default)]
    pub committed: bool,
    #[serde(default)]
    pub committed_seq: Option<i64>,
}

/// `run_phase` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireRunPhase {
    pub running: bool,
}

/// `history.reset` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireHistoryReset {
    #[serde(default)]
    pub reason: String,
}

/// `session.upserted` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireSessionUpserted {
    pub session: WireSessionSummary,
}

/// `queue.changed` payload.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireQueueChanged {
    #[serde(default)]
    pub entries: Vec<WireQueuedItem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn initialize(capabilities: &[&str]) -> Initialize {
        Initialize {
            protocol_version: PROTOCOL_VERSION,
            server_version: "1.0.0".into(),
            product: "test".into(),
            display_name: "Test".into(),
            projection: "whalerein/test/v1".into(),
            profile: "default".into(),
            profile_id: "profile-1".into(),
            profile_dir: PathBuf::from("/tmp/profile"),
            home_dir: PathBuf::from("/tmp/product"),
            incarnation_id: "inc-1".into(),
            capabilities: capabilities.iter().map(|s| (*s).to_owned()).collect(),
            features: Features {
                live_text: true,
                live_reasoning: true,
                tool_activity: true,
                conversation_notices: true,
                attachments: true,
            },
            product_version: Some("0.1.0".into()),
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

    #[test]
    fn normalized_messages_map_into_hub_history_messages() {
        let wire: WireMessage = serde_json::from_value(serde_json::json!({
            "message_id": "m1",
            "role": "user",
            "authored_at_unix_ms": 7,
            "text": "fixture",
            "delivery_id": "d1",
            "blocks": [{"type": "text", "text": "fixture"}],
            "future_field": {"ignored": true},
        }))
        .unwrap();
        let message: HistoryMessage = wire.into();
        assert_eq!(message.message_id, "m1");
        assert_eq!(message.authored_at_unix_ms, 7);
        assert_eq!(message.delivery_id.as_deref(), Some("d1"));
        assert_eq!(message.blocks.len(), 1);
    }

    #[test]
    fn wire_delivery_id_survives_app_server_normalization() {
        // RFC v1 `Message.delivery_id` is the submission identity Core uses to
        // reconcile optimistic/outbox sends. It must survive the adapter's
        // WireMessage -> Hub HistoryMessage normalization, not be flattened
        // away. Serialization checks the shared Hub shape without depending on
        // a Hub field that did not exist before the fix.
        let user: WireMessage = serde_json::from_value(serde_json::json!({
            "message_id": "m1",
            "role": "user",
            "authored_at_unix_ms": 7,
            "text": "fixture",
            "delivery_id": "d1",
        }))
        .unwrap();
        let user: HistoryMessage = user.into();
        let normalized = serde_json::to_value(&user).unwrap();
        assert_eq!(
            normalized
                .get("delivery_id")
                .and_then(serde_json::Value::as_str),
            Some("d1"),
            "RFC v1 delivery_id must survive adapter normalization: {normalized}"
        );

        // A present delivery_id is preserved on the adapter's history row even
        // for non-user roles; Hub decides whether to project it to clients.
        let assistant: WireMessage = serde_json::from_value(serde_json::json!({
            "message_id": "m2",
            "role": "assistant",
            "authored_at_unix_ms": 8,
            "text": "answer",
            "delivery_id": "a1",
        }))
        .unwrap();
        let assistant: HistoryMessage = assistant.into();
        let normalized = serde_json::to_value(&assistant).unwrap();
        assert_eq!(
            normalized
                .get("delivery_id")
                .and_then(serde_json::Value::as_str),
            Some("a1")
        );

        // Missing and explicit-null wire delivery_id stay absent/None.
        for value in [
            serde_json::json!({
                "message_id": "m3",
                "role": "user",
                "authored_at_unix_ms": 9,
                "text": "no delivery",
            }),
            serde_json::json!({
                "message_id": "m4",
                "role": "user",
                "authored_at_unix_ms": 10,
                "text": "null delivery",
                "delivery_id": null,
            }),
        ] {
            let wire: WireMessage = serde_json::from_value(value).unwrap();
            let message: HistoryMessage = wire.into();
            let normalized = serde_json::to_value(&message).unwrap();
            assert!(
                normalized
                    .get("delivery_id")
                    .is_none_or(serde_json::Value::is_null),
                "missing delivery_id must stay absent: {normalized}"
            );
        }
    }

    #[test]
    fn command_catalog_entries_decode_from_the_rfc_shape() {
        let list: WireCommandList = serde_json::from_value(serde_json::json!({
            "entries": [
                {"id": "command:compact", "triggerName": "compact",
                 "description": "Compact the conversation", "kind": "command", "instant": true},
                {"id": "skill:review", "triggerName": "review",
                 "description": "Review the diff", "kind": "skill", "instant": false},
            ],
        }))
        .unwrap();
        assert_eq!(list.entries.len(), 2);
        assert_eq!(list.entries[0].trigger_name, "compact");
        assert!(list.entries[0].instant);
        assert_eq!(list.entries[1].kind, "skill");
        assert!(!list.entries[1].instant);
        assert_eq!(list.entries[1].description, "Review the diff");

        // An empty catalog is a valid successful result.
        let empty: WireCommandList =
            serde_json::from_value(serde_json::json!({"entries": []})).unwrap();
        assert!(empty.entries.is_empty());
        let absent: WireCommandList = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(absent.entries.is_empty());
    }

    #[test]
    fn handshake_requires_the_rfc_identity_members() {
        let complete = serde_json::json!({
            "protocol_version": 1,
            "server_version": "0.1.0",
            "product": "test",
            "display_name": "Test",
            "projection": "whalerein/test/v1",
            "profile": "default",
            "profile_id": "profile-1",
            "profile_dir": "/tmp/profile",
            "home_dir": "/tmp/product",
            "incarnation_id": "inc",
            "capabilities": [],
            "features": {
                "live_text": false, "live_reasoning": false, "tool_activity": false,
                "conversation_notices": false, "attachments": false,
            },
        });
        let hello: Initialize = serde_json::from_value(complete.clone()).unwrap();
        assert_eq!(hello.home_dir, PathBuf::from("/tmp/product"));
        assert!(hello.product_version.is_none());

        // A pre-v1 payload with the old home member is not a valid handshake.
        let mut stale = complete.clone();
        stale.as_object_mut().unwrap().remove("product");
        stale.as_object_mut().unwrap().remove("home_dir");
        stale["dsh_home"] = serde_json::json!("/tmp/product");
        assert!(serde_json::from_value::<Initialize>(stale).is_err());
    }
}
