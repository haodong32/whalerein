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
            if !source.candidate.live {
                return Err("Connect this agent before enabling sharing.".into());
            }
            hub.attach(source).await?;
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
}
