use super::*;

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, CommandError> {
    source_views(state.inner()).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppServerSetupView {
    sources: Vec<SourceView>,
    restart_required: bool,
}

/// Install or repair the App Server for the discovery row's exact DSH profile.
#[tauri::command]
pub async fn apply_dsh_app_server(
    state: State<'_, AppState>,
    id: String,
) -> Result<AppServerSetupView, CommandError> {
    let hub = state.hub()?;
    let dsh = state
        .products()
        .dsh()
        .ok_or("The DSH App Server is unavailable.")?;
    let source = dsh_source(&hub, hub.discover().await?, &id)
        .ok_or("This DSH profile is no longer available.")?;
    let restart_required = dsh.apply_bundled_app_server(&source.candidate).await?;
    state.wake_supervisor();
    Ok(AppServerSetupView {
        sources: source_views(state.inner()).await?,
        restart_required,
    })
}

/// Install or repair the App Server for the discovery row's exact OpenCode
/// profile. The plugin file is global, but a repair still targets the
/// discovered row so the reply refreshes the same projection.
#[tauri::command]
pub async fn apply_opencode_app_server(
    state: State<'_, AppState>,
    id: String,
) -> Result<AppServerSetupView, CommandError> {
    let hub = state.hub()?;
    let opencode = state
        .products()
        .opencode()
        .ok_or("The OpenCode App Server is unavailable.")?;
    let source = product_source(&hub, hub.discover().await?, &id, "opencode")
        .ok_or("This OpenCode profile is no longer available.")?;
    let restart_required = opencode.apply_bundled_app_server(&source.candidate).await?;
    state.wake_supervisor();
    Ok(AppServerSetupView {
        sources: source_views(state.inner()).await?,
        restart_required,
    })
}

/// Force-reinstall the bundled App Server plugin for a discovered DSH or
/// OpenCode row.
#[tauri::command]
pub async fn reinstall_app_server<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    product: String,
    id: String,
) -> Result<AppServerSetupView, CommandError> {
    let result = reinstall_app_server_inner(state.inner(), &product, &id).await;
    if result.is_ok() {
        notify_changed(&app);
    }
    result
}

pub(crate) async fn reinstall_app_server_inner(
    state: &AppState,
    product: &str,
    id: &str,
) -> Result<AppServerSetupView, CommandError> {
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let restart_required = match product {
        "dsh" => {
            let dsh = state
                .products()
                .dsh()
                .ok_or("The DSH App Server is unavailable.")?;
            let source = dsh_source(&hub, discovered, id)
                .ok_or("This DSH profile is no longer available.")?;
            dsh.reinstall_bundled_app_server(&source.candidate).await?
        }
        "opencode" => {
            let opencode = state
                .products()
                .opencode()
                .ok_or("The OpenCode App Server is unavailable.")?;
            let source = product_source(&hub, discovered, id, "opencode")
                .ok_or("This OpenCode profile is no longer available.")?;
            opencode
                .reinstall_bundled_app_server(&source.candidate)
                .await?
        }
        _ => return Err("This agent does not use a managed App Server plugin.".into()),
    };
    state.wake_supervisor();
    Ok(AppServerSetupView {
        sources: source_views(state).await?,
        restart_required,
    })
}

/// Remove the bundled App Server plugin for a discovered DSH or OpenCode row.
///
/// Any active remote-control sharing on the affected agent(s) is disabled
/// before the plugin is removed so the supervisor stops trying to reconnect.
#[tauri::command]
pub async fn uninstall_app_server<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    product: String,
    id: String,
) -> Result<AppServerSetupView, CommandError> {
    let result = uninstall_app_server_inner(state.inner(), &product, &id).await;
    if result.is_ok() {
        notify_changed(&app);
    }
    result
}

