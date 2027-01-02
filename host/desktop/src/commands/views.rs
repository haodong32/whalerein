use super::*;

/// A display-safe failure crossing the native command boundary.
#[derive(Debug, Serialize)]
pub struct CommandError {
    pub code: &'static str,
    pub message: String,
}

impl From<HubError> for CommandError {
    fn from(error: HubError) -> Self {
        use HubError::*;

        let (code, safe_message) = match &error {
            StateLocked | Busy => ("busy", None),
            Closed | NoAuthority | Offline | IdentityUnstable | InstanceUnavailable => {
                ("unavailable", None)
            }
            Unauthorized | RightDenied | UnclassifiedOperation | ScopeDenied | NotChecked => {
                ("forbidden", None)
            }
            Revoked => ("revoked", None),
            RecoveryRequired | PairingRequired | InvitationInvalid => ("pairing_required", None),
            ProtocolMismatch { .. } | UnsupportedSchema => ("version_incompatible", None),
            OperationConflict(_)
            | AgentConflict
            | StaleTarget
            | ApprovalGuardMismatch
            | AlreadyDecided => ("conflict", None),
            InstanceNotFound | SessionNotFound | AttachmentNotFound | ApprovalNotFound
            | QuestionNotFound => ("not_found", None),
            Unsupported => ("unsupported", None),
            Expired => ("expired", None),
            AuthorityModeMismatch
            | SelectionRequired
            | InvalidRequest(_)
            | ValueError(_)
            | AttachmentRejected(_) => ("invalid_argument", None),
            Store(error) if error.is_busy() => {
                ("busy", Some("The Hub database is busy. Try again."))
            }
            SourceResponseTooLarge => ("payload_too_large", None),
            SourceUnauthorized => ("forbidden", None),
            Store(_) | Io(_) | Adapter(_) => {
                ("internal", Some("The Hub could not complete the request."))
            }
        };
        Self {
            code,
            message: safe_message.map_or_else(|| error.to_string(), str::to_owned),
        }
    }
}

impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self {
            code: "operation_failed",
            message,
        }
    }
}

impl From<&str> for CommandError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<CommandError> for String {
    fn from(error: CommandError) -> Self {
        error.message
    }
}

/// One agent as the remote-control switch needs it.
///
/// `id` is stable for the lifetime of a row: the catalog `public_id` once the
/// agent is registered, otherwise the discovery registration key that the
/// toggle command accepts.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceView {
    pub id: String,
    pub product: String,
    pub label: String,
    pub agent_id: Option<String>,
    pub profile: Option<String>,
    pub clients: u64,
    pub conflict: bool,
    /// User-facing state: `ready`, `off`, `notRunning`, `needsSetup`,
    /// `needsRestart`, `unsupported` or `error`.
    pub status: String,
    /// Registry checked (sharing) flag.
    pub remote_enabled: bool,
    pub can_toggle: bool,
    /// Short next step or reason; never internal discovery vocabulary.
    pub detail: Option<String>,
    pub capabilities: Vec<String>,
    pub app_server: Option<whalerein_hub_app_server::AppServerHealth>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceStatus {
    Ready,
    Off,
    NotRunning,
    NeedsSetup,
    NeedsRestart,
    Unsupported,
    IdentityUnstable,
    Error,
}

impl SourceStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Off => "off",
            Self::NotRunning => "notRunning",
            Self::NeedsSetup => "needsSetup",
            Self::NeedsRestart => "needsRestart",
            Self::Unsupported => "unsupported",
            Self::IdentityUnstable => "identityUnstable",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceState {
    pub(crate) status: SourceStatus,
    pub(crate) remote_enabled: bool,
    pub(crate) can_toggle: bool,
    pub(crate) detail: Option<&'static str>,
}

/// Status of a registered instance. The registry owns sharing state.
pub(crate) fn registered_state(connected: bool, remote_enabled: bool) -> SourceState {
    if connected {
        SourceState {
            status: if remote_enabled {
                SourceStatus::Ready
            } else {
                SourceStatus::Off
            },
            remote_enabled,
            can_toggle: true,
            detail: None,
        }
    } else {
        // Deliberate choice for a registered but offline agent: the row is
        // `notRunning` and the switch is enabled only while it is checked.
        // That lets the owner turn remote control off for an agent that is
        // gone (otherwise checked state would be stranded), while a switch-on
        // that could never succeed stays disabled. `remote_enabled` always
        // reports the registry value rather than what the switch allows.
        SourceState {
            status: SourceStatus::NotRunning,
            remote_enabled,
            can_toggle: remote_enabled,
            detail: Some("Start this agent first."),
        }
    }
}

pub(crate) fn default_products() -> &'static ProductRegistry {
    static PRODUCTS: std::sync::OnceLock<ProductRegistry> = std::sync::OnceLock::new();
    PRODUCTS.get_or_init(ProductRegistry::new)
}

