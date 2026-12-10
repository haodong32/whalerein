//! Cross-platform business policies.
//!
//! These decisions used to be duplicated in Swift and Kotlin. They now live in
//! one place so a rule change cannot drift between platforms.

use crate::api::{
    ModelCatalog, ModelChoice, ModelEntry, ModelProvider, OnlineStatus, SessionCapabilities,
    SessionModel, SessionSummary,
};

use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::snapshot::{
    AppDeliveryChoice, AppModelCatalogView, AppModelChoiceView, AppModelEffortView,
    AppModelEntryView, AppModelProviderFailureView, AppModelProviderView, BlockPayload,
    ComposerCapabilities, DeliverySelection, EffectiveModelView, ModelPickerChoice,
    ModelPickerView, SessionRow, WorkspaceGroupView,
};

// ---------------------------------------------------------------------------
// Delivery policy
// ---------------------------------------------------------------------------

/// Capability booleans derived from one source advertisement, with a
/// deliberate fallback for peers that predate capability reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapabilityProjection {
    pub supports_queue: bool,
    pub supports_start_if_idle: bool,
    pub supports_steer: bool,
    pub interrupt: bool,
    pub approvals: bool,
    pub queue_read: bool,
    pub queue_edit: bool,
    pub queue_remove: bool,
    pub queue_promote: bool,
    pub history_page: bool,
    pub fork: bool,
    pub model_selection: bool,
    pub questions_read: bool,
    pub questions_answer: bool,
    pub attachments: bool,
    pub live_text: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
}

impl CapabilityProjection {
    /// Project one source capability report. A running source can still queue,
    /// but `start_if_idle` is only offered while it is actually idle.
    pub fn from_session(capabilities: Option<&SessionCapabilities>) -> Self {
        let Some(capabilities) = capabilities else {
            // A peer without a capability report still accepts the native
            // queue and start-if-idle send; steering must be advertised.
            return Self {
                supports_queue: true,
                supports_start_if_idle: true,
                supports_steer: false,
                interrupt: true,
                approvals: true,
                queue_read: false,
                queue_edit: false,
                queue_remove: false,
                queue_promote: false,
                history_page: true,
                fork: false,
                model_selection: false,
                questions_read: false,
                questions_answer: false,
                attachments: true,
                live_text: true,
                live_reasoning: true,
                tool_activity: true,
            };
        };
        let has = |mode: &str| {
            capabilities
                .delivery_modes
                .iter()
                .any(|value| value.eq_ignore_ascii_case(mode))
        };
        Self {
            supports_queue: has("ENQUEUE_AFTER_RUN") || has("QUEUE"),
            supports_start_if_idle: has("START_IF_IDLE"),
            supports_steer: has("STEER"),
            interrupt: capabilities.interrupt,
            approvals: capabilities.approvals,
            queue_read: capabilities.pending_queue_read,
            queue_edit: capabilities.pending_queue_edit,
            queue_remove: capabilities.pending_queue_remove,
            queue_promote: capabilities.pending_queue_steer,
            history_page: capabilities.history_page,
            fork: capabilities.session_fork,
            model_selection: capabilities.model_selection,
            questions_read: capabilities.questions_read,
            questions_answer: capabilities.questions_answer_open
                || capabilities.questions_answer_continued,
            attachments: capabilities.attachments,
            live_text: capabilities.live_text,
            live_reasoning: capabilities.live_reasoning,
            tool_activity: capabilities.tool_activity,
        }
    }

    /// Delivery choices this source offers right now.
    pub fn delivery_choices(self, running: bool) -> Vec<AppDeliveryChoice> {
        delivery_choices_for(
            self.supports_queue,
            self.supports_start_if_idle,
            self.supports_steer,
            running,
        )
    }

    /// Project the flat composer controls a shell renders.
    pub fn composer(self, running: bool) -> ComposerCapabilities {
        let choices = self.delivery_choices(running);
        ComposerCapabilities {
            can_send: !choices.is_empty(),
            can_interrupt: self.interrupt && running,
            can_approve: self.approvals,
            can_answer_questions: self.questions_read && self.questions_answer,
            can_read_queue: self.queue_read,
            can_edit_queue: self.queue_edit,
            can_remove_queue: self.queue_remove,
            can_promote_queue: self.queue_promote,
            can_fork: self.fork,
            can_select_model: self.model_selection,
            attachments: self.attachments,
            live_text: self.live_text,
            live_reasoning: self.live_reasoning,
            tool_activity: self.tool_activity,
        }
    }

