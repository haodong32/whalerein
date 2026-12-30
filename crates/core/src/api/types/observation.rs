//! Pending commands, queues, questions, observation events, and cancellation types.

use serde::{Deserialize, Serialize};

use super::{enum_label, hex_bytes, OnlineStatus, QuestionPhase};

/// Durable routing and identity for a command that may need result recovery.
/// Contains no message content, tool arguments, credentials, or channel keys.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingCommand {
    pub access_url: String,
    pub host_fingerprint: String,
    pub request_id: String,
    pub command_id: String,
    pub host_id: String,
    pub device_id: String,
    pub status: OnlineStatus,
}

/// State-only observation returned by a native-backed session wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitObservation {
    pub session_id: String,
    pub reason: WaitReason,
    pub state: WaitState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Idle,
    InputRequired,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitState {
    pub active: bool,
    pub running: bool,
    pub queue_available: bool,
    pub pending_input: Vec<WaitInput>,
}

/// Evidenced pending-input kinds shared by wait and send follow-up. They are
/// informational and never answer an approval or question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Approval,
    Question,
    Other,
}

/// Existing wait vocabulary; kept as an alias of [`InputKind`].
pub type WaitInput = InputKind;

/// An online observation; queue contents are not cached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingQueue {
    pub session_id: String,
    pub available: bool,
    pub running: bool,
    pub items: Vec<PendingQueueItem>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingQueueItem {
    pub item_id: String,
    pub placement: String,
    pub delivery_id: Option<String>,
    pub blocks: Vec<PendingQueueBlock>,
    pub actions: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PendingQueueBlock {
    Text {
        text: String,
    },
    Attachment {
        media_type: String,
        name: String,
        size: u64,
        available: bool,
    },
    Unavailable,
}
impl From<whalerein_proto::PendingQueue> for PendingQueue {
    fn from(value: whalerein_proto::PendingQueue) -> Self {
        use whalerein_proto::content_block::Content;
        Self {
            session_id: value.session_id,
            available: value.available,
            running: value.running,
            items: value
                .items
                .into_iter()
                .map(|item| PendingQueueItem {
                    item_id: item.item_id,
                    placement: enum_label::<whalerein_proto::QueuePlacement>(
                        item.placement,
                        |placement| placement.as_str_name(),
                    ),
                    delivery_id: if item.delivery_id.is_empty() {
                        None
                    } else {
                        Some(item.delivery_id)
                    },
                    blocks: item
                        .blocks
                        .into_iter()
                        .map(|block| match block.content {
                            Some(Content::Text(text)) => {
                                PendingQueueBlock::Text { text: text.text }
                            }
                            Some(Content::Attachment(attachment)) => {
                                PendingQueueBlock::Attachment {
                                    media_type: attachment.media_type,
                                    name: attachment.name,
                                    size: attachment.size,
                                    available: attachment.available,
                                }
                            }
                            _ => PendingQueueBlock::Unavailable,
                        })
                        .collect(),
                    actions: item
                        .actions
                        .into_iter()
                        .filter_map(|action| whalerein_proto::QueueAction::try_from(action).ok())
                        .map(|action| action.as_str_name().to_owned())
                        .collect(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingQueueAction {
    Edit,
    Remove,
    Promote,
}
impl From<PendingQueueAction> for whalerein_proto::QueueAction {
    fn from(value: PendingQueueAction) -> Self {
        match value {
            PendingQueueAction::Edit => Self::Edit,
            PendingQueueAction::Remove => Self::Remove,
            PendingQueueAction::Promote => Self::Promote,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOptionInfo {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionSubjectInfo {
    pub name: String,
    pub icon: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionDisplayInfo {
    pub question: Option<std::collections::HashMap<String, String>>,
    pub detail: Option<std::collections::HashMap<String, String>>,
    pub approve: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionIntentInfo {
    pub kind: String,
    pub approve: String,
    pub reject: Option<String>,
    pub always: Option<String>,
    pub call_id: Option<String>,
    pub subject: Option<QuestionSubjectInfo>,
    pub display: Option<QuestionDisplayInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionItemInfo {
    pub id: String,
    pub question: String,
    pub detail: Option<String>,
    pub header: Option<String>,
    pub options: Vec<QuestionOptionInfo>,
    pub multi_select: bool,
    pub intent: Option<QuestionIntentInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub id: String,
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionBatchInfo {
    pub session_id: String,
    pub batch_id: String,
    pub source_epoch: String,
    pub version: u64,
    #[serde(with = "hex_bytes")]
    pub digest: Vec<u8>,
    pub phase: String,
    pub questions: Vec<QuestionItemInfo>,
    pub answerable: bool,
    pub content_unavailable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPageInfo {
    pub batches: Vec<QuestionBatchInfo>,
    pub next_cursor: String,
    /// Stamp of the complete inventory this page was derived from. Present on
    /// the new contract; a missing stamp never establishes a current view.
    pub stamp: Option<QuestionStamp>,
    /// True only on the final page of the same stamped inventory.
    pub complete: bool,
    /// Encoded wire size of this page (including its stamp, cursor and batches
    /// but excluding the outer HostResult envelope). Core charges the complete
    /// staged collection against the existing logical-envelope budget.
    pub encoded_bytes: usize,
}

/// Which facets one session observation should deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationInterests {
    pub conversation: bool,
    pub questions: bool,
    #[serde(default)]
    pub(crate) recent_page: Option<(u32, u32)>,
}

impl ObservationInterests {
    pub fn conversation() -> Self {
        Self {
            conversation: true,
            recent_page: None,
            questions: false,
        }
    }

    pub fn questions() -> Self {
        Self {
            conversation: false,
            recent_page: None,
            questions: true,
        }
    }

    pub fn both() -> Self {
        Self {
            conversation: true,
            recent_page: None,
            questions: true,
        }
    }

    /// Establish a bounded recent history position while attaching the live observer.
    pub fn with_recent_history(mut self, max_messages: u32, max_bytes: u32) -> Self {
        self.recent_page = Some((max_messages, max_bytes));
        self
    }

    /// Observe a bounded recent conversation and Questions.
    pub fn paged_conversation(max_messages: u32, max_bytes: u32) -> Self {
        Self::both().with_recent_history(max_messages, max_bytes)
    }

    pub fn is_empty(&self) -> bool {
        !self.conversation && !self.questions
    }
}

impl From<ObservationInterests> for whalerein_proto::ObservationInterests {
    fn from(value: ObservationInterests) -> Self {
        Self {
            conversation: value.conversation,
            questions: value.questions,
        }
    }
}

/// Source observation epoch plus monotonic normalized-inventory revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionStamp {
    pub observation_epoch: String,
    pub revision: u64,
}

impl From<whalerein_proto::QuestionStamp> for QuestionStamp {
    fn from(value: whalerein_proto::QuestionStamp) -> Self {
        Self {
            observation_epoch: value.observation_epoch,
            revision: value.revision,
        }
    }
}

impl From<QuestionStamp> for whalerein_proto::QuestionStamp {
    fn from(value: QuestionStamp) -> Self {
        Self {
            observation_epoch: value.observation_epoch,
            revision: value.revision,
        }
    }
}

/// Readiness of the question facet. Only `Current` can establish an empty
/// pending collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionFreshness {
    Loading,
    Current,
    Stale,
    Unavailable,
    Unsupported,
}

/// Core-owned question facet state delivered by one observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionView {
    pub freshness: QuestionFreshness,
    pub stamp: Option<QuestionStamp>,
    pub batches: Vec<QuestionBatchInfo>,
    /// Stable failure code, never question content.
    pub error: Option<String>,
}

impl QuestionView {
    pub fn loading() -> Self {
        Self {
            freshness: QuestionFreshness::Loading,
            stamp: None,
            batches: Vec::new(),
            error: None,
        }
    }

    pub fn current(stamp: QuestionStamp, batches: Vec<QuestionBatchInfo>) -> Self {
        Self {
            freshness: QuestionFreshness::Current,
            stamp: Some(stamp),
            batches,
            error: None,
        }
    }

    pub fn stale(
        stamp: Option<QuestionStamp>,
        batches: Vec<QuestionBatchInfo>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            freshness: QuestionFreshness::Stale,
            stamp,
            batches,
            error: Some(error.into()),
        }
    }

    pub fn unavailable(
        stamp: Option<QuestionStamp>,
        batches: Vec<QuestionBatchInfo>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            freshness: QuestionFreshness::Unavailable,
            stamp,
            batches,
            error: Some(error.into()),
        }
    }

    pub fn unsupported(error: impl Into<String>) -> Self {
        Self {
            freshness: QuestionFreshness::Unsupported,
            stamp: None,
            batches: Vec::new(),
            error: Some(error.into()),
        }
    }
}

/// One producer-scoped observation event.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    pub session: crate::session::SessionKey,
    pub observation_id: String,
    pub generation: u64,
    /// Core delivery ordinal for a conversation update that names one
    /// (`preview`, `message`, `attempt_ended`). Internal metadata only; it is
    /// never serialized into user-visible output.
    pub delivery: Option<u64>,
    /// Tokenized stream/block/sequence range for a delivered preview. Present
    /// only when a live frame names an increment; internal metadata like
    /// `delivery`, never serialized into user-visible output.
    pub preview_range: Option<crate::observation::bench::FrameRange>,
    pub payload: SessionEventPayload,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEventPayload {
    Conversation(crate::conversation::ViewUpdate),
    Questions(QuestionView),
    HistorySnapshot(HistorySnapshot),
    HistoryUnavailable { code: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySnapshot {
    pub page: crate::history::HistoryPage,
    pub continuity: HistoryContinuity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryContinuity {
    /// Core verified continuity from the previous range in this observation.
    Continuous,
    /// Install this window atomically. Includes the first delivered range.
    Replacement,
}

impl From<whalerein_proto::QuestionBatch> for QuestionBatchInfo {
    fn from(value: whalerein_proto::QuestionBatch) -> Self {
        Self {
            session_id: value.session_id,
            batch_id: value.batch_id,
            source_epoch: value.source_epoch,
            version: value.version,
            digest: value.digest,
            phase: enum_label::<whalerein_proto::QuestionPhase>(value.phase, |phase| {
                phase.as_str_name()
            }),
            questions: value
                .questions
                .into_iter()
                .map(|item| QuestionItemInfo {
                    id: item.id,
                    question: item.question,
                    detail: item.detail,
                    header: item.header,
                    options: item
                        .options
                        .into_iter()
                        .map(|option| QuestionOptionInfo {
                            label: option.label,
                            description: option.description,
                        })
                        .collect(),
                    multi_select: item.multi_select,
                    intent: item.intent.map(|intent| QuestionIntentInfo {
                        kind: intent.kind,
                        approve: intent.approve,
                        reject: intent.reject,
                        always: intent.always,
                        call_id: intent.call_id,
                        subject: intent.subject.map(|subject| QuestionSubjectInfo {
                            name: subject.name,
                            icon: subject.icon,
                        }),
                        display: intent.display.map(|display| QuestionDisplayInfo {
                            question: display.question.map(|value| value.translations),
                            detail: display.detail.map(|value| value.translations),
                            approve: display.approve.map(|value| value.translations),
                        }),
                    }),
                })
                .collect(),
            answerable: value.answerable,
            content_unavailable: value.content_unavailable,
        }
    }
}

impl QuestionBatchInfo {
    /// Typed phase for client validation. An unknown wire label stays `None`
    /// so a newer Host cannot be silently treated as answerable.
    pub fn phase_value(&self) -> Option<QuestionPhase> {
        QuestionPhase::parse(&self.phase)
    }
}

/// Shared cancellation flag for one observation or command task.
///
/// The flag is cloneable and visible to every task the caller started; the
/// internal notification wakes an idle observation so cancellation does not
/// wait for the next refresh tick.
#[derive(Debug, Clone, Default)]
pub struct Cancellation(std::sync::Arc<CancellationState>);

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0
            .cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether two handles refer to the same cancellation operation. Clones
    /// share the underlying state; a new transfer gets a distinct handle.
    pub fn same(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.0.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[cfg(test)]
mod type_projection_tests {
    use super::super::*;

    #[test]
    fn delivery_and_question_labels_round_trip() {
        for (mode, label) in [
            (DeliveryMode::StartIfIdle, "START_IF_IDLE"),
            (DeliveryMode::EnqueueAfterRun, "ENQUEUE_AFTER_RUN"),
            (DeliveryMode::Steer, "STEER"),
        ] {
            assert_eq!(mode.as_str_name(), label);
        }
        for (phase, label) in [
            (QuestionPhase::Open, "QUESTION_OPEN"),
            (QuestionPhase::Continued, "QUESTION_CONTINUED"),
            (QuestionPhase::Settled, "QUESTION_SETTLED"),
            (QuestionPhase::ReplyQueued, "QUESTION_REPLY_QUEUED"),
        ] {
            assert_eq!(QuestionPhase::parse(label), Some(phase));
            assert_eq!(phase.as_str(), label);
        }
        assert_eq!(QuestionPhase::parse("QUESTION_UNKNOWN"), None);
        assert_eq!(QuestionPhase::Open.receipt_phase(), "QUESTION_SETTLED");
        for phase in [
            QuestionPhase::Continued,
            QuestionPhase::Settled,
            QuestionPhase::ReplyQueued,
        ] {
            assert_eq!(phase.receipt_phase(), "QUESTION_REPLY_QUEUED");
        }
    }

    #[test]
    fn host_capabilities_and_source_availability_project_wire_values() {
        let capabilities = HostCapabilities::from(whalerein_proto::HostCapabilities {
            model_catalog: true,
            model_read: false,
            ..Default::default()
        });
        assert!(capabilities.model_catalog);
        assert!(!capabilities.model_read);

        for (availability, label) in [
            (SourceAvailability::Unspecified, "unspecified"),
            (SourceAvailability::Online, "online"),
            (SourceAvailability::Offline, "offline"),
            (SourceAvailability::Stale, "stale"),
        ] {
            assert_eq!(availability.as_str(), label);
        }
        assert_eq!(
            SourceAvailability::from(whalerein_proto::SourceAvailability::SourceStale),
            SourceAvailability::Stale
        );
        assert_eq!(
            SourceAvailability::from(whalerein_proto::SourceAvailability::Unspecified),
            SourceAvailability::Unspecified
        );
    }

    fn source(agent_id: &str, name: &str) -> SourceInstance {
        SourceInstance {
            agent_id: agent_id.into(),
            name: name.into(),
            product: "dsh".into(),
            profile: String::new(),
            status: "ready".into(),
            conflict: false,
            sessions: 0,
            clients: 0,
            last_seen_unix_ms: 0,
            current_instance_id: None,
            availability: SourceAvailability::Online,
            capabilities: SessionCapabilities::default(),
            checked: true,
            store_scope: String::new(),
        }
    }

    #[test]
    fn source_resolution_reports_absent_and_ambiguous_agents() {
        let catalog = SourceCatalog {
            instances: vec![source("agent-1", "same"), source("agent-2", "same")],
            ..Default::default()
        };
        assert_eq!(
            catalog.resolve_agent("agent-1").unwrap().agent_id,
            "agent-1"
        );
        let ambiguous = catalog.resolve_agent("same").unwrap_err();
        assert_eq!(ambiguous.code(), "selection_required");
        assert!(
            matches!(&ambiguous, crate::CoreError::SelectionRequired { candidates }
                if candidates == "agent-1, agent-2"),
            "{ambiguous:?}"
        );
        let many = SourceCatalog {
            instances: (1..=5)
                .map(|index| source(&format!("agent-{index}"), "same"))
                .collect(),
            ..Default::default()
        }
        .resolve_agent("same")
        .unwrap_err();
        assert!(
            matches!(&many, crate::CoreError::SelectionRequired { candidates }
                if candidates == "agent-1, agent-2, agent-3, agent-4"),
            "{many:?}"
        );
        let unique = SourceCatalog {
            instances: vec![source("agent-1", "unique")],
            ..Default::default()
        };
        assert_eq!(unique.resolve_agent("unique").unwrap().agent_id, "agent-1");
        assert!(matches!(
            catalog.resolve_agent("missing"),
            Err(crate::CoreError::NotFound(_))
        ));
    }

    #[test]
    fn model_catalog_projects_groups_efforts_and_failures() {
        let catalog = ModelCatalog::from(whalerein_proto::ModelCatalog {
            default_selection: Some(whalerein_proto::ModelChoice {
                provider: "provider".into(),
                model: "default".into(),
                effort: Some("low".into()),
            }),
            groups: vec![whalerein_proto::ModelProvider {
                id: "provider".into(),
                name: "Provider".into(),
                models: vec![whalerein_proto::ModelEntry {
                    id: "model".into(),
                    name: "Model".into(),
                    efforts: vec![whalerein_proto::ModelEffort {
                        id: "low".into(),
                        name: "Low".into(),
                    }],
                    default_effort: "low".into(),
                }],
            }],
            failures: vec![whalerein_proto::ModelProviderFailure {
                id: "broken".into(),
                name: "Broken".into(),
                code: whalerein_proto::ErrorCode::Unavailable as i32,
            }],
            effect_scope: "session".into(),
            complete: true,
        });
        assert_eq!(
            catalog
                .default_selection
                .as_ref()
                .map(|choice| choice.model.as_str()),
            Some("default")
        );
        assert_eq!(catalog.groups[0].models[0].efforts[0].id, "low");
        assert_eq!(catalog.groups[0].models[0].default_effort, "low");
        assert_eq!(catalog.failures[0].code, "unavailable");
        assert_eq!(catalog.effect_scope, "session");
        assert!(catalog.complete);

        let implicit = ModelChoice {
            provider: "provider".into(),
            model: "model".into(),
            effort: None,
        };
        assert_eq!(catalog.effective_effort(&implicit), Some("low"));
        let explicit = ModelChoice {
            provider: "provider".into(),
            model: "model".into(),
            effort: Some("high".into()),
        };
        assert_eq!(catalog.effective_effort(&explicit), Some("high"));

        let fallback_model = SessionModel {
            pending: None,
            last_used: None,
            default_selection: Some(implicit.clone()),
            default_is_fallback: true,
            next: None,
            pending_known: false,
        };
        assert_eq!(fallback_model.effective_choice(), Some(&implicit));
    }

    #[test]
    fn cancellation_handles_keep_identity_through_clones() {
        let first = Cancellation::new();
        let clone = first.clone();
        let second = Cancellation::new();
        assert!(first.same(&clone));
        assert!(!first.same(&second));
        clone.cancel();
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
    }

    #[test]
    fn pending_queue_projects_each_block_kind() {
        let queue = PendingQueue::from(whalerein_proto::PendingQueue {
            session_id: "session-1".into(),
            available: true,
            running: false,
            items: vec![whalerein_proto::PendingQueueItem {
                item_id: "item-1".into(),
                placement: whalerein_proto::QueuePlacement::Queued as i32,
                delivery_id: "delivery-1".into(),
                blocks: vec![
                    whalerein_proto::ContentBlock {
                        block_id: "text".into(),
                        content: Some(whalerein_proto::content_block::Content::Text(
                            whalerein_proto::TextContent {
                                text: "hello".into(),
                            },
                        )),
                    },
                    whalerein_proto::ContentBlock {
                        block_id: "attachment".into(),
                        content: Some(whalerein_proto::content_block::Content::Attachment(
                            whalerein_proto::AttachmentContent {
                                media_type: "image/png".into(),
                                name: "photo.png".into(),
                                size: 3,
                                available: true,
                                attachment_ref: "attachment-1".into(),
                                cache_key: String::new(),
                                width: 0,
                                height: 0,
                            },
                        )),
                    },
                    whalerein_proto::ContentBlock {
                        block_id: "notice".into(),
                        content: Some(whalerein_proto::content_block::Content::Notice(
                            whalerein_proto::NoticeContent::default(),
                        )),
                    },
                ],
                actions: vec![whalerein_proto::QueueAction::Remove as i32],
            }],
        });
        assert_eq!(queue.session_id, "session-1");
        assert_eq!(queue.items[0].delivery_id.as_deref(), Some("delivery-1"));
        assert_eq!(queue.items[0].placement, "QUEUED");
        assert_eq!(queue.items[0].actions, vec!["REMOVE".to_owned()]);
        assert!(matches!(
            queue.items[0].blocks[0],
            PendingQueueBlock::Text { ref text } if text == "hello"
        ));
        assert!(matches!(
            queue.items[0].blocks[1],
            PendingQueueBlock::Attachment { size: 3, .. }
        ));
        assert!(matches!(
            queue.items[0].blocks[2],
            PendingQueueBlock::Unavailable
        ));

        for (action, wire) in [
            (PendingQueueAction::Edit, whalerein_proto::QueueAction::Edit),
            (
                PendingQueueAction::Remove,
                whalerein_proto::QueueAction::Remove,
            ),
            (
                PendingQueueAction::Promote,
                whalerein_proto::QueueAction::Promote,
            ),
        ] {
            assert_eq!(whalerein_proto::QueueAction::from(action), wire);
        }
    }

    #[test]
    fn question_batch_projects_intent_subject_and_translations() {
        let batch = QuestionBatchInfo::from(whalerein_proto::QuestionBatch {
            session_id: "session-1".into(),
            batch_id: "batch-1".into(),
            source_epoch: "epoch".into(),
            version: 2,
            digest: vec![1, 2],
            phase: whalerein_proto::QuestionPhase::QuestionOpen as i32,
            questions: vec![whalerein_proto::QuestionItem {
                id: "question-1".into(),
                question: "Proceed?".into(),
                detail: Some("detail".into()),
                header: Some("Confirm".into()),
                options: vec![whalerein_proto::QuestionOption {
                    label: "yes".into(),
                    description: Some("continue".into()),
                }],
                multi_select: false,
                intent: Some(whalerein_proto::QuestionIntent {
                    kind: "approval".into(),
                    approve: "Approve".into(),
                    reject: Some("Reject".into()),
                    always: None,
                    call_id: Some("call-1".into()),
                    subject: Some(whalerein_proto::QuestionSubject {
                        name: "bash".into(),
                        icon: Some("terminal".into()),
                    }),
                    display: Some(whalerein_proto::QuestionDisplay {
                        question: Some(whalerein_proto::QuestionLocalizedText {
                            translations: [("en".to_owned(), "Proceed?".to_owned())]
                                .into_iter()
                                .collect(),
                        }),
                        detail: None,
                        approve: None,
                    }),
                }),
            }],
            answerable: true,
            content_unavailable: false,
        });
        assert_eq!(batch.phase_value(), Some(QuestionPhase::Open));
        let intent = batch.questions[0].intent.as_ref().unwrap();
        assert_eq!(intent.kind, "approval");
        assert_eq!(intent.approve, "Approve");
        assert_eq!(intent.reject.as_deref(), Some("Reject"));
        assert_eq!(intent.always, None);
        assert_eq!(intent.call_id.as_deref(), Some("call-1"));
        assert_eq!(
            intent.subject.as_ref().map(|subject| subject.name.as_str()),
            Some("bash")
        );
        assert_eq!(
            intent
                .display
                .as_ref()
                .and_then(|display| display.question.as_ref())
                .map(|translations| translations.len()),
            Some(1)
        );
        assert_eq!(
            QuestionStamp::from(whalerein_proto::QuestionStamp {
                observation_epoch: "epoch".into(),
                revision: 7,
            })
            .revision,
            7
        );
    }
}