pub(crate) fn source_setup_menu(product: &str) -> (&'static str, &'static str) {
    default_products()
        .get(product)
        .map_or(("share", "Install plugin…"), |extension| {
            extension.setup_menu()
        })
}

/// Status of a discovered but unregistered candidate.
#[cfg(test)]
pub(crate) fn candidate_state(product: &str, install: &InstallState, live: bool) -> SourceState {
    default_products().candidate_state(product, install, live)
}

/// Bind owner actions to the durable profile identity when it is known.
pub(crate) fn source_owner_id(source: &DiscoveredSource) -> String {
    default_products().owner_row_id(source)
}

/// Show registered Agents first, then candidates for undiscovered profiles.
#[cfg(test)]
pub(crate) fn build_views(
    discovered: &[DiscoveredSource],
    catalog: &[CatalogInstance],
    agent_for_source: impl Fn(&DiscoveredSource) -> Option<String>,
) -> Vec<SourceView> {
    build_views_with(default_products(), discovered, catalog, agent_for_source)
}

pub(crate) fn build_views_with(
    products: &ProductRegistry,
    discovered: &[DiscoveredSource],
    catalog: &[CatalogInstance],
    agent_for_source: impl Fn(&DiscoveredSource) -> Option<String>,
) -> Vec<SourceView> {
    let linked = discovered
        .iter()
        .map(|source| (source, agent_for_source(source)))
        .collect::<Vec<_>>();
    let mut candidates = HashSet::new();
    let mut rows = Vec::with_capacity(catalog.len() + discovered.len());
    for instance in catalog {
        let matching = linked
            .iter()
            .filter_map(|(source, agent_id)| {
                (agent_id.as_deref() == Some(instance.public_id.as_str())).then_some(*source)
            })
            .min_by_key(|source| !source.candidate.live);
        // DSH discovers its live endpoint directly. Reflect a missing endpoint
        // while the supervisor is still reconciling the stored registration.
        let observed = !products.requires_live_discovery(&instance.product_key)
            || matching.is_some_and(|source| source.candidate.live);
        let connected = instance.connected && observed;
        // A connected registration whose plugin is missing cannot be trusted;
        // surface the inconsistency instead of offering a switch that lies.
        // Mirror the offline registered branch: an agent that is still checked
        // can be switched off, while an unchecked one has nothing to turn off.
        let state = match matching {
            Some(source) if connected && source.candidate.install != InstallState::Installed => {
                SourceState {
                    status: SourceStatus::Error,
                    remote_enabled: instance.checked,
                    can_toggle: instance.checked,
                    detail: Some(if instance.checked {
                        "Remote control is still on. Turn it off, or restart this agent and retry."
                    } else {
                        "This agent reported an inconsistent state. Restart it and retry."
                    }),
                }
            }
            // An unchecked restartable Agent (its adapter owns a child process)
            // whose connection was released stays a plain switch the owner can
            // turn on; the adapter starts the runtime again on demand. A checked
            // one is registered-but-not-running instead: the registry still
            // owns its sharing state, so the switch must show on and remain
            // switchable off while the supervisor retries the attach.
            Some(source)
                if !connected
                    && !instance.checked
                    && source.can_start
                    && source.candidate.install == InstallState::Installed =>
            {
                products.candidate_state(
                    &instance.product_key,
                    &source.candidate.install,
                    source.candidate.live,
                )
            }
            _ => registered_state(connected, instance.checked),
        };
        rows.push(SourceView {
            id: instance.public_id.clone(),
            product: instance.product_key.clone(),
            label: instance.label.clone(),
            agent_id: Some(instance.public_id.clone()),
            profile: Some(instance.profile.clone()),
            clients: instance.clients,
            conflict: instance.conflict && observed,
            status: state.status.as_str().to_string(),
            remote_enabled: state.remote_enabled,
            can_toggle: state.can_toggle,
            detail: products.detail_for(&state, matching),
            capabilities: instance.capabilities.clone(),
            app_server: None,
        });
    }
    for (source, agent_id) in linked {
        let candidate = &source.candidate;
        let duplicate = !candidate.agent_key.is_empty()
            && !candidates.insert((&source.product_key, &candidate.agent_key));
        if agent_id.is_some() || duplicate {
            continue;
        }
        let state = if candidate.agent_key.is_empty() {
            // A product-owned setup row (OpenCode's installation-wide plugin
            // row) has no durable Agent identity yet, but it is exactly the row
            // that offers the install action, so it still projects its product
            // state. Products that only surface live endpoints keep the identity
            // guard: sharing cannot be proven for them.
            if products.requires_live_discovery(&source.product_key) {
                SourceState {
                    status: SourceStatus::IdentityUnstable,
                    remote_enabled: false,
                    can_toggle: false,
                    detail: Some(
                        "Open the Agent with a durable profile before enabling remote control.",
                    ),
                }
            } else {
                products.candidate_state(&source.product_key, &candidate.install, candidate.live)
            }
        } else {
            products.candidate_state(&source.product_key, &candidate.install, candidate.live)
        };
        rows.push(SourceView {
            id: products.owner_row_id(source),
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            agent_id: None,
            profile: Some(candidate.profile.clone()),
            clients: 0,
            conflict: false,
            status: state.status.as_str().to_string(),
            remote_enabled: false,
            can_toggle: state.can_toggle,
            detail: products.detail_for(&state, Some(source)),
            capabilities: Vec::new(),
            app_server: None,
        });
    }
    rows
}