    /// Delivery choices plus the current selection. A previously selected mode
    /// that the source no longer offers falls back to the new default.
    pub fn delivery_selection(
        self,
        running: bool,
        selected: Option<AppDeliveryChoice>,
    ) -> DeliverySelection {
        let choices = self.delivery_choices(running);
        let default_choice = choices.first().copied();
        let selected = selected
            .filter(|choice| choices.contains(choice))
            .or(default_choice);
        DeliverySelection {
            choices,
            default_choice,
            selected,
        }
    }
}

/// The one delivery rule both the projection and the exported helper read.
fn delivery_choices_for(
    supports_queue: bool,
    supports_start_if_idle: bool,
    supports_steer: bool,
    running: bool,
) -> Vec<AppDeliveryChoice> {
    let mut choices = Vec::new();
    if supports_queue {
        choices.push(AppDeliveryChoice::Queue);
    }
    // Start-if-idle is meaningless while a turn is already running.
    if supports_start_if_idle && !running {
        choices.push(AppDeliveryChoice::Send);
    }
    if supports_steer {
        choices.push(AppDeliveryChoice::Steer);
    }
    choices
}

/// Delivery modes a source advertises, in composer order. Exported so shells
/// never re-derive the capability rule (queue, start-if-idle, steer).
pub fn delivery_modes(
    supports_queue: bool,
    supports_start_if_idle: bool,
    supports_steer: bool,
    running: bool,
) -> Vec<&'static str> {
    delivery_choices_for(
        supports_queue,
        supports_start_if_idle,
        supports_steer,
        running,
    )
    .into_iter()
    .map(|choice| match choice {
        AppDeliveryChoice::Queue => "queue",
        AppDeliveryChoice::Send => "send",
        AppDeliveryChoice::Steer => "steer",
    })
    .collect()
}

/// Validate one requested delivery mode against the live capabilities.
pub(crate) fn resolve_delivery(
    requested: AppDeliveryChoice,
    capabilities: Option<&SessionCapabilities>,
    running: bool,
) -> AppResult<AppDeliveryChoice> {
    let projection = CapabilityProjection::from_session(capabilities);
    if projection.delivery_choices(running).contains(&requested) {
        Ok(requested)
    } else {
        Err(AppError::new(ErrorCode::Unsupported))
    }
}

// ---------------------------------------------------------------------------
// Model catalog and effective effort
// ---------------------------------------------------------------------------

