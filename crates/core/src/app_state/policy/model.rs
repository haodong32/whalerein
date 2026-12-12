//! Model catalog, reasoning effort, and pairing validation policies.

use crate::api::{
    ModelCatalog, ModelChoice, ModelEntry, ModelProvider, OnlineStatus, SessionModel,
};
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::snapshot::{
    AppModelCatalogView, AppModelChoiceView, AppModelEffortView, AppModelEntryView,
    AppModelProviderFailureView, AppModelProviderView, EffectiveModelView, ModelPickerChoice,
    ModelPickerView,
};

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

/// Whether one picker row is the choice the next turn will actually use.
/// The effective effort may come from the model's catalog default when the
/// choice itself omits an effort, so compare the resolved effort rather than
/// the raw `ModelChoice`.
fn matches_effective(
    effective: &Option<(String, String, Option<String>)>,
    provider: &str,
    model: &str,
    effort: Option<&str>,
) -> bool {
    effective
        .as_ref()
        .is_some_and(|(effective_provider, effective_model, effective_effort)| {
            effective_provider == provider
                && effective_model == model
                && effective_effort.as_deref() == effort
        })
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
    let default_key = catalog.default_selection.as_ref().map(|choice| {
        (
            choice.provider.clone(),
            choice.model.clone(),
            effective_effort(catalog, choice).map(str::to_owned),
        )
    });
    let effective_key = effective_choice.map(|choice| {
        (
            choice.provider.clone(),
            choice.model.clone(),
            effective_effort(catalog, choice).map(str::to_owned),
        )
    });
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
                    is_default: matches_effective(
                        &default_key,
                        &choice.provider,
                        &choice.model,
                        None,
                    ),
                    is_effective: matches_effective(
                        &effective_key,
                        &choice.provider,
                        &choice.model,
                        None,
                    ),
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
                    is_default: matches_effective(
                        &default_key,
                        &choice.provider,
                        &choice.model,
                        choice.effort.as_deref(),
                    ),
                    is_effective: matches_effective(
                        &effective_key,
                        &choice.provider,
                        &choice.model,
                        choice.effort.as_deref(),
                    ),
                });
            }
        }
    }
    let effective = effective_model_view(Some(catalog), session_model);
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

/// Resolve the active model badge from the catalog and/or passive session
/// model. Works even before the full catalog is loaded.
pub(crate) fn effective_model_view(
    catalog: Option<&ModelCatalog>,
    session_model: Option<&SessionModel>,
) -> Option<EffectiveModelView> {
    let effective_choice = session_model
        .and_then(SessionModel::effective_choice)
        .or_else(|| catalog.and_then(|catalog| catalog.default_selection.as_ref()))?;
    let effort = match catalog {
        Some(catalog) => effective_effort(catalog, effective_choice).map(str::to_owned),
        None => effective_choice.effort.clone(),
    };
    let model_name = catalog
        .and_then(|catalog| model_name(catalog, effective_choice))
        .unwrap_or_else(|| effective_choice.model.clone());
    let effort_name = match (catalog, effort.as_deref()) {
        (Some(catalog), Some(effort)) => effort_name(catalog, effective_choice, effort),
        (None, Some(effort)) => Some(effort.to_owned()),
        (_, None) => None,
    };
    Some(EffectiveModelView {
        provider: effective_choice.provider.clone(),
        model: effective_choice.model.clone(),
        model_name,
        effort_name,
        effort,
        is_fallback: session_model.is_some_and(|model| {
            model.default_is_fallback && model.next.is_none() && model.default_selection.is_some()
        }),
        pending: session_model.is_some_and(|model| model.pending.is_some()),
    })
}