pub(crate) async fn uninstall_app_server_inner(
    state: &AppState,
    product: &str,
    id: &str,
) -> Result<AppServerSetupView, CommandError> {
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let (restart_required, affected) = match product {
        "dsh" => {
            let dsh = state
                .products()
                .dsh()
                .ok_or("The DSH App Server is unavailable.")?;
            let source = dsh_source(&hub, discovered, id)
                .ok_or("This DSH profile is no longer available.")?;
            let restart_required = dsh.uninstall_bundled_app_server(&source.candidate).await?;
            (restart_required, vec![source])
        }
        "opencode" => {
            let opencode = state
                .products()
                .opencode()
                .ok_or("The OpenCode App Server is unavailable.")?;
            let all_opencode: Vec<_> = discovered
                .iter()
                .filter(|source| source.product_key == "opencode")
                .cloned()
                .collect();
            let source = product_source(&hub, discovered, id, "opencode")
                .ok_or("This OpenCode profile is no longer available.")?;
            let restart_required = opencode
                .uninstall_bundled_app_server(&source.candidate)
                .await?;
            // OpenCode uses one global plugin file shared by all workspaces.
            (restart_required, all_opencode)
        }
        _ => return Err("This agent does not use a managed App Server plugin.".into()),
    };
    {
        let _ops = state.lock_service_ops().await;
        disable_after_uninstall(&hub, product, &affected);
        state.sync_sleep_guard();
    }
    state.wake_supervisor();
    Ok(AppServerSetupView {
        sources: source_views(state).await?,
        restart_required,
    })
}

fn disable_after_uninstall(hub: &whalerein_hub::Hub, product: &str, sources: &[DiscoveredSource]) {
    let Ok(catalog) = hub.owner_catalog() else {
        return;
    };
    if product == "opencode" {
        // OpenCode uses one global plugin file shared across all workspaces,
        // including closed/offline workspaces absent from `discover()`.
        for entry in catalog
            .iter()
            .filter(|entry| entry.product_key == "opencode")
        {
            if entry.checked {
                let _ = hub.set_checked(&entry.public_id, false);
            }
            if entry.connected {
                let _ = hub.mark_offline(&entry.public_id);
            }
        }
        return;
    }
    for source in sources {
        if let Some(public_id) = hub.agent_for_source(source) {
            if catalog
                .iter()
                .any(|entry| entry.public_id == public_id && entry.checked)
            {
                let _ = hub.set_checked(&public_id, false);
            }
            if hub.has_source_incarnation(&public_id, source) {
                let _ = hub.mark_offline(&public_id);
            }
        }
    }
}

/// Find the discovered profile of one product a setup action targets.
pub(crate) fn product_source(
    hub: &whalerein_hub::Hub,
    discovered: Vec<DiscoveredSource>,
    id: &str,
    product: &str,
) -> Option<DiscoveredSource> {
    discovered.into_iter().find(|source| {
        source.product_key == product
            && (source_owner_id(source) == id
                || hub.agent_for_source(source).as_deref() == Some(id))
    })
}

/// Find the discovered DSH profile a setup action targets.
pub(crate) fn dsh_source(
    hub: &whalerein_hub::Hub,
    discovered: Vec<DiscoveredSource>,
    id: &str,
) -> Option<DiscoveredSource> {
    product_source(hub, discovered, id, "dsh")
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
    // An un-enrolled Standalone Hub runs on the installation-id placeholder
    // authority. Enrolling a self-hosted server binds the Access-origin
    // authority, so sharing writes wait until a server is connected.
    if settings.mode == "standalone" && settings.standalone.is_none() {
        return Err("Connect a self-hosted server before enabling remote control.".into());
    }
    let hub = state.hub()?;
    let target = ensure_sharing_authority(state, &hub)?;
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

    // The awaits above can span a mode switch, sign-out or Cloud account
    // change. Serialize the state mutation with those paths and revalidate the
    // authority captured at entry immediately before the attach and the
    // checked write.
    let ops = state.lock_service_ops().await;
    ensure_sharing_authority_unchanged(state, &hub, &target)?;
    if let Some(source) = candidate.as_ref() {
        let existing = hub.agent_for_source(source);
        let needs_attach = existing
            .as_ref()
            .is_none_or(|id| !hub.has_source_incarnation(id, source));
        if needs_attach {
            // A passive source must already be running, while a source whose
            // adapter owns a managed runtime (Codex app-server) may be started
            // lazily by the attach itself.
            if !source.candidate.live && !source.can_start {
                return Err("Connect this agent before enabling sharing.".into());
            }
            // A product that knows its own sign-in flow explains an
            // authorization failure instead of showing a generic error.
            if let Err(error) = hub.attach(source).await {
                if let Some(ext) = products.get(&source.product_key) {
                    if let Some(detail) = ext.attach_failure_detail(&error, source) {
                        return Err(CommandError {
                            code: "forbidden",
                            message: detail,
                        });
                    }
                }
                return Err(error.into());
            }
        }
    }
    ensure_sharing_authority_unchanged(state, &hub, &target)?;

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
    drop(ops);
    state.wake_supervisor();
    source_views(state).await
}

