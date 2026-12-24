//! Model catalog, session model, lifecycle, and command handle domain types.

use serde::{Deserialize, Serialize};

use super::{enum_label, OnlineStatus};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}
impl From<whalerein_proto::ModelChoice> for ModelChoice {
    fn from(value: whalerein_proto::ModelChoice) -> Self {
        Self {
            provider: value.provider,
            model: value.model,
            effort: value.effort,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEffort {
    pub id: String,
    pub name: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
    pub efforts: Vec<ModelEffort>,
    pub default_effort: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProvider {
    pub id: String,
    pub name: String,
    pub models: Vec<ModelEntry>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderFailure {
    pub id: String,
    pub name: String,
    pub code: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub default_selection: Option<ModelChoice>,
    pub groups: Vec<ModelProvider>,
    pub failures: Vec<ModelProviderFailure>,
    pub effect_scope: String,
    pub complete: bool,
}
impl ModelCatalog {
    /// Resolve the effective reasoning effort for one model choice: use the
    /// explicit override when present, otherwise fall back to the model's
    /// catalog `default_effort`.
    pub fn effective_effort<'a>(&'a self, choice: &'a ModelChoice) -> Option<&'a str> {
        if let Some(effort) = choice.effort.as_deref().filter(|value| !value.is_empty()) {
            return Some(effort);
        }
        self.groups
            .iter()
            .find(|group| group.id == choice.provider)
            .and_then(|group| group.models.iter().find(|model| model.id == choice.model))
            .map(|model| model.default_effort.as_str())
            .filter(|value| !value.is_empty())
    }
}
impl From<whalerein_proto::ModelCatalog> for ModelCatalog {
    fn from(value: whalerein_proto::ModelCatalog) -> Self {
        Self {
            default_selection: value.default_selection.map(Into::into),
            effect_scope: value.effect_scope,
            complete: value.complete,
            groups: value
                .groups
                .into_iter()
                .map(|group| ModelProvider {
                    id: group.id,
                    name: group.name,
                    models: group
                        .models
                        .into_iter()
                        .map(|model| ModelEntry {
                            id: model.id,
                            name: model.name,
                            efforts: model
                                .efforts
                                .into_iter()
                                .map(|effort| ModelEffort {
                                    id: effort.id,
                                    name: effort.name,
                                })
                                .collect(),
                            default_effort: model.default_effort,
                        })
                        .collect(),
                })
                .collect(),
            failures: value
                .failures
                .into_iter()
                .map(|failure| ModelProviderFailure {
                    id: failure.id,
                    name: failure.name,
                    code: enum_label::<whalerein_proto::ErrorCode>(failure.code, |code| {
                        code.as_str_name()
                    }),
                })
                .collect(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModel {
    pub pending: Option<ModelChoice>,
    pub last_used: Option<ModelChoice>,
    pub default_selection: Option<ModelChoice>,
    pub default_is_fallback: bool,
    pub next: Option<ModelChoice>,
    pub pending_known: bool,
}
impl SessionModel {
    /// Selection the next turn uses: the explicit session `next` choice, or
    /// `default_selection` when the source falls back to its default.
    pub fn effective_choice(&self) -> Option<&ModelChoice> {
        self.next.as_ref().or_else(|| {
            self.default_is_fallback
                .then_some(self.default_selection.as_ref())
                .flatten()
        })
    }
}
impl From<whalerein_proto::SessionModel> for SessionModel {
    fn from(value: whalerein_proto::SessionModel) -> Self {
        Self {
            pending: value.pending.map(Into::into),
            last_used: value.last_used.map(Into::into),
            default_selection: value.default_selection.map(Into::into),
            default_is_fallback: value.default_is_fallback,
            next: value.next.map(Into::into),
            pending_known: value.pending_known,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionReceipt {
    pub selected: Option<ModelChoice>,
    pub effect_scope: String,
    pub default_persistence: String,
}
impl From<whalerein_proto::ModelSelectionReceipt> for ModelSelectionReceipt {
    fn from(value: whalerein_proto::ModelSelectionReceipt) -> Self {
        Self {
            selected: value.selected.map(Into::into),
            effect_scope: value.effect_scope,
            default_persistence: value.default_persistence,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleReceipt {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub operation: String,
    pub disposition: String,
    pub warning_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Box<super::SessionSummary>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CreateSessionInput {
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    pub agent_preset: Option<String>,
    pub preferred_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandHandle {
    pub request_id: String,
    pub command_id: String,
    pub status: OnlineStatus,
    pub message_id: Option<String>,
    pub delivery_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelectionReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_receipt: Option<LifecycleReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_receipt: Option<QuestionReceiptInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionReceiptInfo {
    pub batch_id: String,
    pub phase: String,
}

/// Local command counts that survive the CLI process. `non_terminal` is the
/// number of commands still `received` or `host_accepted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDiagnostics {
    pub non_terminal: u64,
    pub unknown: u64,
}
