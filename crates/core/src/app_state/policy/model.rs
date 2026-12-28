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

/// One parsed Standalone pairing invitation.
///
/// The token is pairing material: this type never derives `Debug` over it. The
/// invitation is a local parse result, not a projection, so it stays inside
/// Core; shells render the confirmed prompt instead.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingInvitation {
    /// Canonical Access origin the Host is reached through.
    pub access_url: String,
    /// Pairing token carried by the invitation.
    pub token: String,
    /// Advisory Host identity from the link, when present.
    pub host_hint: Option<String>,
    /// Invitation deadline in Unix milliseconds, when one was carried.
    pub expires_at_unix_ms: Option<i64>,
}

impl std::fmt::Debug for PairingInvitation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the token: pairing material must not reach logs.
        formatter
            .debug_struct("PairingInvitation")
            .field("access_url", &self.access_url)
            .field("token", &"<redacted>")
            .field("host_hint", &self.host_hint)
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .finish()
    }
}

/// Parse one raw invitation URI with the shell-facing invitation grammar.
///
/// Two shapes are accepted, matching the grammar the invitation links have
/// always used:
///
/// * `whalerein://pair?access=<url>&token=<token>` application links, where the
///   `access` query value is the Access origin and `token`/`host`/`exp` carry
///   the invitation material;
/// * `https`/`http` web links whose path contains `pair`, where the origin is
///   the link itself (query and fragment stripped) and `token`/`host`/`exp`
///   stay query parameters.
///
/// Query lookup is first-wins. `exp` is Unix seconds and must be in the future
/// of `now_unix_ms`; a token must be at least eight characters from
/// `[A-Za-z0-9._~-]`.
///
/// This parser is deliberately side-effect free. It does not replace the strict
/// versioned wire parser in the pairing facade; it lets the shell projection
/// report a typed parse failure without a dispatch error.
pub fn parse_invitation(
    raw: &str,
    now_unix_ms: i64,
) -> Result<PairingInvitation, crate::app_state::snapshot::PairingFailure> {
    use crate::app_state::snapshot::PairingFailure;
    use url::Url;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PairingFailure::Empty);
    }
    if trimmed.len() > MAX_INVITATION_BYTES {
        return Err(PairingFailure::InvalidInput);
    }
    let url = Url::parse(trimmed).map_err(|_| PairingFailure::Malformed)?;
    match url.scheme().to_ascii_lowercase().as_str() {
        "whalerein" => parse_app_link(&url, now_unix_ms),
        "https" | "http" => parse_web_link(&url, now_unix_ms),
        _ => Err(PairingFailure::UnsupportedScheme),
    }
}

fn parse_app_link(
    url: &url::Url,
    now_unix_ms: i64,
) -> Result<PairingInvitation, crate::app_state::snapshot::PairingFailure> {
    use crate::app_state::snapshot::PairingFailure;

    let host = url.host_str().map(str::to_ascii_lowercase);
    let path = url.path();
    if host.as_deref() != Some("pair") && path != "/pair" && path != "pair" {
        return Err(PairingFailure::Malformed);
    }
    let query = first_query_values(url);
    let access = query
        .get("access")
        .filter(|value| !value.is_empty())
        .ok_or(PairingFailure::InvalidAccessUrl)?;
    let access_url = url::Url::parse(access).map_err(|_| PairingFailure::InvalidAccessUrl)?;
    let scheme = access_url.scheme().to_ascii_lowercase();
    if (scheme != "https" && scheme != "http") || access_url.host_str().is_none() {
        return Err(PairingFailure::InvalidAccessUrl);
    }
    let token = query
        .get("token")
        .filter(|value| !value.is_empty())
        .ok_or(PairingFailure::MissingToken)?;
    finish_invitation(
        access_url,
        token,
        query.get("host"),
        query.get("exp"),
        now_unix_ms,
    )
}

fn parse_web_link(
    url: &url::Url,
    now_unix_ms: i64,
) -> Result<PairingInvitation, crate::app_state::snapshot::PairingFailure> {
    use crate::app_state::snapshot::PairingFailure;

    if !url.path().to_ascii_lowercase().contains("pair") {
        return Err(PairingFailure::Malformed);
    }
    let query = first_query_values(url);
    let token = query
        .get("token")
        .filter(|value| !value.is_empty())
        .ok_or(PairingFailure::MissingToken)?;
    let mut base = url.clone();
    base.set_query(None);
    base.set_fragment(None);
    if base.host_str().is_none() {
        return Err(PairingFailure::InvalidAccessUrl);
    }
    finish_invitation(
        base,
        token,
        query.get("host"),
        query.get("exp"),
        now_unix_ms,
    )
}

fn finish_invitation(
    access_url: url::Url,
    token: &str,
    host_hint: Option<&String>,
    expiry: Option<&String>,
    now_unix_ms: i64,
) -> Result<PairingInvitation, crate::app_state::snapshot::PairingFailure> {
    use crate::app_state::snapshot::PairingFailure;

    let token_valid = token.len() >= 8
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'));
    if !token_valid {
        return Err(PairingFailure::Malformed);
    }
    let expires_at_unix_ms = match expiry.map(String::as_str).filter(|value| !value.is_empty()) {
        Some(raw) => {
            let seconds: i64 = raw.parse().map_err(|_| PairingFailure::Malformed)?;
            Some(
                seconds
                    .checked_mul(1000)
                    .ok_or(PairingFailure::Malformed)?,
            )
        }
        None => None,
    };
    if expires_at_unix_ms.is_some_and(|expires| expires <= now_unix_ms) {
        return Err(PairingFailure::Expired);
    }
    Ok(PairingInvitation {
        access_url: access_url.to_string(),
        token: token.to_owned(),
        host_hint: host_hint.filter(|hint| !hint.is_empty()).cloned(),
        expires_at_unix_ms,
    })
}

/// First-wins query lookup; unlike a multimap, a duplicate key keeps the first
/// value, matching how invitation links have always been interpreted.
fn first_query_values(url: &url::Url) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for (name, value) in url.query_pairs() {
        values
            .entry(name.into_owned())
            .or_insert_with(|| value.into_owned());
    }
    values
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