pub(crate) async fn disable_source(
    state: &AppState,
    id: &str,
) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    // No awaits between the authority check and the checked write: hold the
    // service guard so a mode switch or sign-out cannot interleave.
    let ops = state.lock_service_ops().await;
    let _ = ensure_sharing_authority(state, &hub)?;
    let mut candidate = cached_source(state, id);
    let catalog = hub.owner_catalog()?;
    let public_id = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    );
    if let Some(public_id) = public_id.as_ref() {
        hub.set_checked(public_id, false)?;
    }
    // Clearing the switch is enough for a passive source: its connection is
    // owned elsewhere. A restartable source (Codex app-server) owns a child
    // process that only exists while the Hub holds the live incarnation, so
    // release it after the checked flag is cleared. The supervisor will not
    // start it again because the Agent is no longer checked.
    if candidate.is_none() {
        candidate = hub.discover().await.ok().and_then(|discovered| {
            discovered.into_iter().find(|source| {
                source_owner_id(source) == id || hub.agent_for_source(source).as_deref() == Some(id)
            })
        });
    }
    if let Some(source) = candidate.as_ref().filter(|source| source.can_start) {
        if let Some(agent_id) = hub.agent_for_source(source) {
            if hub.has_source_incarnation(&agent_id, source) {
                // Idempotent for an Agent that was already released.
                let _ = hub.mark_offline(&agent_id);
            }
        }
    }
    drop(ops);
    // An unknown or never-registered id is already off. Recompute anyway so
    // this path is idempotent and still returns authoritative state.
    state.wake_supervisor();
    source_views(state).await
}

/// The authority a sharing toggle captured when it started, so awaited work can
/// prove it still targets the same selection before writing checked state.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SharingTarget {
    mode: whalerein_hub::ServiceMode,
    authority: Option<String>,
    signed_in: bool,
}

/// Reject a sharing change unless the Hub is bound to the authority the
/// selected service mode writes to, returning that authority target.
///
/// A Cloud-selected Hub starts on the placeholder Standalone authority until
/// Cloud revalidation and enrollment bind the account's Cloud authority. A
/// toggle accepted during that window mutates the placeholder namespace and is
/// silently lost (or later reappears in Standalone mode) as soon as the Hub
/// switches authority.
fn ensure_sharing_authority(
    state: &AppState,
    hub: &whalerein_hub::Hub,
) -> Result<Option<SharingTarget>, CommandError> {
    let settings = state.service_settings();
    let expected = match settings.mode.as_str() {
        "cloud" => whalerein_hub::ServiceMode::Cloud,
        "standalone" => whalerein_hub::ServiceMode::Standalone,
        _ => return Ok(None),
    };
    if expected == whalerein_hub::ServiceMode::Standalone && settings.standalone.is_none() {
        return Err("Connect a self-hosted server before changing remote control.".into());
    }
    let status = hub.service_status();
    let target = SharingTarget {
        mode: expected,
        authority: status.authority,
        signed_in: settings.account_email.is_some(),
    };
    if status.mode == Some(expected) {
        return Ok(Some(target));
    }
    if expected == whalerein_hub::ServiceMode::Cloud {
        if settings.account_email.is_none() {
            return Err("Sign in to WhaleRein Cloud before changing remote control.".into());
        }
        return Err(
            "Wait for WhaleRein Hub to connect to WhaleRein Cloud before changing remote control."
                .into(),
        );
    }
    if status.mode == Some(whalerein_hub::ServiceMode::Cloud) {
        return Err(
            "Wait for WhaleRein Hub to finish switching modes before changing remote control."
                .into(),
        );
    }
    // No authority is bound yet (for example a Hub that failed before
    // selecting one); the command path below reports its own authority error.
    Ok(Some(target))
}