/// Stable catalog identity. A picker may only submit a choice while the live
/// catalog's fingerprint still matches the one it rendered.
pub fn catalog_fingerprint(catalog: &ModelCatalog) -> String {
    catalog
        .groups
        .iter()
        .map(|provider| {
            let models = provider
                .models
                .iter()
                .map(|model| {
                    let efforts = model
                        .efforts
                        .iter()
                        .map(|effort| effort.id.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    let default = if model.default_effort.is_empty() {
                        String::new()
                    } else {
                        format!("={}", model.default_effort)
                    };
                    format!("{}[{}]{}", model.id, efforts, default)
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{}:{}", provider.id, models)
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn provider_of<'a>(catalog: &'a ModelCatalog, provider: &str) -> Option<&'a ModelProvider> {
    catalog.groups.iter().find(|group| group.id == provider)
}

fn entry_of<'a>(catalog: &'a ModelCatalog, choice: &ModelChoice) -> Option<&'a ModelEntry> {
    provider_of(catalog, &choice.provider)?
        .models
        .iter()
        .find(|model| model.id == choice.model)
}

/// Whether `choice` names a model (and, when present, an effort) the catalog
/// still contains.
pub(crate) fn is_choice_contained(catalog: &ModelCatalog, choice: &ModelChoice) -> bool {
    let Some(entry) = entry_of(catalog, choice) else {
        return false;
    };
    match choice.effort.as_deref().filter(|value| !value.is_empty()) {
        None => true,
        Some(effort) => entry.efforts.iter().any(|item| item.id == effort),
    }
}

/// Effective effort id for one choice: an explicit override, else the model's
/// catalog default. Delegates to Core so the rule exists once.
/// Resolve the effective reasoning-effort id: an explicit choice wins over the
/// model's catalog default. Exported to the shells so neither re-implements it.
pub fn resolved_effort_id(default_effort: &str, choice_effort: Option<&str>) -> Option<String> {
    if let Some(effort) = choice_effort {
        if !effort.is_empty() {
            return Some(effort.to_owned());
        }
    }
    (!default_effort.is_empty()).then(|| default_effort.to_owned())
}

/// Display name of the effective effort, falling back to the id.
pub fn resolved_effort_name(
    effort_ids: &[String],
    effort_names: &[String],
    default_effort: &str,
    choice_effort: Option<&str>,
) -> Option<String> {
    let id = resolved_effort_id(default_effort, choice_effort)?;
    Some(
        effort_ids
            .iter()
            .position(|candidate| candidate == &id)
            .and_then(|index| effort_names.get(index).cloned())
            .unwrap_or_else(|| id.clone()),
    )
}

// ---------------------------------------------------------------------------
// Pairing policy
// ---------------------------------------------------------------------------

/// Largest invitation URI a shell may submit. Anything larger is rejected
/// before Core parses it.
pub const MAX_INVITATION_BYTES: usize = 16 * 1024;

/// How long an attempt may take to produce the confirmed Host prompt.
///
/// The attempt is abandoned with `timeout` when Core has not reached the
/// decision point, which keeps an unanswered handshake from blocking a retry.
pub const PAIRING_PROMPT_TIMEOUT_MS: u64 = 20_000;

/// How long the pending prompt waits for the user's decision.
///
/// The shell renders this exact window as the prompt expiry; an unanswered
/// prompt is rejected and the attempt reports `timeout`.
pub const PAIRING_DECISION_TIMEOUT_MS: u64 = 120_000;

/// Validate one invitation URI before it reaches Core.
pub fn validate_invitation(invitation: &str) -> AppResult<()> {
    if invitation.is_empty() || invitation.len() > MAX_INVITATION_BYTES {
        return Err(AppError::new(ErrorCode::InvalidInput));
    }
    Ok(())
}

/// Validate the fingerprint a decision expects.
///
/// The value is compared by Core against the confirmed Host fingerprint; a
/// malformed value is rejected locally before it reaches the handshake.
pub fn validate_pairing_fingerprint(fingerprint: &str) -> AppResult<()> {
    const FINGERPRINT_BYTES: usize = 64;
    if fingerprint.len() != FINGERPRINT_BYTES
        || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(AppError::new(ErrorCode::InvalidInput));
    }
    Ok(())
}

/// Decision deadline shown for a prompt observed at `now_unix_ms`.
pub fn pairing_prompt_expiry(now_unix_ms: i64) -> i64 {
    now_unix_ms.saturating_add(PAIRING_DECISION_TIMEOUT_MS as i64)
}

pub(crate) fn effective_effort<'a>(
    catalog: &'a ModelCatalog,
    choice: &'a ModelChoice,
) -> Option<&'a str> {
    catalog.effective_effort(choice)
}

/// Shared recovery vocabulary for one journaled command.
///
/// A command that has not reported a receipt is `submitted`; a lost or
/// unconfirmed result is `uncertain`, never a fabricated success.
pub fn operation_status_name(status: OnlineStatus) -> &'static str {
    match status {
        OnlineStatus::Received => "submitted",
        OnlineStatus::HostAccepted => "accepted",
        OnlineStatus::Succeeded => "confirmed",
        OnlineStatus::Rejected | OnlineStatus::Failed => "failed",
        OnlineStatus::HostOffline | OnlineStatus::Unknown => "uncertain",
    }
}

fn model_name(catalog: &ModelCatalog, choice: &ModelChoice) -> Option<String> {
    entry_of(catalog, choice).map(|entry| entry.name.clone())
}

fn effort_name(catalog: &ModelCatalog, choice: &ModelChoice, effort: &str) -> Option<String> {
    entry_of(catalog, choice)?
        .efforts
        .iter()
        .find(|item| item.id == effort)
        .map(|item| item.name.clone())
        .or_else(|| Some(effort.to_owned()))
}

impl From<&ModelChoice> for AppModelChoiceView {
    fn from(choice: &ModelChoice) -> Self {
        Self {
            provider: choice.provider.clone(),
            model: choice.model.clone(),
            effort: choice.effort.clone().filter(|value| !value.is_empty()),
        }
    }
}

