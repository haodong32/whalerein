//! Wire types for the local bridge channel and the DSH Web API.
//!
//! The bridge protocol is private to WhaleRein Hub and its bundled thin plugin.
//! It is versioned independently of DSH so an installed package and a live
//! process can disagree without guessing.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use whalerein_hub::{OperationKind, RejectCode};

// The protocol version is generated from the bundled plugin manifest.
include!(concat!(env!("OUT_DIR"), "/bridge_protocol.rs"));
/// Version of the bundled plugin package.
pub const BRIDGE_VERSION: &str = crate::paths::BUNDLE_VERSION;
/// Domain separator for bridge HMACs.
pub const BRIDGE_HMAC_DOMAIN: &str = "whalerein-hub/dsh-bridge/v1";
/// Largest frame accepted from the local channel.
pub const MAX_CHANNEL_FRAME: usize = 256 * 1024;

/// A feature the live plugin verified inside DSH.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeFeature {
    SessionList,
    SessionEvents,
    SessionState,
    SessionFollow,
    SessionPrompt,
    SessionCancel,
    SessionFork,
    SessionModelCatalog,
    SessionSelectModel,
    SessionUpdateQueue,
    SessionWait,
    QuestionAnswer,
    ApprovalWaterfall,
    Attachments,
}

impl BridgeFeature {
    pub const ALL: [Self; 14] = [
        Self::SessionList,
        Self::SessionEvents,
        Self::SessionState,
        Self::SessionFollow,
        Self::SessionPrompt,
        Self::SessionCancel,
        Self::SessionFork,
        Self::SessionModelCatalog,
        Self::SessionSelectModel,
        Self::SessionUpdateQueue,
        Self::SessionWait,
        Self::QuestionAnswer,
        Self::ApprovalWaterfall,
        Self::Attachments,
    ];

    /// Operations advertised only after the live plugin proved the native
    /// service exists. A missing feature never degrades into another operation.
    pub fn operations(self) -> &'static [OperationKind] {
        use OperationKind::*;
        match self {
            Self::SessionList => &[ListSessions],
            Self::SessionEvents => &[ReadHistory],
            Self::SessionState => &[ReadState],
            Self::SessionFollow => &[Watch],
            Self::SessionPrompt => &[Send],
            Self::SessionCancel => &[Interrupt],
            Self::SessionFork => &[Fork],
            Self::SessionModelCatalog => &[ListModels],
            Self::SessionSelectModel => &[SetModel],
            Self::SessionUpdateQueue => &[QueueList, QueueEdit, QueueRemove, QueuePromote],
            Self::SessionWait => &[],
            Self::QuestionAnswer => &[AnswerQuestion],
            Self::ApprovalWaterfall => &[Approve],
            Self::Attachments => &[AttachmentOpen, AttachmentPull, AttachmentClose],
        }
    }

    /// Inventory is the minimum a connection must prove before it can attach.
    pub fn required_for_attach(self) -> bool {
        matches!(self, Self::SessionList)
    }
}

pub fn capability_set(features: &BTreeSet<BridgeFeature>) -> whalerein_hub::CapabilitySet {
    let mut capabilities = whalerein_hub::CapabilitySet::new();
    for feature in features {
        for operation in feature.operations() {
            capabilities.insert(operation.clone());
        }
    }
    if features.contains(&BridgeFeature::SessionPrompt) {
        capabilities.insert(OperationKind::CreateSession);
    }
    capabilities
}

