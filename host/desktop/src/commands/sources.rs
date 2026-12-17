use super::*;

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, CommandError> {
    source_views(state.inner()).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DshAppServerSetupView {
    sources: Vec<SourceView>,
    restart_required: bool,
}

/// Install or repair the App Server for the discovery row's exact DSH profile.
#[tauri::command]
pub async fn apply_dsh_app_server(
    state: State<'_, AppState>,
    id: String,
) -> Result<DshAppServerSetupView, CommandError> {
    let hub = state.hub()?;
    let dsh = state
        .products()
        .dsh()
        .ok_or("The DSH App Server is unavailable.")?;
    let source = dsh_source(&hub, hub.discover().await?, &id)
        .ok_or("This DSH profile is no longer available.")?;
    let restart_required = dsh.apply_bundled_app_server(&source.candidate).await?;
    state.wake_supervisor();
    Ok(DshAppServerSetupView {
        sources: source_views(state.inner()).await?,
        restart_required,
    })
}

/// Find the discovered DSH profile a setup action targets.
pub(crate) fn dsh_source(
    hub: &whalerein_hub::Hub,
    discovered: Vec<DiscoveredSource>,
    id: &str,
) -> Option<DiscoveredSource> {
    discovered.into_iter().find(|source| {
        source.product_key == "dsh"
            && (source_owner_id(source) == id
                || hub.agent_for_source(source).as_deref() == Some(id))
    })
}

/// Find the discovered Codex profile a connection action targets.
pub(crate) fn codex_source(
    products: &ProductRegistry,
    hub: &whalerein_hub::Hub,
    discovered: &[DiscoveredSource],
    id: &str,
) -> Option<DiscoveredSource> {
    discovered
        .iter()
        .find(|source| {
            source.product_key == "codex"
                && products.is_read_only(source)
                && (source_owner_id(source) == id
                    || hub.agent_for_source(source).as_deref() == Some(id))
        })
        .cloned()
}

/// Flip one agent's remote-control switch.
///
/// Enabling installs the DSH plugin when needed, registers the live agent and
/// only then marks it checked. Disabling clears only the sharing flag; it never
/// detaches or forgets the agent. Both paths return a freshly recomputed list.
#[tauri::command]
pub async fn set_source_remote_enabled<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<Vec<SourceView>, CommandError> {
    let result = state.toggle_owner_agent(&id, enabled).await;
    notify_changed(&app);
    result
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum CodexConnectionView {
    Connected {
        sources: Vec<SourceView>,
    },
    Setup {
        #[serde(flatten)]
        instructions: crate::codex_setup::Instructions,
    },
}

/// Owner-only setup action. Starting and restarting Codex stay with the
/// selected client. This command connects and shares an existing socket.
#[tauri::command]
pub async fn connect_codex(
    state: State<'_, AppState>,
    id: String,
) -> Result<CodexConnectionView, CommandError> {
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let source = codex_source(state.products(), &hub, &discovered, &id).ok_or_else(|| {
        "This Codex profile is no longer available. Refresh agents and try again.".to_owned()
    })?;
    if source.candidate.live {
        let source_id = source_owner_id(&source);
        cache_sources(state.inner(), &discovered);
        return enable_source(state.inner(), &source_id)
            .await
            .map(|sources| CodexConnectionView::Connected { sources });
    }
    let profile = source
        .candidate
        .locator
        .as_deref()
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "The Codex profile is unavailable.".to_owned())?;
    let socket = source
        .candidate
        .endpoint
        .descriptor
        .strip_prefix("unix:")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "Hub needs a local App Server socket to connect Codex.".to_owned())?;
    let instructions =
        tokio::task::spawn_blocking(move || crate::codex_setup::instructions(&profile, &socket))
            .await
            .map_err(|_| "Codex setup could not be prepared.".to_owned())?;
    Ok(CodexConnectionView::Setup { instructions })
}

/// The settings window calls this only after the owner confirms the launch.
#[tauri::command]
pub async fn restart_codex_client(
    state: State<'_, AppState>,
    id: String,
    client: crate::codex_setup::Client,
) -> Result<(), CommandError> {
    static RESTART: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _restart = RESTART
        .try_lock()
        .map_err(|_| "Codex is already being opened.")?;
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let source = codex_source(state.products(), &hub, &discovered, &id)
        .ok_or("This Codex profile is no longer available.")?;
    let profile = source
        .candidate
        .locator
        .as_deref()
        .map(std::path::PathBuf::from)
        .ok_or("The Codex profile is unavailable.")?;
    let socket = source
        .candidate
        .endpoint
        .descriptor
        .strip_prefix("unix:")
        .map(std::path::PathBuf::from)
        .ok_or("Hub needs a local App Server socket to connect Codex.")?;
    crate::codex_setup::restart(profile, socket, client)
        .await
        .map_err(CommandError::from)
}