/// Flatten one catalog for rendering.
pub(crate) fn catalog_view(catalog: &ModelCatalog) -> AppModelCatalogView {
    AppModelCatalogView {
        default_selection: catalog
            .default_selection
            .as_ref()
            .map(AppModelChoiceView::from),
        providers: catalog
            .groups
            .iter()
            .map(|provider| AppModelProviderView {
                id: provider.id.clone(),
                name: provider.name.clone(),
                models: provider
                    .models
                    .iter()
                    .map(|model| AppModelEntryView {
                        id: model.id.clone(),
                        name: model.name.clone(),
                        efforts: model
                            .efforts
                            .iter()
                            .map(|effort| AppModelEffortView {
                                id: effort.id.clone(),
                                name: effort.name.clone(),
                            })
                            .collect(),
                        default_effort: model.default_effort.clone(),
                    })
                    .collect(),
            })
            .collect(),
        failures: catalog
            .failures
            .iter()
            .map(|failure| AppModelProviderFailureView {
                id: failure.id.clone(),
                name: failure.name.clone(),
                code: failure.code.clone(),
            })
            .collect(),
        complete: catalog.complete,
        effect_scope: catalog.effect_scope.clone(),
        fingerprint: catalog_fingerprint(catalog),
    }
}

fn choice_matches(left: &ModelChoice, right: &Option<ModelChoice>) -> bool {
    right.as_ref().is_some_and(|right| {
        left.provider == right.provider
            && left.model == right.model
            && normalize_effort(&left.effort) == normalize_effort(&right.effort)
    })
}

fn normalize_effort(effort: &Option<String>) -> Option<&str> {
    effort.as_deref().filter(|value| !value.is_empty())
}

/// Build the picker projection: one flattened row per model/effort pair, the
/// effective badge, and the stale flag.
pub(crate) fn picker_view(
    catalog: &ModelCatalog,
    session_model: Option<&SessionModel>,
    stale: bool,
) -> ModelPickerView {
    let effective_choice = session_model
        .and_then(SessionModel::effective_choice)
        .or(catalog.default_selection.as_ref());
    let mut choices = Vec::new();
    for provider in &catalog.groups {
        for model in &provider.models {
            if model.efforts.is_empty() {
                let choice = ModelChoice {
                    provider: provider.id.clone(),
                    model: model.id.clone(),
                    effort: None,
                };
                choices.push(ModelPickerChoice {
                    provider: choice.provider.clone(),
                    provider_name: provider.name.clone(),
                    model: choice.model.clone(),
                    model_name: model.name.clone(),
                    effort: None,
                    effort_name: None,
                    is_default: choice_matches(&choice, &catalog.default_selection),
                    is_effective: choice_matches(&choice, &effective_choice.cloned()),
                });
                continue;
            }
            for effort in &model.efforts {
                let choice = ModelChoice {
                    provider: provider.id.clone(),
                    model: model.id.clone(),
                    effort: Some(effort.id.clone()),
                };
                choices.push(ModelPickerChoice {
                    provider: choice.provider.clone(),
                    provider_name: provider.name.clone(),
                    model: choice.model.clone(),
                    model_name: model.name.clone(),
                    effort: Some(effort.id.clone()),
                    effort_name: Some(effort.name.clone()),
                    is_default: choice_matches(&choice, &catalog.default_selection),
                    is_effective: choice_matches(&choice, &effective_choice.cloned()),
                });
            }
        }
    }
    let effective = effective_choice.map(|choice| {
        let effort = effective_effort(catalog, choice).map(str::to_owned);
        EffectiveModelView {
            provider: choice.provider.clone(),
            model: choice.model.clone(),
            model_name: model_name(catalog, choice).unwrap_or_else(|| choice.model.clone()),
            effort_name: effort
                .as_deref()
                .and_then(|effort| effort_name(catalog, choice, effort)),
            effort,
            is_fallback: session_model.is_some_and(|model| {
                model.default_is_fallback
                    && model.next.is_none()
                    && model.default_selection.is_some()
            }),
            pending: session_model.is_some_and(|model| model.pending.is_some()),
        }
    });
    let default_note = effective.as_ref().and_then(|view| {
        view.effort_name
            .as_ref()
            .map(|effort| format!("{} · {}", view.model_name, effort))
    });
    ModelPickerView {
        choices,
        effective,
        stale,
        default_note,
    }
}