/// Reject a toggle whose awaited work crossed a mode switch, sign-out or Cloud
/// account change. Called under `service_ops` immediately before attach and
/// before the checked write.
fn ensure_sharing_authority_unchanged(
    state: &AppState,
    hub: &whalerein_hub::Hub,
    expected: &Option<SharingTarget>,
) -> Result<(), CommandError> {
    if &ensure_sharing_authority(state, hub)? == expected {
        return Ok(());
    }
    Err(
        "The Hub's service mode or account changed before this change was applied. Refresh and try again."
            .into(),
    )
}

#[cfg(test)]
mod toggle_tests {
    use super::*;
    use crate::test_support::{enrolled_standalone_app, standalone_app};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tauri::Manager;
    use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
    use whalerein_hub::StoreKind;
    use whalerein_hub::{AdapterError, AgentAdapter, AgentCandidate, AttachedInstance};

    /// Synthetic source whose discovery waits until the test releases it, so a
    /// service-mode change can be driven while `enable_source` is parked inside
    /// its first awaited operation.
    struct HeldDiscoveryAdapter {
        inner: Arc<SyntheticAdapter>,
        entered: AtomicUsize,
        release: tokio::sync::watch::Sender<bool>,
    }

    impl HeldDiscoveryAdapter {
        fn new() -> Arc<Self> {
            let (release, _) = tokio::sync::watch::channel(false);
            Arc::new(Self {
                inner: Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
                    "synthetic-registration",
                    "Synthetic · web",
                    "synthetic-fingerprint",
                    StoreKind::Isolated,
                )])),
                entered: AtomicUsize::new(0),
                release,
            })
        }

        async fn wait_entered(&self, expected: usize) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.entered.load(Ordering::Acquire) < expected {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {expected} held discoveries"
                );
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }

        fn release(&self) {
            self.release.send_replace(true);
        }
    }

    #[async_trait::async_trait]
    impl AgentAdapter for HeldDiscoveryAdapter {
        fn product_key(&self) -> &'static str {
            "synthetic"
        }

        async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
            // Subscribe before announcing entry so a release cannot land
            // between the count and the wait.
            let mut release = self.release.subscribe();
            self.entered.fetch_add(1, Ordering::AcqRel);
            release
                .wait_for(|released| *released)
                .await
                .map_err(|_| AdapterError::Internal("held discovery was cancelled".into()))?;
            self.inner.discover().await
        }

        async fn attach(
            &self,
            candidate: &AgentCandidate,
        ) -> Result<AttachedInstance, AdapterError> {
            self.inner.attach(candidate).await
        }
    }

    fn register_held_adapter(hub: &Arc<whalerein_hub::Hub>) -> Arc<HeldDiscoveryAdapter> {
        let adapter = HeldDiscoveryAdapter::new();
        hub.register_adapter(adapter.clone())
            .expect("adapter registration");
        adapter
    }

    fn spawn_enable(
        app: &crate::test_support::MockApp,
        id: &str,
    ) -> tokio::task::JoinHandle<Result<Vec<SourceView>, CommandError>> {
        let handle = app.handle();
        let id = id.to_owned();
        tokio::spawn(async move {
            let state = handle.state::<AppState>();
            enable_source(state.inner(), &id).await
        })
    }

    #[tokio::test]
    async fn enabling_sharing_requires_a_bound_self_hosted_server() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        let hub = state.hub().expect("hub");
        hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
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

        // Un-enrolled Standalone runs on the installation-id placeholder
        // authority; enrolling binds the Access-origin authority, so a checked
        // row written now would be silently lost on bind (and resurface after
        // a later disconnect, just like the Cloud placeholder case).
        let error = enable_source(state.inner(), &owner_id)
            .await
            .expect_err("un-enrolled Standalone must not accept a sharing toggle");
        assert_eq!(
            error.message,
            "Connect a self-hosted server before enabling remote control."
        );
        assert!(hub.owner_catalog().unwrap().iter().all(|row| !row.checked));

        // Binding a server must not inherit or resurrect any placeholder state.
        crate::test_support::connect_profile(&app, crate::test_support::local_profile())
            .await
            .unwrap();
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if !hub.owner_catalog().unwrap().is_empty() {
                break;
            }
        }
        let rows = source_views(state.inner()).await.unwrap();
        assert!(
            rows.iter().all(|row| !row.remote_enabled),
            "no placeholder sharing state may appear after binding a server: {rows:?}"
        );
        state
            .disconnect_standalone_server(app.handle())
            .await
            .unwrap();
        let rows = source_views(state.inner()).await.unwrap();
        assert!(
            rows.iter().all(|row| !row.remote_enabled),
            "no pre-enrollment sharing state may resurface after a disconnect: {rows:?}"
        );
    }

    #[tokio::test]
    async fn disabling_a_registered_source_clears_only_the_share_flag() {
        let (app, _runtime) = enrolled_standalone_app().await;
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
        // A signed-in Cloud session is only usable for sharing once the Hub is
        // bound to the account's Cloud authority rather than the placeholder
        // Standalone authority it started on.
        hub.set_authority(
            whalerein_hub::AuthorityId::cloud("workspace-test", "local").unwrap(),
            whalerein_hub::ServiceMode::Cloud,
        )
        .unwrap();
        let rows = enable_source(state.inner(), &owner_id)
            .await
            .expect("signed-in Cloud may share");
        assert!(rows.iter().any(|row| row.remote_enabled));
    }

    #[tokio::test]
    async fn cloud_sharing_waits_for_the_cloud_authority() {
        use crate::service::Mode;
        use crate::test_support::{start_runtime, MockApp};

        let app = MockApp::new();
        // Signed in, but the Hub still runs on the placeholder Standalone
        // authority from startup while Cloud revalidation/enrollment is
        // pending or offline.
        app.configure(
            Mode::Cloud,
            Some(crate::auth::test_account("owner@example.test")),
        );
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
            .expect_err("a toggle outside the Cloud authority must not be accepted");
        assert_eq!(
            error.message,
            "Wait for WhaleRein Hub to connect to WhaleRein Cloud before changing remote control."
        );
        assert!(
            hub.owner_catalog().unwrap().iter().all(|row| !row.checked),
            "no sharing state may be written to the placeholder authority"
        );

        hub.set_authority(
            whalerein_hub::AuthorityId::cloud("workspace-test", "local").unwrap(),
            whalerein_hub::ServiceMode::Cloud,
        )
        .unwrap();
        let rows = enable_source(state.inner(), &owner_id)
            .await
            .expect("a Cloud-bound Hub may share");
        assert!(rows.iter().any(|row| row.remote_enabled));
    }

    #[tokio::test]
    async fn cloud_disabling_waits_for_the_cloud_authority() {
        use crate::service::Mode;
        use crate::test_support::{start_runtime, MockApp};

        let app = MockApp::new();
        app.configure(
            Mode::Cloud,
            Some(crate::auth::test_account("owner@example.test")),
        );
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
        let registered = hub.attach(&source).await.unwrap();
        hub.set_checked(&registered.public_id, true).unwrap();

        let error = disable_source(state.inner(), &registered.public_id)
            .await
            .expect_err(
                "a Cloud-selected Hub on the placeholder authority must not report a disable",
            );
        assert_eq!(
            error.message,
            "Wait for WhaleRein Hub to connect to WhaleRein Cloud before changing remote control."
        );
        assert!(
            hub.owner_catalog().unwrap().iter().all(|row| row.checked),
            "the placeholder authority's sharing state must remain untouched"
        );
    }

    #[tokio::test]
    async fn sharing_authority_mode_switch_during_enable_does_not_write_the_placeholder() {
        let (app, _runtime) = enrolled_standalone_app().await;
        let state = app.state();
        let hub = state.hub().expect("hub");
        let adapter = register_held_adapter(&hub);

        let enable = spawn_enable(&app, "synthetic-registration");
        // The supervisor's reconciliation also awaits discovery. Waiting for
        // both entries proves `enable_source` passed its entry guard and is
        // parked inside an awaited operation.
        state.wake_supervisor();
        adapter.wait_entered(2).await;

        // Select Cloud while the Standalone toggle is in flight. The Hub keeps
        // its placeholder Standalone authority until Cloud enrollment binds the
        // account's Cloud authority.
        crate::commands::switch_service_mode(
            app.handle(),
            state.clone(),
            "cloud".to_string(),
            "production".to_string(),
        )
        .await
        .expect("mode switch");
        assert_eq!(state.service_settings().mode, "cloud");
        assert_eq!(
            hub.service_status().mode,
            Some(whalerein_hub::ServiceMode::Standalone),
            "a Cloud-selected Hub starts on the placeholder Standalone authority"
        );

        adapter.release();
        let result = enable.await.expect("enable task");
        let checked = hub
            .owner_catalog()
            .unwrap()
            .iter()
            .filter(|row| row.checked)
            .count();
        assert!(
            result.is_err(),
            "a toggle started for Standalone must not be applied after selecting Cloud: {result:?}"
        );
        assert_eq!(
            checked, 0,
            "the placeholder authority must not receive the checked state"
        );
    }

    #[tokio::test]
    async fn sharing_authority_switch_during_enable_does_not_write_the_previous_authority() {
        use crate::service::Mode;
        use crate::test_support::{start_runtime, MockApp};

        let app = MockApp::new();
        app.configure(
            Mode::Cloud,
            Some(crate::auth::test_account("owner@example.test")),
        );
        let _runtime = start_runtime(&app).await;
        let state = app.state();
        let hub = state.hub().expect("hub");
        hub.set_authority(
            whalerein_hub::AuthorityId::cloud("workspace-test", "local").unwrap(),
            whalerein_hub::ServiceMode::Cloud,
        )
        .unwrap();
        let adapter = register_held_adapter(&hub);

        let enable = spawn_enable(&app, "synthetic-registration");
        state.wake_supervisor();
        adapter.wait_entered(2).await;

        crate::commands::switch_service_mode(
            app.handle(),
            state.clone(),
            "standalone".to_string(),
            "production".to_string(),
        )
        .await
        .expect("mode switch");
        assert_eq!(state.service_settings().mode, "standalone");
        assert_eq!(
            hub.service_status().mode,
            Some(whalerein_hub::ServiceMode::Standalone)
        );

        adapter.release();
        let result = enable.await.expect("enable task");
        let checked = hub
            .owner_catalog()
            .unwrap()
            .iter()
            .filter(|row| row.checked)
            .count();
        assert!(
            result.is_err(),
            "a toggle started for the Cloud authority must not be applied to Standalone: {result:?}"
        );
        assert_eq!(
            checked, 0,
            "the Standalone authority must not receive the Cloud toggle"
        );
    }

    #[tokio::test]
    async fn disable_waits_for_an_in_progress_service_change() {
        let (app, _runtime) = enrolled_standalone_app().await;
        let state = app.state();
        let hub = state.hub().expect("hub");
        hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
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
        hub.set_checked(&registered.public_id, true).unwrap();
        let public_id = registered.public_id;

        // Mode switches and sign-out hold the service guard. A toggle must not
        // read and write the checked set while one of them is in flight.
        let guard = state.lock_service_ops().await;
        let handle = app.handle();
        let mut disable = tokio::spawn(async move {
            let state = handle.state::<AppState>();
            disable_source(state.inner(), &public_id).await
        });
        let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut disable).await;
        assert!(
            early.is_err(),
            "disable_source must wait for the service guard before writing"
        );
        assert!(hub.owner_catalog().unwrap().iter().all(|row| row.checked));

        drop(guard);
        let rows = disable.await.expect("disable task").expect("disable");
        assert!(rows.iter().all(|row| !row.remote_enabled));
        assert!(hub.owner_catalog().unwrap().iter().all(|row| !row.checked));
    }

    #[tokio::test]
    async fn app_server_reinstall_and_uninstall_validate_products_and_round_trip() {
        let (app, _runtime) = enrolled_standalone_app().await;
        let state = app.state();
        let hub = state.hub().expect("hub");

        // Non-plugin products are rejected cleanly.
        assert_eq!(
            reinstall_app_server_inner(state.inner(), "codex", "any")
                .await
                .err()
                .map(|e| e.message),
            Some("This agent does not use a managed App Server plugin.".into())
        );
        assert_eq!(
            uninstall_app_server_inner(state.inner(), "codex", "any")
                .await
                .err()
                .map(|e| e.message),
            Some("This agent does not use a managed App Server plugin.".into())
        );

        // Missing adapters report unavailability.
        assert!(reinstall_app_server_inner(state.inner(), "dsh", "missing")
            .await
            .is_err());
        assert!(uninstall_app_server_inner(state.inner(), "dsh", "missing")
            .await
            .is_err());

        // Wire an OpenCode adapter with a real bundle and product home.
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundle");
        let home = root.path().join("opencode-home");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            bundle.join("whalerein-opencode-app-server.mjs"),
            crate::test_support::opencode_plugin_source(),
        )
        .unwrap();
        let opencode = Arc::new(
            whalerein_hub_opencode::OpencodeAdapter::new(
                whalerein_hub_opencode::config(bundle).with_product_home(home.clone()),
            )
            .expect("opencode adapter"),
        );
        hub.register_adapter(opencode.clone()).unwrap();
        state.products().set_opencode(Some(opencode.clone()));

        // Install directly via the adapter, then exercise reinstall + uninstall
        // through the desktop command helpers.
        let discovered = hub.discover().await.unwrap();
        let Some(row) = discovered
            .iter()
            .find(|source| source.product_key == "opencode")
        else {
            // OpenCode binary is not present on this host; command validation
            // above still ran.
            return;
        };
        let row_id = source_owner_id(row);
        opencode
            .apply_bundled_app_server(&row.candidate)
            .await
            .expect("initial install");

        let reinstalled = reinstall_app_server_inner(state.inner(), "opencode", &row_id)
            .await
            .expect("reinstall");
        assert!(reinstalled.restart_required);

        let uninstalled = uninstall_app_server_inner(state.inner(), "opencode", &row_id)
            .await
            .expect("uninstall");
        assert!(!uninstalled.restart_required);
        assert!(
            !home
                .join("plugins/whalerein-opencode-app-server.js")
                .exists(),
            "uninstall must remove the plugin file"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn opencode_uninstall_clears_offline_registered_workspaces_and_syncs_sleep_guard() {
        let _guard = crate::test_support::env_lock();
        let (app, _runtime) = enrolled_standalone_app().await;
        let state = app.state();
        let hub = state.hub().expect("hub");

        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundle");
        let home = root.path().join("opencode-home");
        let binary = root.path().join("opencode");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            bundle.join("whalerein-opencode-app-server.mjs"),
            crate::test_support::opencode_plugin_source(),
        )
        .unwrap();
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        std::env::set_var(whalerein_hub_opencode::spec::OPENCODE_BIN_ENV, &binary);

        let opencode = Arc::new(
            whalerein_hub_opencode::OpencodeAdapter::new(
                whalerein_hub_opencode::config(bundle).with_product_home(home.clone()),
            )
            .expect("opencode adapter"),
        );

        // Register a wrapper adapter for "opencode" that first exposes a live
        // synthetic workspace (so we can register & check it), then switches to
        // delegating to the real `OpencodeAdapter` (so discover() returns only
        // `opencode-setup`, while the offline workspace stays in
        // `hub.owner_catalog()` with `checked == true`).
        struct OfflineOpencodeFixture {
            synthetic: SyntheticAdapter,
            real: Arc<whalerein_hub_opencode::OpencodeAdapter>,
            online: std::sync::atomic::AtomicBool,
        }
        #[async_trait::async_trait]
        impl AgentAdapter for OfflineOpencodeFixture {
            fn product_key(&self) -> &'static str {
                "opencode"
            }
            async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
                if self.online.load(Ordering::Acquire) {
                    let mut rows = self.synthetic.discover().await?;
                    for row in &mut rows {
                        row.product = "opencode".into();
                    }
                    Ok(rows)
                } else {
                    self.real.discover().await
                }
            }
            async fn attach(
                &self,
                candidate: &AgentCandidate,
            ) -> Result<AttachedInstance, AdapterError> {
                if self.online.load(Ordering::Acquire) {
                    let mut inner_candidate = candidate.clone();
                    inner_candidate.product = "synthetic".into();
                    let mut attached = self.synthetic.attach(&inner_candidate).await?;
                    attached.identity.product_key = "opencode".into();
                    Ok(attached)
                } else {
                    self.real.attach(candidate).await
                }
            }
        }

        let fixture = Arc::new(OfflineOpencodeFixture {
            synthetic: SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
                "opencode-workspace-offline",
                "OpenCode · offline-project",
                "opencode-fp-offline",
                StoreKind::Isolated,
            )]),
            real: opencode.clone(),
            online: std::sync::atomic::AtomicBool::new(true),
        });
        hub.register_adapter(fixture.clone()).unwrap();
        state.products().set_opencode(Some(opencode.clone()));

        let discovered = hub.discover().await.unwrap();
        let source = discovered
            .into_iter()
            .find(|s| s.product_key == "opencode")
            .expect("synthetic opencode workspace");
        let registered = hub.attach(&source).await.unwrap();
        hub.set_checked(&registered.public_id, true).unwrap();
        hub.mark_offline(&registered.public_id).unwrap();
        fixture.online.store(false, Ordering::Release);

        // Enable prevent_sleep and verify sleep guard is active while the
        // offline workspace is checked.
        state.set_prevent_sleep(true).await.unwrap();
        assert!(
            state.sleep_guard_active(),
            "sleep guard must be active while opencode workspace is checked"
        );

        let setup_rows = hub.discover().await.unwrap();
        let setup_row = setup_rows
            .iter()
            .find(|s| s.product_key == "opencode")
            .expect("opencode-setup row");
        opencode
            .apply_bundled_app_server(&setup_row.candidate)
            .await
            .expect("install opencode plugin");

        let result = uninstall_app_server_inner(state.inner(), "opencode", "opencode-setup").await;
        std::env::remove_var(whalerein_hub_opencode::spec::OPENCODE_BIN_ENV);
        result.expect("uninstall opencode plugin");

        let catalog = hub.owner_catalog().unwrap();
        let still_checked: Vec<_> = catalog
            .iter()
            .filter(|entry| entry.product_key == "opencode" && entry.checked)
            .collect();
        assert!(
            still_checked.is_empty(),
            "uninstalling opencode must uncheck all offline opencode workspaces: {still_checked:?}"
        );
        assert!(
            !state.sleep_guard_active(),
            "sleep guard must be released after uninstalling opencode clears the last checked workspace"
        );
    }
}