pub(crate) async fn enable_source(
    state: &AppState,
    id: &str,
) -> Result<Vec<SourceView>, CommandError> {
    // Sharing state is scoped to the Cloud authority. While Cloud is selected
    // but no account session is active, the Hub only has a placeholder
    // Standalone authority; accepting a toggle here would silently discard it
    // as soon as the owner signs in.
    let settings = state.service_settings();
    if settings.mode == "cloud" && settings.account_email.is_none() {
        return Err("Sign in to WhaleRein Cloud before enabling remote control.".into());
    }
    let hub = state.hub()?;
    let products = state.products();
    let mut candidate = cached_source(state, id);
    let catalog = hub.owner_catalog()?;
    if candidate.is_none() {
        candidate = hub.discover().await?.into_iter().find(|source| {
            hub.agent_for_source(source).as_deref() == Some(id) || source_owner_id(source) == id
        });
    }
    if let Some(source) = candidate.as_ref() {
        if let Some(ext) = products.get(&source.product_key) {
            ext.check_ready_to_enable(source).await?;
        }
    }
    let registered = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    )
    .is_some();

    // A catalog row already passed verified registration, so its plugin is
    // installed. Only an unregistered discovery candidate can need setup.
    if !registered {
        let source = candidate
            .as_ref()
            .ok_or_else(|| "This agent is not available. Refresh and try again.".to_string())?;
        if source.candidate.agent_key.is_empty() {
            return Err(
                "Open the Agent with a durable profile before enabling remote control.".into(),
            );
        }
        if let Some(ext) = products.get(&source.product_key) {
            match ext.prepare_for_enable(source).await {
                SetupPreparation::Ready => {}
                SetupPreparation::Failed(detail) => return Err(detail.into()),
                SetupPreparation::NeedsRestart => {
                    let views = source_views(state).await?;
                    return Ok(mark_needs_restart(
                        views,
                        source,
                        hub.agent_for_source(source).as_deref(),
                    ));
                }
                SetupPreparation::Rediscover => {
                    // Rediscover the profile before promising that it is ready.
                    let discovered = hub.discover().await?;
                    cache_sources(state, &discovered);
                    match discovered
                        .iter()
                        .find(|entry| {
                            entry.product_key == source.product_key
                                && entry.candidate.agent_key == source.candidate.agent_key
                        })
                        .filter(|entry| entry.candidate.live)
                    {
                        Some(fresh) => candidate = Some(fresh.clone()),
                        None => {
                            let views =
                                build_views_with(products, &discovered, &catalog, |source| {
                                    hub.agent_for_source(source)
                                });
                            return Ok(mark_needs_restart(
                                views,
                                source,
                                hub.agent_for_source(source).as_deref(),
                            ));
                        }
                    }
                }
            }
        }
    }

    if let Some(source) = candidate.as_ref() {
        let existing = hub.agent_for_source(source);
        let needs_attach = existing
            .as_ref()
            .is_none_or(|id| !hub.has_source_incarnation(id, source));
        if needs_attach {
            if !source.candidate.live {
                return Err("Connect this agent before enabling sharing.".into());
            }
            hub.attach(source).await?;
        }
    }

    let catalog = hub.owner_catalog()?;
    let public_id = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    )
    .ok_or_else(|| "The agent could not be registered. Start it again and retry.".to_string())?;
    hub.set_checked(&public_id, true)?;
    state.wake_supervisor();
    source_views(state).await
}

pub(crate) async fn disable_source(
    state: &AppState,
    id: &str,
) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    let candidate = cached_source(state, id);
    let catalog = hub.owner_catalog()?;
    if let Some(public_id) = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    ) {
        hub.set_checked(&public_id, false)?;
    }
    // An unknown or never-registered id is already off. Recompute anyway so
    // this path is idempotent and still returns authoritative state.
    state.wake_supervisor();
    source_views(state).await
}

#[cfg(test)]
mod toggle_tests {
    use super::*;
    use crate::test_support::standalone_app;
    use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
    use whalerein_hub::StoreKind;

    #[tokio::test]
    async fn disabling_a_registered_source_clears_only_the_share_flag() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        let hub = state.hub().expect("hub");
        hub.register_adapter(std::sync::Arc::new(SyntheticAdapter::new(vec![
            SyntheticInstanceSpec::new(
                "synthetic-registration",
                "Synthetic · web",
                "synthetic-fingerprint",
                StoreKind::Isolated,
            ),
        ])))
        .expect("adapter registration");
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        let enabled = enable_source(state.inner(), &registered.public_id)
            .await
            .expect("enable registered source");
        assert!(enabled.iter().any(|row| row.remote_enabled));
        let disabled = disable_source(state.inner(), &registered.public_id)
            .await
            .expect("disable registered source");
        assert!(disabled.iter().all(|row| !row.remote_enabled));
        assert!(hub
            .catalog(&whalerein_hub::DeviceId::parse("owner").unwrap())
            .is_err());
    }

    #[tokio::test]
    async fn enabling_sharing_requires_a_signed_in_cloud_session() {
        use crate::service::Mode;
        use crate::test_support::{start_runtime, MockApp};

        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = start_runtime(&app).await;
        let state = app.state();
        let hub = state.hub().expect("hub");
        hub.register_adapter(std::sync::Arc::new(SyntheticAdapter::new(vec![
            SyntheticInstanceSpec::new(
                "synthetic-registration",
                "Synthetic · web",
                "synthetic-fingerprint",
                StoreKind::Isolated,
            ),
        ])))
        .expect("adapter registration");
        let source = hub.discover().await.unwrap().remove(0);
        let owner_id = source_owner_id(&source);

        let error = enable_source(state.inner(), &owner_id)
            .await
            .expect_err("signed-out Cloud must not accept a sharing toggle");
        assert_eq!(
            error.message,
            "Sign in to WhaleRein Cloud before enabling remote control."
        );
        assert!(hub.owner_catalog().unwrap().iter().all(|row| !row.checked));

        app.configure(
            Mode::Cloud,
            Some(crate::auth::test_account("owner@example.test")),
        );
        let rows = enable_source(state.inner(), &owner_id)
            .await
            .expect("signed-in Cloud may share");
        assert!(rows.iter().any(|row| row.remote_enabled));
    }
}