// ---------------------------------------------------------------------------
// Session list projection
// ---------------------------------------------------------------------------

impl SessionRow {
    pub(crate) fn from_summary(host_id: &str, summary: &SessionSummary) -> Self {
        Self {
            host_id: host_id.to_owned(),
            session_id: summary.session_id.clone(),
            title: summary.title.clone(),
            cwd: summary.cwd.clone(),
            created_at_unix_ms: summary.created_at_unix_ms,
            updated_at_unix_ms: summary.updated_at_unix_ms,
            running: summary.running,
            agent_available: summary.agent_available,
            blank: summary.blank,
            archived: summary.archived,
            queued_prompts: summary.queued_prompts,
            instance_id: summary.instance_id.clone(),
            can_fork: summary
                .source_capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.session_fork),
        }
    }
}

/// Most recent activity first, then stable id order.
fn newer_first(left: &SessionRow, right: &SessionRow) -> std::cmp::Ordering {
    right
        .updated_at_unix_ms
        .cmp(&left.updated_at_unix_ms)
        .then_with(|| left.session_id.cmp(&right.session_id))
}

fn workspace_key(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        WorkspaceGroupView::OTHER_GROUP_ID.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn display_name(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    match trimmed.rsplit('/').next() {
        Some(component) if !component.is_empty() => component.to_owned(),
        _ => path.to_owned(),
    }
}

impl WorkspaceGroupView {
    fn from_members(key: String, members: &[&SessionRow]) -> Self {
        let (name, path) = if key == Self::OTHER_GROUP_ID {
            ("Other".to_owned(), None)
        } else {
            (display_name(&key), Some(key.clone()))
        };
        Self {
            id: key,
            name,
            path,
            session_ids: members.iter().map(|row| row.session_id.clone()).collect(),
        }
    }

    fn latest(&self, rows: &[SessionRow]) -> i64 {
        self.session_ids
            .iter()
            .filter_map(|id| rows.iter().find(|row| &row.session_id == id))
            .map(|row| row.updated_at_unix_ms)
            .max()
            .unwrap_or(i64::MIN)
    }
}

/// Apply the archived/query filter, sort and group for the switcher.
pub(crate) fn project_session_list(
    rows: &[SessionRow],
    query: &str,
    shows_archived: bool,
) -> (Vec<SessionRow>, Vec<WorkspaceGroupView>, u32) {
    let archived_count = rows.iter().filter(|row| row.archived).count() as u32;
    let needle = query.trim().to_lowercase();
    let mut visible: Vec<SessionRow> = rows
        .iter()
        .filter(|row| shows_archived || !row.archived)
        .filter(|row| {
            needle.is_empty()
                || row.title.to_lowercase().contains(&needle)
                || row.cwd.to_lowercase().contains(&needle)
                || row.session_id.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect();
    visible.sort_by(newer_first);

    let mut order: Vec<String> = Vec::new();
    for row in &visible {
        let key = workspace_key(&row.cwd);
        if !order.contains(&key) {
            order.push(key);
        }
    }
    let mut groups: Vec<WorkspaceGroupView> = order
        .iter()
        .map(|key| {
            let members: Vec<&SessionRow> = visible
                .iter()
                .filter(|row| &workspace_key(&row.cwd) == key)
                .collect();
            WorkspaceGroupView::from_members(key.clone(), &members)
        })
        .collect();
    groups.sort_by(|left, right| {
        if left.id == WorkspaceGroupView::OTHER_GROUP_ID {
            return std::cmp::Ordering::Greater;
        }
        if right.id == WorkspaceGroupView::OTHER_GROUP_ID {
            return std::cmp::Ordering::Less;
        }
        right
            .latest(&visible)
            .cmp(&left.latest(&visible))
            .then_with(|| left.name.cmp(&right.name))
    });
    (visible, groups, archived_count)
}

// ---------------------------------------------------------------------------
// Conversation block mapping helpers
// ---------------------------------------------------------------------------

/// Map one committed Core block payload into the display projection.
pub(crate) fn committed_block_payload(
    content: Option<&crate::conversation::content_block::Content>,
) -> Option<BlockPayload> {
    use crate::conversation::content_block::Content;
    Some(match content? {
        Content::Text(text) => BlockPayload::Text {
            text: text.text.clone(),
        },
        Content::Reasoning(reasoning) => BlockPayload::Reasoning {
            text: reasoning.text.clone(),
        },
        Content::ToolActivity(activity) => BlockPayload::Tool {
            call_id: activity.id.call_id.clone(),
            name: activity.name.clone(),
            summary: activity.summary.clone(),
            state: tool_state(activity),
            progress: activity.progress.clone(),
            failure_code: activity.failure_code.clone(),
        },
        Content::Notice(notice) => BlockPayload::Notice {
            category: notice.category.as_str_name().to_owned(),
            state: notice.state.as_str_name().to_owned(),
            summary: notice.summary.clone(),
        },
        Content::Attachment(attachment) => BlockPayload::Attachment {
            media_type: attachment.media_type.clone(),
            name: attachment.name.clone(),
            size: attachment.size,
            available: attachment.available,
            reference: attachment.attachment_ref.clone(),
        },
    })
}

pub(crate) fn tool_state(activity: &crate::conversation::ToolActivity) -> ToolRunState {
    use crate::conversation::ToolState;
    match activity.state {
        ToolState::Preparing => ToolRunState::Preparing,
        ToolState::Running => ToolRunState::Running,
        ToolState::Succeeded => ToolRunState::Succeeded,
        ToolState::Failed => ToolRunState::Failed,
        ToolState::Interrupted => ToolRunState::Interrupted,
        ToolState::Abandoned => ToolRunState::Abandoned,
        ToolState::Unknown => ToolRunState::Unknown,
    }
}

use crate::app_state::snapshot::ToolRunState;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ModelEffort, ModelEntry, ModelProvider, SessionCapabilities};

    fn capabilities(modes: &[&str], _running: bool) -> SessionCapabilities {
        SessionCapabilities {
            delivery_modes: modes.iter().map(|mode| (*mode).to_owned()).collect(),
            interrupt: true,
            approvals: true,
            pending_queue_read: true,
            pending_queue_edit: true,
            pending_queue_remove: true,
            pending_queue_steer: true,
            history_page: true,
            attachments: true,
            live_text: true,
            live_reasoning: true,
            tool_activity: true,
            model_selection: true,
            session_fork: true,
            questions_read: true,
            questions_answer_open: true,
            ..SessionCapabilities::default()
        }
    }

    fn catalog() -> ModelCatalog {
        ModelCatalog {
            default_selection: Some(ModelChoice {
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("high".into()),
            }),
            groups: vec![ModelProvider {
                id: "openai".into(),
                name: "OpenAI".into(),
                models: vec![
                    ModelEntry {
                        id: "gpt".into(),
                        name: "GPT".into(),
                        efforts: vec![
                            ModelEffort {
                                id: "low".into(),
                                name: "Low".into(),
                            },
                            ModelEffort {
                                id: "high".into(),
                                name: "High".into(),
                            },
                        ],
                        default_effort: "high".into(),
                    },
                    ModelEntry {
                        id: "plain".into(),
                        name: "Plain".into(),
                        efforts: vec![],
                        default_effort: String::new(),
                    },
                ],
            }],
            failures: vec![],
            effect_scope: "session".into(),
            complete: true,
        }
    }

    fn row(id: &str, cwd: &str, updated: i64, archived: bool) -> SessionRow {
        SessionRow {
            host_id: "host".into(),
            session_id: id.into(),
            title: format!("title {id}"),
            cwd: cwd.into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: updated,
            running: false,
            agent_available: true,
            blank: false,
            archived,
            queued_prompts: 0,
            instance_id: "agent".into(),
            can_fork: true,
        }
    }

    #[test]
    fn delivery_choices_honor_running_and_advertised_modes() {
        let idle = capabilities(&["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"], false);
        let projection = CapabilityProjection::from_session(Some(&idle));
        assert_eq!(
            projection.delivery_choices(false),
            vec![
                AppDeliveryChoice::Queue,
                AppDeliveryChoice::Send,
                AppDeliveryChoice::Steer
            ]
        );
        assert_eq!(
            projection.delivery_choices(true),
            vec![AppDeliveryChoice::Queue, AppDeliveryChoice::Steer]
        );
        let queue_only = capabilities(&["ENQUEUE_AFTER_RUN"], true);
        let projection = CapabilityProjection::from_session(Some(&queue_only));
        assert_eq!(
            projection.delivery_choices(true),
            vec![AppDeliveryChoice::Queue]
        );
    }

    #[test]
    fn legacy_peers_accept_queue_and_idle_send_but_never_steer() {
        let projection = CapabilityProjection::from_session(None);
        assert_eq!(
            projection.delivery_choices(false),
            vec![AppDeliveryChoice::Queue, AppDeliveryChoice::Send]
        );
        assert_eq!(
            projection.delivery_choices(true),
            vec![AppDeliveryChoice::Queue]
        );
        assert!(projection.interrupt);
        assert!(!projection.fork);
    }

    #[test]
    fn resolve_delivery_rejects_a_mode_the_source_does_not_offer() {
        let caps = capabilities(&["ENQUEUE_AFTER_RUN"], false);
        assert_eq!(
            resolve_delivery(AppDeliveryChoice::Queue, Some(&caps), false).unwrap(),
            AppDeliveryChoice::Queue
        );
        let error = resolve_delivery(AppDeliveryChoice::Steer, Some(&caps), false).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
    }

    #[test]
    fn composer_projection_reflects_every_capability() {
        let caps = capabilities(&["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"], true);
        let composer = CapabilityProjection::from_session(Some(&caps)).composer(true);
        assert!(composer.can_send);
        assert!(composer.can_interrupt);
        assert!(composer.can_approve);
        assert!(composer.can_answer_questions);
        assert!(composer.can_read_queue);
        assert!(composer.can_fork);
        assert!(composer.can_select_model);
        assert!(composer.live_reasoning);
    }

    #[test]
    fn delivery_selection_falls_back_when_the_old_choice_disappears() {
        let caps = capabilities(&["ENQUEUE_AFTER_RUN"], false);
        let projection = CapabilityProjection::from_session(Some(&caps));
        let selection = projection.delivery_selection(false, Some(AppDeliveryChoice::Steer));
        assert_eq!(selection.selected, Some(AppDeliveryChoice::Queue));
        assert_eq!(selection.choices, vec![AppDeliveryChoice::Queue]);
    }

    #[test]
    fn catalog_fingerprint_tracks_structure_not_names() {
        let base = catalog();
        let fingerprint = catalog_fingerprint(&base);
        assert!(fingerprint.contains("openai:gpt[low,high]=high"));
        let mut renamed = base.clone();
        renamed.groups[0].models[0].name = "Renamed".into();
        assert_eq!(catalog_fingerprint(&renamed), fingerprint);
        let mut changed = base.clone();
        changed.groups[0].models[0].default_effort = "low".into();
        assert_ne!(catalog_fingerprint(&changed), fingerprint);
    }

    #[test]
    fn effective_effort_uses_override_then_default() {
        let catalog = catalog();
        let explicit = ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("low".into()),
        };
        assert_eq!(effective_effort(&catalog, &explicit), Some("low"));
        let inherited = ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: None,
        };
        assert_eq!(effective_effort(&catalog, &inherited), Some("high"));
        let unknown = ModelChoice {
            provider: "openai".into(),
            model: "missing".into(),
            effort: None,
        };
        assert_eq!(effective_effort(&catalog, &unknown), None);
    }

    #[test]
    fn choice_containment_checks_model_and_effort() {
        let catalog = catalog();
        assert!(is_choice_contained(
            &catalog,
            &ModelChoice {
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("low".into()),
            }
        ));
        assert!(!is_choice_contained(
            &catalog,
            &ModelChoice {
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("max".into()),
            }
        ));
        assert!(!is_choice_contained(
            &catalog,
            &ModelChoice {
                provider: "other".into(),
                model: "gpt".into(),
                effort: None,
            }
        ));
        assert!(is_choice_contained(
            &catalog,
            &ModelChoice {
                provider: "openai".into(),
                model: "plain".into(),
                effort: None,
            }
        ));
    }

    #[test]
    fn picker_flattens_models_and_marks_the_effective_choice() {
        let catalog = catalog();
        let session = SessionModel {
            pending: None,
            last_used: None,
            default_selection: catalog.default_selection.clone(),
            default_is_fallback: true,
            next: Some(ModelChoice {
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("low".into()),
            }),
            pending_known: true,
        };
        let picker = picker_view(&catalog, Some(&session), false);
        assert_eq!(picker.choices.len(), 3);
        assert_eq!(
            picker
                .choices
                .iter()
                .filter(|choice| choice.is_effective)
                .map(|choice| choice.effort.clone())
                .collect::<Vec<_>>(),
            vec![Some("low".to_owned())]
        );
        assert_eq!(
            picker
                .choices
                .iter()
                .filter(|choice| choice.is_default)
                .count(),
            1
        );
        let effective = picker.effective.expect("effective");
        assert_eq!(effective.effort.as_deref(), Some("low"));
        assert_eq!(effective.effort_name.as_deref(), Some("Low"));
        assert_eq!(effective.model_name, "GPT");
        assert!(!effective.is_fallback);
        assert_eq!(picker.default_note.as_deref(), Some("GPT · Low"));
    }

    #[test]
    fn picker_marks_a_fallback_default() {
        let catalog = catalog();
        let session = SessionModel {
            pending: Some(ModelChoice {
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("low".into()),
            }),
            last_used: None,
            default_selection: catalog.default_selection.clone(),
            default_is_fallback: true,
            next: None,
            pending_known: true,
        };
        let picker = picker_view(&catalog, Some(&session), true);
        let effective = picker.effective.expect("effective");
        assert!(effective.is_fallback);
        assert!(effective.pending);
        assert!(picker.stale);
    }

    #[test]
    fn session_list_sorts_filters_and_groups() {
        let rows = vec![
            row("a", "/work/alpha", 30, false),
            row("b", "/work/alpha", 50, false),
            row("c", "/work/beta", 10, false),
            row("d", "", 99, true),
            row("e", "", 20, false),
        ];
        let (visible, groups, archived) = project_session_list(&rows, "", false);
        assert_eq!(archived, 1);
        assert_eq!(
            visible
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a", "e", "c"]
        );
        assert_eq!(groups.last().expect("other").id, "workspace.other");
        assert_eq!(
            groups
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta", "Other"]
        );

        let (filtered, _, _) = project_session_list(&rows, "BETA", false);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, "c");
        let (all, _, _) = project_session_list(&rows, "", true);
        assert_eq!(all.len(), 5);
        let (by_id, _, _) = project_session_list(&rows, "d", true);
        assert_eq!(by_id.len(), 1);
    }

    #[test]
    fn ties_break_on_session_id_and_paths_name_their_last_component() {
        let rows = vec![row("z", "/w", 10, false), row("a", "/w", 10, false)];
        let (visible, _, _) = project_session_list(&rows, "", false);
        assert_eq!(visible[0].session_id, "a");
        assert_eq!(display_name("/work/alpha/"), "alpha");
        assert_eq!(display_name("/"), "/");
    }

    #[test]
    fn resolved_effort_prefers_explicit_then_default() {
        assert_eq!(
            resolved_effort_id("high", Some("low")).as_deref(),
            Some("low")
        );
        assert_eq!(resolved_effort_id("high", None).as_deref(), Some("high"));
        assert_eq!(resolved_effort_id("", None), None);
        assert_eq!(resolved_effort_id("", Some("")), None);
    }

    #[test]
    fn resolved_effort_name_falls_back_to_the_id() {
        let ids = vec!["low".to_owned(), "high".to_owned()];
        let names = vec!["Low".to_owned(), "High".to_owned()];
        assert_eq!(
            resolved_effort_name(&ids, &names, "high", None).as_deref(),
            Some("High")
        );
        assert_eq!(
            resolved_effort_name(&ids, &names, "high", Some("low")).as_deref(),
            Some("Low")
        );
        assert_eq!(
            resolved_effort_name(&ids, &names, "high", Some("max")).as_deref(),
            Some("max")
        );
        assert_eq!(resolved_effort_name(&ids, &names, "", None), None);
    }

    #[test]
    fn delivery_modes_follow_capabilities_and_run_state() {
        assert_eq!(
            delivery_modes(true, true, true, false),
            vec!["queue", "send", "steer"]
        );
        assert_eq!(
            delivery_modes(true, true, true, true),
            vec!["queue", "steer"]
        );
        assert_eq!(delivery_modes(false, false, true, false), vec!["steer"]);
        assert!(delivery_modes(false, false, false, false).is_empty());
    }
}