/// Find a cached discovery candidate by the owner row ID.
pub(crate) fn cached_source(state: &AppState, id: &str) -> Option<DiscoveredSource> {
    let cache = state
        .discovery
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache
        .iter()
        .find(|entry| source_owner_id(&entry.source) == id)
        .map(|entry| entry.source.clone())
}

pub(crate) fn cache_sources(state: &AppState, discovered: &[DiscoveredSource]) {
    let mut cache = state
        .discovery
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = discovered
        .iter()
        .cloned()
        .map(|source| crate::state::Discovered { source })
        .collect();
}

/// Resolve a control row to a registered Agent or to the candidate's profile.
pub(crate) fn registered_agent_id(
    catalog: &[CatalogInstance],
    id: &str,
    candidate_agent_id: Option<String>,
) -> Option<String> {
    catalog
        .iter()
        .find(|instance| instance.public_id == id)
        .map(|instance| instance.public_id.clone())
        .or(candidate_agent_id)
}

/// Force one candidate row to `needsRestart`, adding the row when discovery no
/// longer reports the process so the owner still sees the next step.
pub(crate) fn mark_needs_restart(
    mut views: Vec<SourceView>,
    source: &DiscoveredSource,
    agent_id: Option<&str>,
) -> Vec<SourceView> {
    let products = default_products();
    let detail = products.restart_detail(&source.product_key);
    let owner_id = products.owner_row_id(source);
    if let Some(view) = views
        .iter_mut()
        .find(|view| view.id == owner_id || Some(view.id.as_str()) == agent_id)
    {
        view.status = SourceStatus::NeedsRestart.as_str().to_string();
        view.remote_enabled = false;
        view.can_toggle = false;
        view.detail = Some(detail.to_string());
    } else {
        views.push(SourceView {
            id: owner_id,
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            agent_id: None,
            profile: None,
            clients: 0,
            conflict: false,
            status: SourceStatus::NeedsRestart.as_str().to_string(),
            remote_enabled: false,
            can_toggle: false,
            detail: Some(detail.to_string()),
            capabilities: Vec::new(),
            app_server: None,
        });
    }
    views
}

/// Control projection for the agent switches.
///
/// It carries capabilities and whether a row can be toggled, which the
/// canonical [`RuntimeSnapshot`] deliberately omits. Discovery-backed products
/// use the latest local scan for presence while the runtime reconciles catalog
/// availability. Cloud, channels, watches, errors and uptime come from the
/// runtime snapshot.
pub(crate) async fn source_views(state: &AppState) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let catalog = hub.owner_catalog()?;
    source_views_from_discovery(state, &hub, &discovered, &catalog).await
}

/// `source_views` reusing an owner catalog already projected by the caller.
///
/// The tray projects one catalog per tick and shares it with the keep-awake
/// contract, the owner snapshot and these control rows. Discovery still runs
/// here; the App Server adapter reuses the handshakes from that same pass for
/// row enrichment instead of probing every live socket again.
pub(crate) async fn source_views_with_catalog(
    state: &AppState,
    catalog: &[CatalogInstance],
) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    source_views_from_discovery(state, &hub, &discovered, catalog).await
}

async fn source_views_from_discovery(
    state: &AppState,
    hub: &whalerein_hub::Hub,
    discovered: &[whalerein_hub::DiscoveredSource],
    catalog: &[CatalogInstance],
) -> Result<Vec<SourceView>, CommandError> {
    let products = state.products();
    cache_sources(state, discovered);
    let mut rows = build_views_with(products, discovered, catalog, |source| {
        hub.agent_for_source(source)
    });
    let mut batches = BTreeMap::<&str, Vec<_>>::new();
    for row in &mut rows {
        let source = discovered.iter().find(|source| {
            source.product_key == row.product
                && (products.owner_row_id(source) == row.id
                    || hub.agent_for_source(source).as_deref() == Some(row.id.as_str()))
        });
        if let Some(source) = source {
            batches
                .entry(source.product_key.as_str())
                .or_default()
                .push((source, row));
        }
    }
    for (product, mut batch) in batches {
        if let Some(ext) = products.get(product) {
            ext.enrich_rows(&mut batch).await;
        }
    }
    Ok(rows)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingView {
    pub invitation: String,
    pub fingerprint: String,
    pub expires_at_unix_ms: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingStatus {
    pub state: String,
    pub detail: Option<String>,
}