// ---------------------------------------------------------------------------
// Local bridge channel
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelRequest {
    Hello {
        protocol: u32,
        hub_id: String,
        nonce: String,
        mac: String,
    },
    Request {
        id: u64,
        #[serde(flatten)]
        op: ChannelOp,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ChannelOp {
    WebPeer,
    ApprovalsList,
    ApprovalsDecide {
        native_id: String,
        native_guard: String,
        version: i64,
        decision: DecisionWire,
    },
    SubscribeApprovals,
    AttachmentOpen {
        attachment: String,
    },
    AttachmentPull {
        handle: String,
        offset: u64,
        length: u32,
    },
    AttachmentClose {
        handle: String,
        cancel: bool,
    },
    Revoke,
    Ping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionWire {
    Approve,
    Reject,
}

impl From<whalerein_hub::Decision> for DecisionWire {
    fn from(value: whalerein_hub::Decision) -> Self {
        match value {
            whalerein_hub::Decision::Approve => Self::Approve,
            whalerein_hub::Decision::Reject => Self::Reject,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelMessage {
    HelloOk {
        protocol: u32,
        server_mac: String,
        registration_id: String,
        instance_id: String,
        profile: String,
        bridge_version: String,
        dsh_version: String,
        pid: u32,
        started_at_unix_ms: i64,
        features: Vec<BridgeFeature>,
        /// True when this hello established first enrollment.
        enrolled: bool,
    },
    HealthOk {
        build_id: String,
        ready: bool,
        server_mac: String,
    },
    Response {
        id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ChannelError>,
    },
    Event {
        event: ChannelEvent,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ChannelEvent {
    ApprovalRequested { request: ApprovalNotice },
    ApprovalResolved { native_id: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChannelError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebPeer {
    /// Fresh authenticated launch URL. Contains a process-scoped token; it is
    /// never logged, persisted or placed in a diagnostic payload.
    pub url: String,
    pub origin: String,
    pub profile: String,
    pub instance_id: String,
    pub registration_id: String,
    pub bridge_version: String,
    pub dsh_version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalNotice {
    pub native_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    pub tool_name: String,
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub native_guard: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalReceipt {
    pub native_id: String,
    pub decision: DecisionWire,
    /// `phone`, `local`, `duplicate`, `expired`, `invalid_guard` or `unknown`.
    pub winner: String,
    pub settled_at_unix_ms: i64,
    pub request_version: i64,
    pub request_guard: String,
    pub plugin_instance: String,
    /// Exact DSH `approval/asked` identity. Required before success is claimed.
    #[serde(default)]
    pub audit_id: Option<String>,
    pub receipt_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DecisionResult {
    /// This exact phone decision settled the live waterfall.
    Confirmed { receipt: ApprovalReceipt },
    /// The request was already settled by another actor.
    AlreadyResolved { receipt: ApprovalReceipt },
    /// The request expired before any phone decision arrived.
    Expired { receipt: ApprovalReceipt },
    /// The presented guard/version no longer names the live request.
    GuardChanged { receipt: ApprovalReceipt },
    /// The plugin cannot prove what happened.
    Unknown { detail: String },
}

/// Map a completed decision result onto the Host outcome vocabulary. Only a
/// `Confirmed` receipt naming this exact decision may claim success.
pub fn decision_outcome(result: DecisionResult) -> whalerein_hub::ExecutionOutcome {
    use whalerein_hub::{ExecutionOutcome, Receipt, RejectCode};
    match result {
        DecisionResult::Confirmed { receipt } => ExecutionOutcome::Confirmed(Receipt {
            native_receipt: receipt.receipt_id,
        }),
        DecisionResult::AlreadyResolved { receipt } => ExecutionOutcome::Rejected {
            code: match receipt.winner.as_str() {
                "expired" => RejectCode::Expired,
                _ => RejectCode::Conflict,
            },
            detail: format!("approval was already settled by {}", receipt.winner),
        },
        DecisionResult::Expired { .. } => ExecutionOutcome::Rejected {
            code: RejectCode::Expired,
            detail: "approval expired before the phone decision".into(),
        },
        DecisionResult::GuardChanged { .. } => ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            detail: "approval guard or version no longer matches the live request".into(),
        },
        DecisionResult::Unknown { detail } => ExecutionOutcome::Unknown { detail },
    }
}

pub fn reject(code: RejectCode, detail: impl Into<String>) -> whalerein_hub::ExecutionOutcome {
    whalerein_hub::ExecutionOutcome::Rejected {
        code,
        detail: detail.into(),
    }
}

// ---------------------------------------------------------------------------
// DSH Web API wire helpers
// ---------------------------------------------------------------------------

/// One unary Connection RPC request envelope.
#[derive(Clone, Debug, Serialize)]
pub struct RpcRequest<'a> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(rename = "rpcId")]
    pub rpc_id: String,
    pub method: &'a str,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RpcResponse {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "rpcId")]
    pub rpc_id: String,
    pub result: RpcResult,
}

/// The Host envelope carries `{"ok":true,"value":...}` or
/// `{"ok":false,"error":{...}}`.
#[derive(Clone, Debug)]
pub enum RpcResult {
    Ok { value: serde_json::Value },
    Err { error: RpcError },
}

impl<'de> Deserialize<'de> for RpcResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("rpc result must be an object"))?;
        match object.get("ok").and_then(|ok| ok.as_bool()) {
            Some(true) => Ok(Self::Ok {
                value: object
                    .get("value")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            }),
            Some(false) => {
                let error = object
                    .get("error")
                    .cloned()
                    .ok_or_else(|| serde::de::Error::custom("rpc failure has no error"))?;
                let error = serde_json::from_value(error).map_err(serde::de::Error::custom)?;
                Ok(Self::Err { error })
            }
            None => Err(serde::de::Error::custom("rpc result has no boolean ok")),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub details: serde_json::Value,
}

/// Session list row from `session/list`.
#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionSummary {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: i64,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub blank: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(rename = "parentSessionId", default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub projections: Option<WireProjectionHints>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireProjectionHints {
    #[serde(default)]
    pub values: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionList {
    pub items: Vec<WireSessionSummary>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub time: i64,
    #[serde(default)]
    pub data: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireRecord {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub event: Option<WireSessionEvent>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireEventsPage {
    #[serde(default)]
    pub records: Vec<WireRecord>,
    #[serde(rename = "hasMore", default)]
    pub has_more: bool,
    #[serde(default)]
    pub cursor: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSessionState {
    #[serde(default)]
    pub cursor: i64,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub queue: Option<Vec<WireQueuedItem>>,
    #[serde(rename = "pendingInput", default)]
    pub pending_input: Vec<String>,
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
pub struct WireProjection {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub values: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModelCatalog {
    #[serde(default)]
    pub default: Option<WireModelSelection>,
    #[serde(default)]
    pub groups: Vec<WireModelGroup>,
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
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireModelSelection {
    pub provider: String,
    pub model: String,
    #[serde(rename = "reasoningEffort", default)]
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireQuestionProjection {
    #[serde(default)]
    pub active: Vec<WirePendingQuestion>,
    #[serde(default)]
    pub settled: Vec<WireSettledQuestion>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WirePendingQuestion {
    #[serde(rename = "callId")]
    pub call_id: String,
    #[serde(default)]
    pub questions: Vec<WireQuestionItem>,
    #[serde(default)]
    pub state: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireQuestionItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub options: Vec<WireQuestionOption>,
    #[serde(rename = "multiSelect", default)]
    pub multi_select: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireQuestionOption {
    #[serde(default)]
    pub label: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireSettledQuestion {
    #[serde(rename = "callId")]
    pub call_id: String,
    #[serde(default)]
    pub answers: Vec<WireAnswerItem>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WireAnswerItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireAnswer {
    pub answers: Vec<WireAnswerItemOut>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireAnswerItemOut {
    pub id: String,
    pub selected: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_waterfall_is_the_only_approve_feature() {
        let feature = BridgeFeature::ApprovalWaterfall;
        assert_eq!(feature.operations(), &[OperationKind::Approve]);
        assert!(!feature.required_for_attach());
    }

    #[test]
    fn only_a_phone_receipt_confirms() {
        let receipt = ApprovalReceipt {
            native_id: "n1".into(),
            decision: DecisionWire::Approve,
            winner: "phone".into(),
            settled_at_unix_ms: 1,
            request_version: 1,
            request_guard: "g".into(),
            plugin_instance: "i".into(),
            audit_id: Some("a1".into()),
            receipt_id: "r1".into(),
        };
        let confirmed = decision_outcome(DecisionResult::Confirmed {
            receipt: receipt.clone(),
        });
        assert!(confirmed.is_confirmed());

        let local = decision_outcome(DecisionResult::AlreadyResolved { receipt });
        match local {
            whalerein_hub::ExecutionOutcome::Rejected { code, .. } => {
                assert_eq!(code, RejectCode::Conflict);
            }
            other => panic!("unexpected {other:?}"),
        }

        assert!(decision_outcome(DecisionResult::Unknown {
            detail: "crash".into()
        })
        .is_unknown());
    }

    #[test]
    fn capability_mapping_never_advertises_wait() {
        let features = BTreeSet::from([BridgeFeature::SessionWait]);
        assert!(!capability_set(&features).contains(&OperationKind::Send));
    }
}
