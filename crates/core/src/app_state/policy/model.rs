//! Model catalog, reasoning effort, and pairing validation policies.

use std::collections::{HashMap, HashSet};

use crate::api::{
    ModelCatalog, ModelChoice, ModelEntry, ModelProvider, OnlineStatus, SessionModel,
};
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::snapshot::{
    AppModelCatalogView, AppModelChoiceView, AppModelEffortView, AppModelEntryView,
    AppModelProviderFailureView, AppModelProviderView, EffectiveModelView, ModelPickerGroupView,
    ModelPickerModelView, ModelPickerView,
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

/// Selection the next turn uses: the session's explicit next choice, its
/// fallback default, or the catalog default.
fn effective_choice<'a>(
    catalog: &'a ModelCatalog,
    session_model: Option<&'a SessionModel>,
) -> Option<&'a ModelChoice> {
    session_model
        .and_then(SessionModel::effective_choice)
        .or(catalog.default_selection.as_ref())
}

fn names_model(choice: &ModelChoice, provider: &str, model: &str) -> bool {
    choice.provider == provider && choice.model == model
}

/// Display names shared by more than one provider. The picker must qualify
/// those names with the provider so two providers cannot render the same row.
fn duplicated_model_names(catalog: &ModelCatalog) -> HashSet<String> {
    let mut providers_by_name: HashMap<&str, HashSet<&str>> = HashMap::new();
    for provider in &catalog.groups {
        for model in &provider.models {
            providers_by_name
                .entry(model.name.as_str())
                .or_default()
                .insert(provider.id.as_str());
        }
    }
    providers_by_name
        .into_iter()
        .filter(|(_, providers)| providers.len() > 1)
        .map(|(name, _)| name.to_owned())
        .collect()
}

fn effective_model(
    catalog: Option<&ModelCatalog>,
    session_model: Option<&SessionModel>,
    choice: &ModelChoice,
    duplicated_names: &HashSet<String>,
) -> EffectiveModelView {
    let effort = match catalog {
        Some(catalog) => effective_effort(catalog, choice).map(str::to_owned),
        None => choice.effort.clone().filter(|value| !value.is_empty()),
    };
    let model_name = catalog
        .and_then(|catalog| model_name(catalog, choice))
        .unwrap_or_else(|| choice.model.clone());
    let provider_name = catalog
        .and_then(|catalog| provider_of(catalog, &choice.provider))
        .map(|provider| provider.name.clone());
    let effort_name = match (catalog, effort.as_deref()) {
        (Some(catalog), Some(effort)) => effort_name(catalog, choice, effort),
        (None, Some(effort)) => Some(effort.to_owned()),
        (_, None) => None,
    };
    EffectiveModelView {
        provider: choice.provider.clone(),
        provider_name,
        model: choice.model.clone(),
        model_name: model_name.clone(),
        effort,
        effort_name,
        disambiguate_provider: duplicated_names.contains(&model_name),
        is_fallback: session_model.is_some_and(|model| {
            model.default_is_fallback && model.next.is_none() && model.default_selection.is_some()
        }),
        pending: session_model.is_some_and(|model| model.pending.is_some()),
    }
}

/// Build the picker projection in one catalog pass: one group per provider,
/// each model once, the effective/default badges, failures, and the stale flag.
pub(crate) fn picker_view(
    catalog: &ModelCatalog,
    session_model: Option<&SessionModel>,
    stale: bool,
) -> ModelPickerView {
    let default_choice = catalog.default_selection.as_ref();
    let effective_choice = effective_choice(catalog, session_model);
    let duplicated_names = duplicated_model_names(catalog);
    let groups = catalog
        .groups
        .iter()
        .map(|provider| {
            let models = provider
                .models
                .iter()
                .map(|model| ModelPickerModelView {
                    provider: provider.id.clone(),
                    provider_name: provider.name.clone(),
                    model: model.id.clone(),
                    model_name: model.name.clone(),
                    efforts: model
                        .efforts
                        .iter()
                        .map(|effort| AppModelEffortView {
                            id: effort.id.clone(),
                            name: effort.name.clone(),
                        })
                        .collect(),
                    default_effort: model.default_effort.clone(),
                    is_default: default_choice
                        .is_some_and(|choice| names_model(choice, &provider.id, &model.id)),
                    is_effective: effective_choice
                        .is_some_and(|choice| names_model(choice, &provider.id, &model.id)),
                    disambiguate_provider: duplicated_names.contains(&model.name),
                })
                .collect();
            ModelPickerGroupView {
                id: provider.id.clone(),
                name: provider.name.clone(),
                is_effective: effective_choice.is_some_and(|choice| {
                    choice.provider == provider.id
                        && provider.models.iter().any(|model| model.id == choice.model)
                }),
                models,
            }
        })
        .collect::<Vec<_>>();
    let failures = catalog
        .failures
        .iter()
        .map(|failure| AppModelProviderFailureView {
            id: failure.id.clone(),
            name: failure.name.clone(),
            code: failure.code.clone(),
        })
        .collect::<Vec<_>>();
    let effective = effective_choice
        .map(|choice| effective_model(Some(catalog), session_model, choice, &duplicated_names));
    let default_note = effective.as_ref().and_then(|view| {
        view.effort_name
            .as_ref()
            .map(|effort| format!("{} · {}", view.model_name, effort))
    });
    ModelPickerView {
        show_groups: groups.len() > 1 || !failures.is_empty(),
        groups,
        effective,
        failures,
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
    let effective_choice = match catalog {
        Some(catalog) => session_model
            .and_then(SessionModel::effective_choice)
            .or(catalog.default_selection.as_ref())?,
        None => session_model.and_then(SessionModel::effective_choice)?,
    };
    let duplicated_names = catalog.map(duplicated_model_names).unwrap_or_default();
    Some(effective_model(
        catalog,
        session_model,
        effective_choice,
        &duplicated_names,
    ))
}
