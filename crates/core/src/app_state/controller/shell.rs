//! Shell, host connectivity, pairing and cloud-account intents.

use super::*;
use crate::app_state::backend::ShellLoadOptions;
use crate::app_state::scope::AccountScope;
use crate::app_state::stores::shell::select_active_host;

/// A refresh loads the shell at most twice: once, plus one retry when the Cloud
/// account fence moved while the first load was pending.
const SHELL_LOAD_ATTEMPTS: usize = 2;

/// Options for Bootstrap's authoritative control-plane shell read.
///
/// `/client/me` is deliberately skipped: on the Bootstrap path the Cloud
/// directory read is the authoritative Cloud session-revocation signal, and the
/// interactive sign-in verification still flows through `RefreshCloudAccount`.
/// The Host directory is still probed so the published Host list is
/// authoritative. `RefreshShell` keeps today's full read.
const BOOTSTRAP_SHELL_OPTIONS: ShellLoadOptions = ShellLoadOptions::cache_first();

/// Options for the cache-first shell read that runs before the first publish.
///
/// Both reads are local: no `/client/me` and no `/v1/hosts`. The live backend
/// serves the Host cache here, so Phase 1 of Bootstrap never awaits a network
/// read before it publishes.
const CACHE_FIRST_SHELL_OPTIONS: ShellLoadOptions = ShellLoadOptions::local_only();

impl AppController {
    pub(super) async fn refresh_shell(&self) -> AppResult<()> {
        self.refresh_shell_with(ShellLoadOptions::default()).await
    }

    /// Load the shell with explicit read options and own the shell `OpFence`.
    ///
    /// `RefreshShell` passes the default (authoritative) options; Bootstrap's
    /// control branch passes a read that skips `/client/me` while still probing
    /// the Host directory.
    async fn refresh_shell_with(&self, options: ShellLoadOptions) -> AppResult<()> {
        self.refresh_shell_with_floor(options, None).await
    }

    /// One shell load bound to an explicit recovery floor.
    ///
    /// `recovery_floor` is the access-failure sequence observed by the caller.
    /// `None` captures it in the same transition that starts the load (an ordinary
    /// foreground refresh). Bootstrap's control branch passes the sequence observed
    /// before the cold start began, so a grant failure proven by its own data branch
    /// can never be cleared by the same generation - even when that failure commit
    /// lands before this load starts.
    async fn refresh_shell_with_floor(
        &self,
        options: ShellLoadOptions,
        recovery_floor: Option<u64>,
    ) -> AppResult<()> {
        for attempt in 1..=SHELL_LOAD_ATTEMPTS {
            let (token, load, started_floor) = self.shared.mutate_mut(|state| {
                let floor = state.shell.access_failure_seq();
                (
                    state.scope(AccountScope::Same),
                    state.shell.begin_load(),
                    floor,
                )
            });
            let recovery_floor = recovery_floor.unwrap_or(started_floor);
            let expected = token.account_key().cloned();
            match self.shared.backend.load_shell_with(options).await {
                Ok(status) => {
                    let status_account = status
                        .cloud
                        .account
                        .as_ref()
                        .map(|account| (account.account_id.clone(), account.issuer.clone()));
                    let mut applied = false;
                    let mut superseded = false;
                    let may_discover_account =
                        expected.is_none() && status.signed_in && status_account.is_some();
                    self.shared.commit(&token, |state| {
                        if !state.shell.load_accepts(load) {
                            superseded = true;
                            return;
                        }
                        let account_matches = status_account.as_ref() == expected.as_ref();
                        if !account_matches
                            && !(may_discover_account && !state.shell.cloud_has_seen_account())
                        {
                            return;
                        }
                        state.apply_shell_load(load, recovery_floor, status);
                        applied = true;
                    });
                    if applied {
                        return Ok(());
                    }
                    if superseded || attempt == SHELL_LOAD_ATTEMPTS {
                        // Drop a stale result instead of reporting an error: a
                        // newer load or a concurrent account transition owns
                        // the shell, and its own outcome is authoritative.
                        self.shared.update(|state| state.shell.abandon_load(load));
                        return Ok(());
                    }
                }
                Err(error) => {
                    let error = AppError::from(error);
                    let mut applied = false;
                    let mut superseded = false;
                    self.shared.commit(&token, |state| {
                        if !state.shell.load_accepts(load) {
                            superseded = true;
                            return;
                        }
                        state.shell.fail_load(load, error.clone());
                        applied = true;
                    });
                    if applied {
                        return Err(error);
                    }
                    if superseded || attempt == SHELL_LOAD_ATTEMPTS {
                        self.shared.update(|state| state.shell.abandon_load(load));
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn connect_host(&self, host_id: &str) -> AppResult<()> {
        match self.shared.backend.connect_host(host_id).await {
            Ok(_) => {
                self.shared.update(|state| {
                    state.shell.set_active_host(Some(host_id.to_owned()));
                });
                self.refresh_shell().await
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    pub(super) async fn select_default_host(&self, host_id: &str) -> AppResult<()> {
        self.shared
            .backend
            .select_default_host(host_id)
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            state.shell.set_default_host(Some(host_id.to_owned()));
            state.shell.set_active_host(Some(host_id.to_owned()));
        });
        self.refresh_shell().await
    }

    pub(super) async fn start_host_monitor(&self, host_ids: Vec<String>) -> AppResult<()> {
        let mut hosts = Vec::new();
        for host_id in host_ids {
            if !host_id.is_empty() && !hosts.contains(&host_id) {
                hosts.push(host_id);
            }
        }
        self.shared.stop_host_monitor_task();
        if hosts.is_empty() {
            return Ok(());
        }
        let token = self.shared.identity_scope();
        let monitor_hosts = hosts.clone();
        let monitored_hosts_for_handle = hosts.clone();
        let mut subscription = self
            .shared
            .backend
            .start_host_monitor(hosts)
            .await
            .map_err(AppError::from)?;
        let shared = Arc::clone(&self.shared);
        // A (re)started monitor is a deliberate retrigger for a conversation
        // that turned recoverable while the Host stayed `Connected`: in that
        // case no transition snapshot arrives, so a transition-only rule would
        // leave it offline until a manual reconnect.
        for host_id in monitor_hosts {
            conversation::schedule_conversation_auto_reconnect(Arc::clone(&shared), host_id);
        }
        let mut catalog_rx = subscription.catalog_changes;
        let mut last_catalog_version: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_snapshot = subscription.changes.recv() => {
                        let Some(snapshot) = maybe_snapshot else {
                            break;
                        };
                        let host_id = snapshot.host_id.clone();
                        let now_connected = snapshot.state == crate::api::ConnectionState::Connected;
                        let mut should_reconcile = false;
                        let mut authority_lost = false;
                        let mut reconnected = false;
                        shared.commit(&token, |state| {
                            if !state.shell.has_host(&host_id)
                                && state.session_list.host_id() != host_id
                            {
                                return;
                            }
                            let was_authority_lost = state.shell.host_authority_lost(&host_id);
                            let prev = state.shell.apply_connection(snapshot);
                            if !was_authority_lost && state.shell.host_authority_lost(&host_id) {
                                authority_lost = true;
                            }
                            reconnected = now_connected
                                && prev.is_some_and(|p| {
                                    p != crate::api::ConnectionState::Connected
                                });
                            if now_connected
                                && state.session_list.host_id() == host_id
                                && (reconnected || state.session_list.needs_reconcile())
                            {
                                should_reconcile = true;
                            }
                        });
                        if authority_lost {
                            // A terminal authority loss must land the session
                            // revocation / Host removal without relying on a
                            // shell callback. One deduplicated background read,
                            // never inline in the projection lock.
                            Self::schedule_authority_refresh(Arc::clone(&shared));
                        }
                        if should_reconcile {
                            conversation::schedule_session_list_reconcile(
                                Arc::clone(&shared),
                                host_id.clone(),
                            );
                        }
                        // Only a real Disconnected -> Connected transition
                        // retries the conversation here. Repeated Connected
                        // snapshots must not reattach once per snapshot; the
                        // watch-end retry covers a still-connected Host.
                        if reconnected {
                            conversation::schedule_conversation_auto_reconnect(
                                Arc::clone(&shared),
                                host_id,
                            );
                        }
                    }
                    maybe_catalog = async {
                        match catalog_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let Some((host_id, version)) = maybe_catalog else {
                            catalog_rx = None;
                            continue;
                        };
                        if note_catalog_version(&mut last_catalog_version, &host_id, version) {
                            let (has_host, is_active_host) = {
                                let state = shared.state.lock().expect("app state");
                                (
                                    state.shell.has_host(&host_id),
                                    state.session_list.host_id() == host_id,
                                )
                            };
                            if !has_host && !is_active_host {
                                continue;
                            }
                            if is_active_host {
                                conversation::schedule_session_list_reconcile(
                                    Arc::clone(&shared),
                                    host_id.clone(),
                                );
                            }
                            shared.reset_watch_retry(&host_id);
                            conversation::schedule_conversation_auto_reconnect(
                                Arc::clone(&shared),
                                host_id,
                            );
                        }
                    }
                }
            }
        });
        *self.shared.host_monitor.lock().expect("host monitor") = Some(HostMonitorHandle {
            hosts: monitored_hosts_for_handle,
            task,
        });
        Ok(())
    }

    /// One cold-start entry point.
    ///
    /// Phase 1 reads only local state (config, account store, Host cache, the
    /// last/default Host's cached sessions) and publishes it in one transition,
    /// so the first snapshot the UI ever sees already carries Hosts and rows and
    /// no network read has been awaited. Phase 2 refreshes the authoritative
    /// shell and the Cloud directory on a control branch and starts the Host
    /// monitor plus the first session page on a data branch; the data branch
    /// never awaits the control plane. Both branches are fenced by one bootstrap
    /// generation, so a second `Bootstrap` supersedes the first cleanly.
    pub(super) async fn bootstrap(&self) -> AppResult<()> {
        // Hydrate Core's verified attachment copies before the first
        // conversation read so inline images render from disk immediately.
        self.restore_cached_attachments();
        // Hydrate the durable outbox before Phase 1 publishes so any
        // interrupted or failed sends from a previous process are immediately
        // visible when their session opens.
        if let Ok(loaded_outbox) = self.shared.backend.load_outbox_entries().await {
            if !loaded_outbox.is_empty() {
                let (to_persist, to_delete) = self.shared.mutate_mut(|state| {
                    state.outbox.hydrate_from_disk(loaded_outbox, |op_id| {
                        self.shared.backend.has_send_record(op_id)
                    })
                });
                for entry in to_persist {
                    let _ = self.shared.backend.save_outbox_entry(&entry).await;
                }
                for client_id in to_delete {
                    let _ = self.shared.backend.delete_outbox_entry(&client_id).await;
                }
            }
        }
        let generation = self.shared.begin_bootstrap();
        // Fence captured BEFORE the local reads: a forget/revoke or a Cloud
        // account transition while those reads are in flight must discard this
        // cache projection instead of letting it resurrect a forgotten profile.
        let (fence, authoritative_loads, recovery_floor, active_host) = {
            let state = self.shared.state.lock().expect("app state");
            (
                state.scope(AccountScope::Same),
                state.shell.authoritative_load_count(),
                state.shell.access_failure_seq(),
                state.shell.active_host_id().map(str::to_owned),
            )
        };
        let local = match self
            .shared
            .backend
            .load_shell_with(CACHE_FIRST_SHELL_OPTIONS)
            .await
        {
            Ok(status) => status,
            Err(error) => {
                // A local shell read failed (unreadable config or cache). There
                // is nothing to publish cache-first, so surface it as a failed
                // shell read and stop before spawning branches.
                let error = AppError::from(error);
                if self.shared.bootstrap_is_current(generation) {
                    self.shared.update(|state| state.shell.fail(error.clone()));
                }
                return Err(error);
            }
        };
        let target = bootstrap_target(&local, active_host.as_deref());
        let has_cloud_account = local.cloud.account.is_some();
        let cached_sessions = match target.as_deref() {
            Some(host_id) => self
                .shared
                .backend
                .cached_sessions(host_id)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        // The create-sheet seed is Host-scoped local state, so the cache-first
        // paint carries it too; the data branch reloads it with the first page.
        let cached_create_preference = match target.as_deref() {
            Some(host_id) => self.shared.backend.create_preference(host_id).await.ok(),
            None => None,
        };
        // One publish carries the cache-derived shell projection AND the cached
        // session page, so the UI never renders an empty list in between. The
        // commit goes through the fence and the bootstrap generation, so none of
        // the three things that can move under the local reads can be overwritten
        // by this older projection: an identity reset, a Cloud account
        // transition, or a newer Bootstrap / authoritative shell load.
        let Some(Some((scope, page_token))) = self.shared.commit(&fence, |state| {
            if !self.shared.bootstrap_is_current(generation) {
                return None;
            }
            // Another authoritative shell already landed while the local reads
            // were running (a foreground `RefreshShell` that started and finished);
            // its projection is newer than this cache read, so keep it. An
            // unrelated revision bump (for example a recorded access failure) must
            // not discard the cache projection.
            if state.shell.authoritative_load_count() != authoritative_loads
                && !state.shell.snapshot().loading
            {
                return None;
            }
            state.apply_cache_first(local);
            let page_token = target.as_deref().map(|host_id| {
                let page_token = state.session_list.begin_load(host_id);
                if let Some(preference) = cached_create_preference.as_ref() {
                    state.session_list.apply_create_preference(
                        host_id,
                        preference
                            .as_ref()
                            .map(|(agent_id, cwd)| (agent_id.as_str(), cwd.as_str())),
                    );
                }
                state.session_list.apply_cached(
                    page_token,
                    host_id,
                    &cached_sessions,
                    &std::collections::HashMap::new(),
                    &[],
                );
                page_token
            });
            // Captured AFTER the cache projection: the background branches belong
            // to the identity and account the cache just published, not to the
            // (possibly signed-out) pre-discovery state.
            Some((state.scope(AccountScope::Same), page_token))
        }) else {
            // Superseded while the local reads ran: publish nothing and start no
            // branch. The owner that moved (forget/revoke, account transition, a
            // newer bootstrap, or the authoritative shell) publishes its own
            // projection.
            return Ok(());
        };

        // Phase 2, control plane: authoritative shell + Cloud directory. The
        // directory read is the authoritative Cloud session-revocation signal on
        // this path, and it also spawns the gated node-quality probe inside the
        // live backend, so Bootstrap adds no separate probe scheduling.
        let shared = Arc::clone(&self.shared);
        let controller = self.clone();
        let control_scope = scope.clone();
        let control = tokio::spawn(async move {
            if !shared.bootstrap_is_current(generation) {
                return;
            }
            // Standalone and signed-out Cloud profiles have no account directory
            // to read: skip the guaranteed-failing pre-check and let the
            // authoritative shell read publish the right auth state.
            let directory = async {
                if has_cloud_account {
                    controller.cloud_directory().await
                } else {
                    Ok::<(), AppError>(())
                }
            };
            let (shell, directory) = tokio::join!(
                controller.refresh_shell_with_floor(BOOTSTRAP_SHELL_OPTIONS, Some(recovery_floor)),
                directory,
            );
            if !shared.bootstrap_is_current(generation) {
                return;
            }
            if let Err(error) = shell {
                shared.apply_background_access_failure(&control_scope, &error);
            }
            if let Err(error) = directory {
                shared.apply_background_access_failure(&control_scope, &error);
            }
        });
        self.shared
            .register_bootstrap_branch(generation, control, false, None);

        // Phase 2, data plane: never awaits the control plane. The Host list is
        // the Phase-1 cache list, and the connect path dials the persisted route
        // immediately instead of fetching it first; the control branch's
        // directory read is what reconciles a migrated route (retire the stale
        // handle and redial the new node), so no separate controller hook is
        // needed.
        let shared = Arc::clone(&self.shared);
        let controller = self.clone();
        let data_scope = scope;
        let data_host = target.clone();
        let data = tokio::spawn(async move {
            let Some(host_id) = target else {
                return;
            };
            if !shared.bootstrap_is_current(generation) {
                return;
            }
            // A foreground Resume already owns this Host's monitor and first
            // page; duplicating them would only restart the monitor and issue a
            // second page-one query.
            if shared.resume_in_flight(&host_id) {
                return;
            }
            // A cold start is a fresh connectivity epoch for the target Host:
            // clear its backoff and wake any sleeping reconnect wait.
            let _ = shared.backend.reset_reconnect(&host_id).await;
            if !shared.bootstrap_is_current(generation) {
                return;
            }
            if let Err(error) = controller.start_host_monitor(vec![host_id.clone()]).await {
                // The Phase-1 page token has no owner otherwise: fail it so the
                // list cannot stay `Loading` behind a monitor that never started.
                if let Some(token) = page_token {
                    shared.commit(&data_scope, |state| {
                        state.session_list.fail(token, error.clone());
                    });
                }
                shared.apply_background_access_failure(&data_scope, &error);
                return;
            }
            if let Err(error) = controller.load_sessions(&host_id).await {
                shared.apply_background_access_failure(&data_scope, &error);
            }
        });
        self.shared
            .register_bootstrap_branch(generation, data, true, data_host);
        Ok(())
    }

    /// Schedule the one background authoritative refresh a terminal Host
    /// authority loss needs.
    ///
    /// Deduplicated: while a refresh scheduled by the same signal is still
    /// running, another transition does not queue a second one. The load owns the
    /// shell `OpFence`, so a newer load supersedes it normally. The caller must
    /// not hold the state lock.
    fn schedule_authority_refresh(shared: Arc<Shared>) {
        let mut slot = shared.authority_refresh.lock().expect("authority refresh");
        if slot.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let task_shared = Arc::clone(&shared);
        let controller = AppController {
            shared: Arc::clone(&shared),
        };
        let scope = {
            let state = shared.state.lock().expect("app state");
            state.scope(AccountScope::Same)
        };
        *slot = Some(tokio::spawn(async move {
            if let Err(error) = controller.refresh_shell().await {
                task_shared.apply_background_access_failure(&scope, &error);
            }
        }));
    }

    /// Publish one desired push registration and reconcile the projection.
    pub(super) async fn set_push_registration(
        &self,
        registration: crate::app_state::backend::PushRegistrationRequest,
    ) -> AppResult<()> {
        let generation = self
            .shared
            .state
            .lock()
            .expect("app state")
            .shell
            .next_push_generation();
        let push = self
            .shared
            .backend
            .set_push_registration(registration)
            .await
            .map_err(AppError::from)?;
        self.shared
            .update(|state| state.shell.apply_push_for_generation(generation, push));
        Ok(())
    }

    /// Drop the remote push registration and reconcile the projection.
    pub(super) async fn clear_push_registration(&self) -> AppResult<()> {
        let generation = self
            .shared
            .state
            .lock()
            .expect("app state")
            .shell
            .next_push_generation();
        let push = self
            .shared
            .backend
            .clear_push_registration()
            .await
            .map_err(AppError::from)?;
        self.shared
            .update(|state| state.shell.apply_push_for_generation(generation, push));
        Ok(())
    }

    /// Bind or unbind the focused Live Activity.
    pub(super) async fn set_live_activity_registration(
        &self,
        session: crate::app_state::snapshot::SessionRef,
        route_key: String,
        activity_token: Option<String>,
        started_at_unix_ms: i64,
    ) -> AppResult<()> {
        let generation = self
            .shared
            .state
            .lock()
            .expect("app state")
            .shell
            .next_push_generation();
        let binding = crate::app_state::backend::LiveActivityRegistrationRequest {
            session,
            route_key,
            activity_token,
            started_at_unix_ms,
        };
        let push = self
            .shared
            .backend
            .set_live_activity_registration(binding)
            .await
            .map_err(AppError::from)?;
        self.shared
            .update(|state| state.shell.apply_push_for_generation(generation, push));
        Ok(())
    }

    /// Retry the durable push outbox and publish its projection.
    pub(super) async fn retry_push_registration(&self) {
        let generation = self
            .shared
            .state
            .lock()
            .expect("app state")
            .shell
            .current_push_generation();
        if let Ok(push) = self.shared.backend.retry_push_registration().await {
            self.shared
                .update(|state| state.shell.apply_push_for_generation(generation, push));
        }
    }

    /// Re-read the push projection after a Cloud identity transition.
    async fn refresh_push_projection(&self) {
        let generation = self
            .shared
            .state
            .lock()
            .expect("app state")
            .shell
            .current_push_generation();
        if let Ok(push) = self.shared.backend.retry_push_registration().await {
            self.shared
                .update(|state| state.shell.apply_push_for_generation(generation, push));
        }
    }

    /// Foreground re-entry.
    ///
    /// Publishes nothing and blocks on nothing: it reads the Host list from the
    /// current snapshot, then restarts monitoring for the active Host only and
    /// reloads its sessions in the background. Safe when no monitor is running
    /// (it simply starts one) and when the shell has no Hosts (it is a no-op).
    /// The durable push outbox retry also runs in the background so a slow push
    /// gateway can never delay the data plane.
    pub(super) async fn resume(&self) -> AppResult<()> {
        let (target, signed_out_cloud, scope) = {
            let state = self.shared.state.lock().expect("app state");
            let snapshot = state.shell.snapshot();
            let known_hosts: Vec<&str> = snapshot
                .hosts
                .iter()
                .map(|host| host.host_id.as_str())
                .collect();
            let target = snapshot
                .active_host
                .clone()
                .filter(|host| known_hosts.contains(&host.as_str()))
                .or_else(|| {
                    snapshot
                        .default_host
                        .clone()
                        .filter(|host| known_hosts.contains(&host.as_str()))
                })
                .or_else(|| snapshot.hosts.first().map(|host| host.host_id.clone()));
            // A Cloud shell with no retained session has nothing to resume; a
            // foreground entry during the cold-start race must not start a
            // connect the control plane will not authorize.
            let signed_out_cloud = snapshot.service == "whalerein_cloud"
                && snapshot.cloud.account.is_none()
                && snapshot.cloud.current_session_id.is_none();
            (target, signed_out_cloud, state.scope(AccountScope::Same))
        };
        if signed_out_cloud || target.is_none() {
            return Ok(());
        }
        let target = target.expect("checked above");
        // The cold-start data branch already owns this Host's monitor start and
        // first page load. Decide that BEFORE begin_resume: begin_resume aborts
        // the previous resume task, and that task may be parked in
        // `start_host_monitor` after `stop_host_monitor_task`, i.e. the only
        // monitor owner. Aborting it here would leave no monitor running. The
        // deduped path still honours the Resume contract's backoff and paused
        // conversation reconnect; only the monitor/page work is deduped.
        if self.shared.bootstrap_data_in_flight(&target) {
            let weak = Arc::downgrade(&self.shared);
            let target = target.clone();
            let task = tokio::spawn(async move {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                let _ = shared.backend.reset_reconnect(&target).await;
                conversation::schedule_resume_conversation_reconnect(shared, target);
            });
            self.shared.set_resume_dedupe_task(task);
            return Ok(());
        }
        let generation = self.shared.begin_resume();
        let shared = Arc::clone(&self.shared);
        let controller = self.clone();
        let attach_host = target.clone();
        let task = tokio::spawn(async move {
            if !shared.resume_is_current(generation) {
                return;
            }
            // Clear the Host's backoff and wake a sleeping reconnect wait. No
            // network I/O; a foreground resume must not wait on the network.
            let _ = shared.backend.reset_reconnect(&target).await;
            if !shared.resume_is_current(generation) {
                return;
            }
            // A durable push-registration sync retries on foreground re-entry,
            // but only in the background: the push journal is control-plane
            // state and the data plane must never wait on it (same contract as
            // `network_restored`).
            let push_controller = controller.clone();
            tokio::spawn(async move { push_controller.retry_push_registration().await });
            if !shared.resume_is_current(generation) {
                return;
            }
            // Monitor only the Host this resume activates, matching Bootstrap's
            // data plane. Monitoring every known Host opened an empty
            // WebSocket to hosted-but-offline Hosts on every foreground entry.
            if let Err(error) = controller.start_host_monitor(vec![target.clone()]).await {
                shared.apply_background_access_failure(&scope, &error);
                return;
            }
            if !shared.resume_is_current(generation) {
                return;
            }
            // Core owns the paused conversation reconnect: reattach the open
            // session when it belongs to the Host this resume just brought back.
            // This is dispatched before the session-list read because the open
            // conversation is the highest-priority surface: `ListSessions` and
            // `WatchSession` share one WebSocket connection and the same
            // channel single-flight, so the page no longer waits for the list
            // to finish before it can reattach.
            conversation::schedule_resume_conversation_reconnect(
                Arc::clone(&shared),
                target.clone(),
            );
            // The session load paints cached rows before its page, so a
            // foreground resume never blanks the list. It runs on its own
            // branch: a slow `ListSessions`/`ListSources` round trip must never
            // delay the conversation's `WatchSession`.
            let load_controller = controller.clone();
            let load_shared = Arc::clone(&shared);
            let load_target = target.clone();
            tokio::spawn(async move {
                if !load_shared.resume_is_current(generation) {
                    return;
                }
                if let Err(error) = load_controller.load_sessions(&load_target).await {
                    load_shared.apply_background_access_failure(&scope, &error);
                }
            });
        });
        self.shared.register_resume(generation, task, attach_host);
        Ok(())
    }

    /// The platform network path came back.
    ///
    /// Clears the reconnect backoff of every Host the shell currently knows and
    /// wakes any reconnect wait sleeping on that backoff. There is deliberately
    /// no Host argument: a platform connectivity callback is app-global, and a
    /// shell should not have to track which Hosts are monitored. No network I/O
    /// is performed, so the callback never blocks, and repeated dispatch is
    /// idempotent.
    pub(super) async fn network_restored(&self) -> AppResult<()> {
        let (host_ids, active_host, signed_out_cloud, scope, paused_host) = {
            let state = self.shared.state.lock().expect("app state");
            let snapshot = state.shell.snapshot();
            let known_hosts: Vec<&str> = snapshot
                .hosts
                .iter()
                .map(|host| host.host_id.as_str())
                .collect();
            let active_host = snapshot
                .active_host
                .clone()
                .filter(|host| known_hosts.contains(&host.as_str()))
                .or_else(|| {
                    snapshot
                        .default_host
                        .clone()
                        .filter(|host| known_hosts.contains(&host.as_str()))
                })
                .or_else(|| snapshot.hosts.first().map(|host| host.host_id.clone()));
            let signed_out_cloud = snapshot.service == "whalerein_cloud"
                && snapshot.cloud.account.is_none()
                && snapshot.cloud.current_session_id.is_none();
            (
                state.shell.host_ids(),
                active_host,
                signed_out_cloud,
                state.scope(AccountScope::Same),
                state
                    .conversation
                    .session()
                    .map(|session| session.host_id.clone()),
            )
        };
        let mut failure: Option<AppError> = None;
        for host_id in host_ids {
            if let Err(error) = self.shared.backend.reset_reconnect(&host_id).await {
                failure.get_or_insert_with(|| AppError::from(error));
            }
        }
        // Ensure the active Host monitor is running if it stopped or was never
        // started, without tearing down an already-live monitor for that Host.
        if !signed_out_cloud {
            if let Some(target) = active_host {
                if !self.shared.bootstrap_data_in_flight(&target)
                    && !self.shared.host_monitor_running_for(&target)
                {
                    if let Err(error) = self.start_host_monitor(vec![target]).await {
                        self.shared.apply_background_access_failure(&scope, &error);
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        // The paused conversation reconnect runs through the same helper as a
        // foreground resume. It returns immediately (no network I/O before the
        // dispatch returns) and is idempotent for repeated callbacks.
        if let Some(host_id) = paused_host {
            conversation::schedule_resume_conversation_reconnect(Arc::clone(&self.shared), host_id);
        }
        // Connectivity recovery retries the push outbox in the background; the
        // platform callback itself must stay network-free and non-blocking.
        let controller = self.clone();
        tokio::spawn(async move { controller.retry_push_registration().await });
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(super) async fn stop_host_monitor(&self) -> AppResult<()> {
        self.shared.stop_host_monitor_task();
        self.shared
            .backend
            .stop_host_monitor()
            .await
            .map_err(AppError::from)
    }

    pub(super) async fn forget_identity(&self, mode: ForgetMode) -> AppResult<()> {
        self.shared.abort_pairing();
        match mode {
            ForgetMode::Device => self.shared.backend.forget_device().await,
            ForgetMode::LocalOnly => self.shared.backend.forget_local_device().await,
        }
        .map_err(AppError::from)?;
        self.finish_identity_reset().await
    }

    pub(super) async fn revoke_device(&self) -> AppResult<()> {
        self.shared.abort_pairing();
        self.shared
            .backend
            .revoke_device()
            .await
            .map_err(AppError::from)?;
        self.finish_identity_reset().await
    }

    async fn finish_identity_reset(&self) -> AppResult<()> {
        // Best-effort Cloud DELETE plus local journal drop before the identity
        // that owned the registration disappears.
        let _ = self.shared.backend.cleanup_push_registration().await;
        self.shared.reset_identity_scope();
        // Attachment bytes live outside the cache database, so the reset also
        // sweeps Core's own cache directory: a signed-out identity must not
        // leave verified images behind. The sweep runs even though revocation
        // has already written its confirmed marker and unlinked the cache DB;
        // retain its result so a failure is reported after the identity reset
        // instead of silently claiming a clean reset.
        let cache_sweep = self.shared.backend.clear_cached_attachments();
        let _ = self.shared.backend.stop_host_monitor().await;
        self.cancel_wait();
        self.clear_last_session().await;
        let dropped_uploads = self.shared.update(|state| state.reset_identity());
        conversation::delete_staged_uploads(&dropped_uploads);
        self.refresh_shell().await?;
        cache_sweep.map_err(AppError::from)?;
        Ok(())
    }

    async fn clear_last_session(&self) {
        let _ = self.shared.backend.clear_last_session().await;
        self.shared
            .update(|state| state.shell.set_last_session(None));
    }

    pub(super) async fn revoke_cloud_host(&self, host_id: &str) -> AppResult<()> {
        let state = match self.shared.backend.revoke_cloud_host(host_id).await {
            Ok(state) => state,
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_REVOKE,
                    error.clone(),
                );
                return Err(error);
            }
        };
        self.shared
            .update(|app| app.shell.set_last_revocation(Some(state)));
        self.refresh_shell().await
    }

    /// Remove exactly one Standalone Host from this device.
    ///
    /// Core owns the pin/grant/cache removal and the promote-or-unpair decision;
    /// this handler drops the live connection, removes the row locally so an
    /// offline reload cannot resurrect it, and reloads the authoritative shell.
    pub(super) async fn remove_standalone_host(&self, host_id: &str) -> AppResult<()> {
        if self.shared.backend.service() != crate::api::ClientService::Standalone {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        self.shared.backend.disconnect_host(host_id);
        self.shared
            .backend
            .remove_standalone_host(host_id)
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| state.shell.remove_host(host_id));
        self.refresh_shell().await
    }

    /// Start one Standalone pairing attempt from a shell-facing invitation.
    ///
    /// This is the shell entry point: Core parses the invitation, publishes a
    /// typed terminal outcome for a parse failure (one projection instead of a
    /// dispatch error the shell would have to localize itself) and otherwise
    /// hands the raw URI to the same attempt machinery as [`Self::pairing_start`].
    pub(super) async fn pairing_submit(&self, uri: &str) -> AppResult<()> {
        self.reject_non_standalone_pairing()?;
        // A live attempt owns the projection. Refuse the new submission before
        // publishing anything so a malformed link cannot clobber the prompt the
        // user is looking at.
        if self
            .shared
            .pairing
            .lock()
            .expect("pairing")
            .attempt
            .is_some()
        {
            return Err(AppError::new(ErrorCode::Conflict));
        }
        let now_unix_ms = self.shared.clock.now_unix_ms();
        if let Err(failure) = crate::app_state::policy::parse_invitation(uri, now_unix_ms) {
            self.shared.update(|state| {
                state
                    .shell
                    .finish_pairing(crate::app_state::snapshot::AppPairingOutcome {
                        host_id: None,
                        code: Some(failure.as_str().to_owned()),
                        failure: Some(failure),
                    })
            });
            return Ok(());
        }
        self.pairing_start_attempt(uri).await
    }

    /// Start one Standalone pairing attempt from an invitation URI.
    ///
    /// Retained for clients that build the request themselves (Android's
    /// invitation entry point); new shells submit through
    /// [`AppAction::PairingSubmit`](crate::app_state::AppAction::PairingSubmit).
    /// Dispatch returns as soon as the attempt is running and publishes the
    /// shell transition; the confirmed prompt arrives later through the shell
    /// projection because Core's decision callback is synchronous.
    pub(super) async fn pairing_start(&self, invitation: &str) -> AppResult<()> {
        self.reject_non_standalone_pairing()?;
        crate::app_state::policy::validate_invitation(invitation)?;
        self.pairing_start_attempt(invitation).await
    }

    /// Invitation pairing is Standalone-only.
    ///
    /// Reject a Cloud instance before validating the invitation, arming the
    /// prompt supervisor, or spawning the backend future, so a Cloud shell never
    /// observes a pairing transition. Core's pairing facade keeps the same guard
    /// as the second line of defense.
    fn reject_non_standalone_pairing(&self) -> AppResult<()> {
        if self.shared.backend.service() != crate::api::ClientService::Standalone {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        Ok(())
    }

    /// Spawn the generation-fenced attempt for an already validated invitation.
    async fn pairing_start_attempt(&self, invitation: &str) -> AppResult<()> {
        let invitation = invitation.to_owned();
        let clock = Arc::clone(&self.shared.clock);
        let shared = Arc::clone(&self.shared);
        let mut runtime = self.shared.pairing.lock().expect("pairing");
        if runtime.attempt.is_some() {
            return Err(AppError::new(ErrorCode::Conflict));
        }
        runtime.generation += 1;
        let generation = runtime.generation;
        let (prompt_sender, mut prompts) = mpsc::unbounded_channel();
        let (decision_sender, decisions) = mpsc::unbounded_channel();
        self.shared.update(|state| state.shell.begin_pairing());
        let task = tokio::spawn(async move {
            let backend = Arc::clone(&shared.backend);
            let attempt = backend.pair_standalone(&invitation, prompt_sender, decisions);
            tokio::pin!(attempt);
            let prompt_deadline = tokio::time::Instant::now()
                + Duration::from_millis(crate::app_state::policy::PAIRING_PROMPT_TIMEOUT_MS);
            let mut prompt_open = true;
            let mut prompt_deadline_active = true;
            let mut decision_deadline: Option<tokio::time::Instant> = None;
            let mut timed_out = false;
            let result = loop {
                tokio::select! {
                    prompt = prompts.recv(), if prompt_open => {
                        match prompt {
                            Some(prompt) => {
                                let expires_at =
                                    crate::app_state::policy::pairing_prompt_expiry(
                                        clock.now_unix_ms(),
                                    );
                                shared.apply_pairing_prompt(generation, prompt, expires_at);
                                // The prompt window is satisfied once a prompt
                                // is delivered; only the decision deadline
                                // applies from here.
                                prompt_deadline_active = false;
                                decision_deadline = Some(
                                    tokio::time::Instant::now()
                                        + Duration::from_millis(
                                            crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS,
                                        ),
                                );
                            }
                            None => prompt_open = false,
                        }
                    }
                    _ = tokio::time::sleep_until(prompt_deadline),
                        if prompt_deadline_active && decision_deadline.is_none() =>
                    {
                        // No prompt inside the documented window: fence the
                        // attempt so an immediate retry is not a conflict.
                        timed_out = true;
                        break Err(CoreError::Timeout);
                    }
                    _ = async {
                        match decision_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // The user did not answer in time; reject through the
                        // same channel PairingDecide uses so Core releases the
                        // synchronous callback.
                        decision_deadline = None;
                        if shared.reject_pairing_decision(generation) {
                            timed_out = true;
                            break Err(CoreError::Timeout);
                        }
                        // PairingDecide already consumed the decision, so the
                        // owner answered and Core may still be committing the
                        // approved pairing. The expired prompt window must not
                        // abort that commit; keep waiting for its result.
                        prompt_deadline_active = false;
                    }
                    result = &mut attempt => break result,
                }
            };
            shared.finish_pairing(generation, timed_out, result);
        });
        runtime.attempt = Some(PairingAttempt {
            decision: Some(decision_sender),
            approved: false,
            task,
        });
        Ok(())
    }

    /// Answer the pending pairing prompt.
    pub(super) async fn pairing_decide(
        &self,
        approved: bool,
        expected_fingerprint: Option<&str>,
    ) -> AppResult<()> {
        if let Some(expected) = expected_fingerprint {
            crate::app_state::policy::validate_pairing_fingerprint(expected)?;
        }
        let decision = if approved {
            expected_fingerprint
                .map(PairingDecision::expect)
                .unwrap_or_else(PairingDecision::approve)
        } else {
            PairingDecision::reject()
        };
        let sender = {
            let mut runtime = self.shared.pairing.lock().expect("pairing");
            let Some(attempt) = runtime.attempt.as_mut() else {
                return Err(AppError::new(ErrorCode::Conflict));
            };
            let Some(sender) = attempt.decision.take() else {
                return Err(AppError::new(ErrorCode::Conflict));
            };
            if approved {
                attempt.approved = true;
            }
            Some(sender)
        };
        let Some(sender) = sender else {
            return Err(AppError::new(ErrorCode::Conflict));
        };
        sender
            .send(decision)
            .map_err(|_| AppError::new(ErrorCode::Conflict))
    }

    /// Reject the pending prompt and abort the attempt.
    ///
    /// Once an approval has been handed to Core the backend may already be
    /// committing the device grant; the decision deadline deliberately keeps
    /// waiting for that commit. Cancelling now would abort it and publish a
    /// false `cancelled` outcome while a pending/committed pairing survives in
    /// Core, so refuse with `Conflict` and let `finish_pairing` report the real
    /// result. Cancelling before any decision still rejects the prompt and
    /// publishes `cancelled` as documented.
    pub(super) fn pairing_cancel(&self) -> AppResult<()> {
        let mut runtime = self.shared.pairing.lock().expect("pairing");
        let Some(attempt) = runtime.attempt.as_ref() else {
            return Ok(());
        };
        if attempt.approved {
            return Err(AppError::new(ErrorCode::Conflict));
        }
        let Some(attempt) = runtime.attempt.take() else {
            return Ok(());
        };
        runtime.generation += 1;
        if let Some(decision) = attempt.decision {
            let _ = decision.send(PairingDecision::reject());
        }
        attempt.task.abort();
        drop(runtime);
        self.shared.update(|state| {
            state
                .shell
                .finish_pairing(crate::app_state::snapshot::AppPairingOutcome {
                    host_id: None,
                    code: Some(ErrorCode::Cancelled.as_str().to_owned()),
                    failure: Some(crate::app_state::snapshot::PairingFailure::Cancelled),
                })
        });
        Ok(())
    }

    fn begin_cloud_auth(&self) -> u64 {
        self.shared.mutate_mut(|state| {
            let mut generation = 0;
            state.mutate_cloud(|cloud| {
                generation = cloud.begin_auth(crate::app_state::stores::cloud::SCOPE_AUTH);
            });
            generation
        })
    }

    fn begin_cloud_auth_checking_pending(&self) -> (u64, bool) {
        self.shared.mutate_mut(|state| {
            let has_pending = state.shell.cloud_has_auth_attempt();
            let mut generation = 0;
            state.mutate_cloud(|cloud| {
                generation = cloud.begin_auth(crate::app_state::stores::cloud::SCOPE_AUTH);
            });
            (generation, has_pending)
        })
    }

    fn cloud_auth_generation_current(&self, generation: u64) -> bool {
        self.shared
            .state
            .lock()
            .expect("app state")
            .shell
            .cloud_auth_result_applies(generation)
    }

    async fn finish_cloud_auth_account(
        &self,
        generation: u64,
        account: crate::app_state::snapshot::CloudAccountProfile,
    ) -> AppResult<()> {
        let mut applied = false;
        self.shared.update(|state| {
            state.mutate_cloud(|cloud| {
                if cloud.auth_result_applies(generation) {
                    cloud.attempt_cleared();
                    cloud.account(account);
                    applied = true;
                }
            });
            if applied {
                state.shell.clear_non_local_connections();
            }
        });
        if !applied {
            return Ok(());
        }
        // A fresh account binding re-stamps (or drops) the push journal;
        // publish the resulting projection.
        self.refresh_push_projection().await;
        Ok(())
    }

    fn fail_cloud_auth(
        &self,
        generation: u64,
        scope: crate::app_state::snapshot::CloudErrorScope,
        error: AppError,
        clear_attempt: bool,
    ) -> bool {
        let mut applied = false;
        self.shared.update(|state| {
            state.mutate_cloud(|cloud| {
                if cloud.auth_result_applies(generation) {
                    if clear_attempt {
                        cloud.attempt_cleared();
                    }
                    cloud.fail(scope, error);
                    applied = true;
                }
            });
        });
        applied
    }

    fn fail_cloud_account_read(
        &self,
        token: &ScopeToken,
        scope: crate::app_state::snapshot::CloudErrorScope,
        error: AppError,
    ) -> bool {
        self.shared
            .commit(token, |state| {
                state.mutate_cloud(|cloud| cloud.fail_signed_in(scope, error));
            })
            .is_some()
    }

    /// Capture a result token and publish the operation's loading state in one
    /// transition, so the token and the operation start in the same scope.
    fn begin_cloud_operation(
        &self,
        scope: AccountScope,
        cloud_scope: crate::app_state::snapshot::CloudErrorScope,
    ) -> ScopeToken {
        self.shared.mutate_mut(|state| {
            let token = state.account_scope(scope);
            state.mutate_cloud(|cloud| cloud.begin(cloud_scope));
            token
        })
    }

    /// Start one per-account read.
    ///
    /// A successful read may still settle into the retained signed-out review
    /// state, while its failure belongs only to the signed-in account that
    /// issued the read, so the two results carry different account scopes.
    fn begin_cloud_read(
        &self,
        cloud_scope: crate::app_state::snapshot::CloudErrorScope,
    ) -> AppResult<(ScopeToken, ScopeToken)> {
        self.shared.mutate_mut(|state| {
            // A pure signed-out shell has no account to read or revoke for.
            // A retained pending-sign-out review state keeps its review scope:
            // revoking the remaining app sessions there is intentional, and an
            // in-flight per-account read may still settle into that review.
            if state.shell.cloud_account_key().is_none()
                && state.shell.cloud_review_account_key().is_none()
            {
                return Err(AppError::new(ErrorCode::Unauthorized));
            }
            let success = state.account_scope(AccountScope::ReadOrReview);
            let failure = state.account_scope(AccountScope::SignedIn);
            state.mutate_cloud(|cloud| cloud.begin(cloud_scope));
            Ok((success, failure))
        })
    }

    pub(super) async fn cloud_auth_start(&self, android: bool, environment: &str) -> AppResult<()> {
        self.start_cloud_auth_attempt(android, environment).await
    }

    /// Start the iOS native sign-in with the opened instance's environment.
    ///
    /// The shell dispatches this payload-free action, so the environment is
    /// derived from the instance configuration instead of being hard-coded on
    /// the client. A Standalone or headless backend reports `unsupported`
    /// before any attempt state exists.
    pub(super) async fn cloud_auth_start_from_instance(&self) -> AppResult<()> {
        let environment = self
            .shared
            .backend
            .cloud_environment()
            .ok_or_else(|| AppError::new(ErrorCode::Unsupported))?;
        self.start_cloud_auth_attempt(false, &environment).await
    }

    async fn start_cloud_auth_attempt(&self, android: bool, environment: &str) -> AppResult<()> {
        if environment.len() > 64 || environment.chars().any(char::is_control) {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let platform = if android { "android" } else { "ios" };
        let (generation, has_pending_in_memory) = self.begin_cloud_auth_checking_pending();
        // A cold restart projects a signed-out shell with no in-memory
        // `auth_attempt`, but Core's durable native account state may still
        // hold an earlier attempt whose exchange outcome was unknown. Query
        // that durable state before starting anything; otherwise a new start
        // would replace the only credential able to install or revoke the
        // session Cloud may already have committed.
        let has_pending_attempt = if has_pending_in_memory {
            true
        } else {
            match self.shared.backend.cloud_auth_has_pending_attempt().await {
                Ok(pending) => pending,
                Err(error) => {
                    let error = AppError::from(error);
                    if !self.fail_cloud_auth(
                        generation,
                        crate::app_state::stores::cloud::SCOPE_AUTH,
                        error.clone(),
                        false,
                    ) {
                        return Ok(());
                    }
                    return Err(error);
                }
            }
        };
        // An earlier attempt whose exchange outcome was unknown stays pending
        // in Core. Resolve it before starting a new attempt, which would
        // replace the only credential able to install or revoke the session
        // Cloud may already have committed.
        if has_pending_attempt {
            match self.shared.backend.cloud_auth_recover().await {
                Ok(account) => {
                    return self.finish_cloud_auth_account(generation, account).await;
                }
                Err(error) => {
                    let error = AppError::from(error);
                    if is_uncertain_cloud_auth_error(error.code) {
                        if !self.fail_cloud_auth(
                            generation,
                            crate::app_state::stores::cloud::SCOPE_AUTH,
                            error.clone(),
                            false,
                        ) {
                            return Ok(());
                        }
                        return Err(error);
                    }
                    // Nothing recoverable: fall through to replace the stale
                    // pending attempt with a fresh one.
                }
            }
            if !self.cloud_auth_generation_current(generation) {
                return Ok(());
            }
        }
        let result = if android {
            self.shared
                .backend
                .cloud_auth_start_android(environment)
                .await
        } else {
            self.shared.backend.cloud_auth_start().await
        };
        match result {
            Ok(attempt) => {
                let environment = environment.to_owned();
                let mut applied = false;
                self.shared.update(|state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.auth_result_applies(generation) {
                            cloud.attempt(platform, &environment, attempt);
                            applied = true;
                        }
                    });
                });
                if !applied {
                    return Ok(());
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_auth(
                    generation,
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                    has_pending_attempt,
                ) {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_auth_recover(&self) -> AppResult<()> {
        let generation = self.begin_cloud_auth();
        match self.shared.backend.cloud_auth_recover().await {
            Ok(account) => self.finish_cloud_auth_account(generation, account).await,
            Err(error) => {
                let error = AppError::from(error);
                // Core retires a definitively dead pending attempt (expired,
                // missing proof material, `/me` 401/403, rejected session).
                // Reflect that in the projection instead of retaining an
                // attempt credential that Core no longer has; uncertain
                // failures keep both the projection and the durable attempt.
                let definitively_retired = matches!(
                    error.code,
                    ErrorCode::Unauthorized
                        | ErrorCode::AuthenticationRequired
                        | ErrorCode::ProtocolIncompatible
                        | ErrorCode::Revoked
                ) && matches!(
                    self.shared.backend.cloud_auth_has_pending_attempt().await,
                    Ok(false)
                );
                if !self.fail_cloud_auth(
                    generation,
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                    definitively_retired,
                ) {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_auth_complete(&self, callback_url: &str) -> AppResult<()> {
        if callback_url.is_empty() || callback_url.len() > 8192 {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let generation = self.begin_cloud_auth();
        match self.shared.backend.cloud_auth_complete(callback_url).await {
            Ok(account) => self.finish_cloud_auth_account(generation, account).await,
            Err(error) => {
                let error = AppError::from(error);
                let exchange_uncertain = is_uncertain_cloud_auth_error(error.code);
                if exchange_uncertain && self.cloud_auth_generation_current(generation) {
                    // A lost exchange response may still have committed the
                    // session in Cloud. Core keeps the pending attempt on
                    // exactly these failures, so recover it with the attempt
                    // credential before failing.
                    if let Ok(account) = self.shared.backend.cloud_auth_recover().await {
                        return self.finish_cloud_auth_account(generation, account).await;
                    }
                }
                if !self.fail_cloud_auth(
                    generation,
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                    !exchange_uncertain,
                ) {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_auth_cancel(&self) -> AppResult<()> {
        let generation = self.begin_cloud_auth();
        match self.shared.backend.cloud_auth_cancel().await {
            Ok(()) => {
                let mut applied = false;
                self.shared.update(|state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.auth_result_applies(generation) {
                            cloud.attempt_cleared();
                            applied = true;
                        }
                    });
                });
                if !applied {
                    return Ok(());
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_auth(
                    generation,
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                    false,
                ) {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn refresh_cloud_account(&self) -> AppResult<()> {
        let token = self.begin_cloud_operation(
            AccountScope::SignedIn,
            crate::app_state::stores::cloud::SCOPE_ACCOUNT,
        );
        match self.shared.backend.refresh_cloud_account().await {
            Ok(account) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| cloud.account(account));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.mutate_cloud(|cloud| {
                            if error.code == ErrorCode::AuthorizationExpired {
                                // On the account-status read itself, an expired
                                // session has no retained account.
                                cloud.signed_out(false);
                            }
                            cloud.fail_signed_in(
                                crate::app_state::stores::cloud::SCOPE_ACCOUNT,
                                error.clone(),
                            );
                        });
                    })
                    .is_some();
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_sign_out(&self) -> AppResult<()> {
        let token = self.begin_cloud_operation(
            AccountScope::Same,
            crate::app_state::stores::cloud::SCOPE_SIGNOUT,
        );
        match self.shared.backend.cloud_sign_out().await {
            Ok(confirmed) => {
                let Some((keep_last_session, has_remaining_hosts)) =
                    self.shared.commit(&token, |state| {
                        state.mutate_cloud(|cloud| cloud.signed_out(!confirmed));
                        state.shell.reset_push();
                        state.shell.clear_non_local_connections();
                        (
                            state.shell.last_session_is_local(),
                            !state.shell.host_ids().is_empty(),
                        )
                    })
                else {
                    return Ok(());
                };
                self.shared.abort_bootstrap();
                self.shared.abort_resume();
                self.shared.abort_watch_retry_task();
                if !has_remaining_hosts {
                    self.shared.stop_host_monitor_task();
                    self.shared.stop_observation();
                }
                if !keep_last_session {
                    self.clear_last_session().await;
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.mutate_cloud(|cloud| {
                            cloud.fail(
                                crate::app_state::stores::cloud::SCOPE_SIGNOUT,
                                error.clone(),
                            );
                        });
                    })
                    .is_some();
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_account_sessions(&self) -> AppResult<()> {
        let (token, failure_token, read_token) =
            self.shared.mutate_mut(|state| -> AppResult<_> {
                if state.shell.cloud_account_key().is_none()
                    && state.shell.cloud_review_account_key().is_none()
                {
                    return Err(AppError::new(ErrorCode::Unauthorized));
                }
                let success = state.account_scope(AccountScope::ReadOrReview);
                let failure = state.account_scope(AccountScope::SignedIn);
                let read = state.mutate_cloud(|cloud| cloud.begin_sessions_read());
                Ok((success, failure, read))
            })?;
        match self.shared.backend.cloud_account_sessions().await {
            Ok(sessions) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.sessions_read_applies(read_token) {
                            cloud.sessions(sessions);
                        }
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let applied = self
                    .shared
                    .commit(&failure_token, |state| {
                        state.mutate_cloud(|cloud| {
                            if !cloud.sessions_read_applies(read_token) {
                                return false;
                            }
                            cloud.fail_signed_in(
                                crate::app_state::stores::cloud::SCOPE_SESSIONS,
                                error.clone(),
                            );
                            true
                        })
                    })
                    .unwrap_or(false);
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_revoke_session(&self, session_id: Option<&str>) -> AppResult<()> {
        if let Some(session_id) = session_id {
            if session_id.is_empty()
                || session_id.len() > 512
                || session_id.chars().any(char::is_control)
            {
                return Err(AppError::new(ErrorCode::InvalidInput));
            }
        }
        let (token, failure_token) =
            self.begin_cloud_read(crate::app_state::stores::cloud::SCOPE_REVOKE)?;
        let result = match session_id {
            Some(session_id) => self.shared.backend.cloud_revoke_session(session_id).await,
            None => self.shared.backend.cloud_revoke_all_sessions().await,
        };
        match result {
            Ok(state_name) => {
                let session_id = session_id.map(str::to_owned);
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| {
                        cloud.revoked(&state_name, session_id.as_deref());
                    });
                });
                // A revocation can end this installation's session and reclaim
                // its Cloud push rows (Cloud keeps the registration on a
                // single-session revoke but purges the workspace surface on a
                // bulk sign-out). Republish Core's push projection so the shell
                // never keeps offering a registration that was dropped.
                self.refresh_push_projection().await;
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_account_read(
                    &failure_token,
                    crate::app_state::stores::cloud::SCOPE_REVOKE,
                    error.clone(),
                ) {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_directory(&self) -> AppResult<()> {
        let (token, failure_token, read_token) =
            self.shared.mutate_mut(|state| -> AppResult<_> {
                // A read started while signed in may settle into that
                // account's retained review state, but a signed-out shell has
                // no account to read a directory for. Reject before I/O so a
                // signed-out refresh cannot silently succeed against stale
                // retained rows.
                if state.shell.cloud_account_key().is_none() {
                    return Err(AppError::new(ErrorCode::Unauthorized));
                }
                let success = state.account_scope(AccountScope::ReadOrReview);
                let failure = state.account_scope(AccountScope::SignedIn);
                let read = state.mutate_cloud(|cloud| cloud.begin_directory_read());
                Ok((success, failure, read))
            })?;
        match self.shared.backend.cloud_directory().await {
            Ok(hosts) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.directory_read_applies(read_token) {
                            cloud.directory(hosts);
                        }
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let applied = self
                    .shared
                    .commit(&failure_token, |state| {
                        state.mutate_cloud(|cloud| {
                            if !cloud.directory_read_applies(read_token) {
                                return false;
                            }
                            cloud.fail_signed_in(
                                crate::app_state::stores::cloud::SCOPE_DIRECTORY,
                                error.clone(),
                            );
                            true
                        })
                    })
                    .unwrap_or(false);
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn connect_cloud(&self, host_id: &str) -> AppResult<()> {
        // Reject an un-routable Host identity before starting a connect that
        // Access could never admit. The bound is the one shared contract
        // (200 bytes, routing alphabet, path safe), not a local heuristic.
        if whalerein_proto::validate_id(whalerein_proto::IdKind::Host, host_id).is_err() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let token = self.shared.mutate_mut(|state| -> AppResult<ScopeToken> {
            // Connecting a Host is a signed-in Cloud operation. Reject a
            // signed-out/review shell before I/O instead of letting the
            // signed-in result fence swallow the backend denial.
            if state.shell.cloud_account_key().is_none() {
                return Err(AppError::new(ErrorCode::Unauthorized));
            }
            let in_directory = state
                .shell
                .snapshot()
                .cloud
                .directory
                .iter()
                .any(|entry| entry.host_id == host_id);
            if !in_directory {
                return Err(AppError::new(ErrorCode::NotFound));
            }
            let token = state.scope(AccountScope::SignedIn);
            state.mutate_cloud(|cloud| cloud.connect_started(host_id));
            Ok(token)
        })?;
        let outcome = match self.shared.backend.connect_cloud(host_id).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let error = AppError::from(error);
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.mutate_cloud(|cloud| cloud.connect_failed(error.clone()));
                    })
                    .is_some();
                if !applied {
                    return Ok(());
                }
                return Err(error);
            }
        };
        let applied = self
            .shared
            .commit(&token, |state| {
                state.mutate_cloud(|cloud| cloud.connect_finished(outcome));
            })
            .is_some();
        if !applied {
            return Ok(());
        }
        // Connecting grants directory visibility; refresh it so the caller sees
        // the confirmed enrollment without a second user action.
        self.refresh_directory_after_mutation(&token).await;
        Ok(())
    }

    /// Refresh the Cloud directory after a confirmed mutation (a connect or a
    /// removal) whose grant the retained rows no longer describe.
    ///
    /// The read is fenced like the explicit [`Self::cloud_directory`] read so a
    /// newer read wins, and its failure follows the same rule: the retained
    /// rows stay visible for context, but they are no longer fresh because they
    /// predate the confirmed mutation. The mutation itself stays confirmed.
    async fn refresh_directory_after_mutation(&self, token: &ScopeToken) {
        let read_token = self
            .shared
            .mutate_mut(|state| state.mutate_cloud(|cloud| cloud.fence_directory_read()));
        match self.shared.backend.cloud_directory().await {
            Ok(hosts) => {
                self.shared.commit(token, |state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.directory_read_applies(read_token) {
                            cloud.directory(hosts);
                        }
                    });
                });
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(token, |state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.directory_read_applies(read_token) {
                            cloud.fail_signed_in(
                                crate::app_state::stores::cloud::SCOPE_DIRECTORY,
                                error.clone(),
                            );
                        }
                    });
                });
            }
        }
    }

    pub(super) async fn cloud_devices(&self) -> AppResult<()> {
        let (token, read_token) = self.shared.mutate_mut(|state| -> AppResult<_> {
            if state.shell.cloud_account_key().is_none() {
                return Err(AppError::new(ErrorCode::Unauthorized));
            }
            let token = state.scope(AccountScope::SignedIn);
            let read = state.mutate_cloud(|cloud| cloud.begin_devices_read());
            Ok((token, read))
        })?;
        match self.shared.backend.cloud_devices().await {
            Ok((devices, limit, active_count)) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.devices_read_applies(read_token) {
                            cloud.devices(devices, limit, active_count);
                        }
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.mutate_cloud(|cloud| {
                            if !cloud.devices_read_applies(read_token) {
                                return false;
                            }
                            cloud.fail_signed_in(
                                crate::app_state::stores::cloud::SCOPE_DEVICES,
                                error.clone(),
                            );
                            true
                        })
                    })
                    .unwrap_or(false);
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_revoke_device(&self, client_id: &str) -> AppResult<()> {
        if whalerein_proto::validate_id(whalerein_proto::IdKind::Device, client_id).is_err() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let (token, current) =
            self.shared
                .mutate_mut(|state| -> AppResult<(ScopeToken, bool)> {
                    if state.shell.cloud_account_key().is_none() {
                        return Err(AppError::new(ErrorCode::Unauthorized));
                    }
                    let current = state.shell.cloud_device_is_current(client_id);
                    Ok((state.scope(AccountScope::SignedIn), current))
                })?;
        if let Err(error) = self.shared.backend.revoke_cloud_device(client_id).await {
            let error = AppError::from(error);
            self.fail_cloud_account_read(
                &token,
                crate::app_state::stores::cloud::SCOPE_DEVICES,
                error.clone(),
            );
            return Err(error);
        }
        if current {
            // Removing this installation ends its Cloud App sessions and
            // retires the local identity; no signed-in shell state may remain.
            self.retire_removed_installation().await;
            return Ok(());
        }
        // A confirmed removal satisfies the device-quota connect retry Core
        // remembered. Fence the device list immediately—before any quota-retry
        // connect—so an older in-flight listing cannot restore the removed
        // device while the retry is running or if the retry fails.
        let (retried, read_token) = self.shared.update(|state| {
            let retried = state.shell.cloud_begin_removal_retry();
            let read_token = state.mutate_cloud(|cloud| cloud.fence_devices_read());
            (retried, read_token)
        });
        // The confirmed removal and the held retry connect are two outcomes.
        // A retry failure is already published inside `connect_cloud` under
        // the connect scope (with `removal_retry` kept Waiting on quota and
        // cleared on any other error); capture it instead of returning early so
        // the fenced device-list refresh below always runs and the confirmed
        // removal is reported as the success it is.
        let retry_error = if let Some(host_id) = retried {
            self.connect_cloud(&host_id).await.err()
        } else {
            None
        };
        match self.shared.backend.cloud_devices().await {
            Ok((devices, limit, active_count)) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| {
                        if cloud.devices_read_applies(read_token) {
                            cloud.devices(devices, limit, active_count);
                            if let Some(error) = retry_error.as_ref() {
                                // A successful device listing clears the Cloud
                                // error projection, but it does not mean the
                                // independent retry connect succeeded: keep the
                                // connect-scoped failure visible so shells can
                                // surface it separately from the removal.
                                cloud.fail(
                                    crate::app_state::stores::cloud::SCOPE_CONNECT,
                                    error.clone(),
                                );
                            }
                        }
                    });
                });
                // The confirmed removal and its fenced device refresh are now
                // committed. Preserve the existing action-result contract: a
                // failed held retry is still returned as the typed connect
                // error, but only after the stale device list has been cleared.
                if let Some(error) = retry_error {
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if matches!(
                    error.code,
                    ErrorCode::Unauthorized
                        | ErrorCode::AuthenticationRequired
                        | ErrorCode::AuthorizationExpired
                        | ErrorCode::Revoked
                ) {
                    // The revoked installation owned the current App session
                    // even though the cached device list did not mark it
                    // current. Reconcile the shell to signed out.
                    self.retire_removed_installation().await;
                    return Ok(());
                }
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.mutate_cloud(|cloud| {
                            if !cloud.devices_read_applies(read_token) {
                                return false;
                            }
                            cloud.fail(
                                crate::app_state::stores::cloud::SCOPE_DEVICES,
                                error.clone(),
                            );
                            true
                        })
                    })
                    .unwrap_or(false);
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    /// Retire a removed installation from the shell: its Cloud sessions are
    /// ended and Core clears the local device identity, so the shell must drop
    /// the signed-in account and every identity-scoped Host projection.
    async fn retire_removed_installation(&self) {
        self.shared.update(|state| {
            state.mutate_cloud(|cloud| cloud.signed_out(false));
            state.shell.clear_non_local_connections();
        });
        let _ = self.finish_identity_reset().await;
    }

    pub(super) async fn cloud_remove_host(&self, host_id: &str) -> AppResult<()> {
        if whalerein_proto::validate_id(whalerein_proto::IdKind::Host, host_id).is_err() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let token = self.shared.mutate_mut(|state| -> AppResult<ScopeToken> {
            if state.shell.cloud_account_key().is_none() {
                return Err(AppError::new(ErrorCode::Unauthorized));
            }
            Ok(state.scope(AccountScope::SignedIn))
        })?;
        if let Err(error) = self.shared.backend.remove_cloud_host(host_id).await {
            let error = AppError::from(error);
            self.fail_cloud_account_read(
                &token,
                crate::app_state::stores::cloud::SCOPE_DIRECTORY,
                error.clone(),
            );
            return Err(error);
        }
        self.refresh_directory_after_mutation(&token).await;
        // Removal also retires the Host's local pairing (and any default or
        // last-session pointer). Reload the shell projection now so the
        // removed Host disappears even when it was locally paired; a failed
        // reload leaves the accepted removal and directory result intact and
        // the next refresh repairs the projection.
        let _ = self.refresh_shell().await;
        Ok(())
    }

    pub(super) fn apply_cloud_failure(
        &self,
        scope: crate::app_state::snapshot::CloudErrorScope,
        error: AppError,
    ) {
        self.shared.update(|state| {
            state.mutate_cloud(|cloud| cloud.fail_signed_in(scope, error));
        });
    }
}

/// Apply the Host catalog-version contract: a reconcile is scheduled only when
/// the version advances past the last seen value for that Host. Repeated or
/// regressed versions are ignored.
fn note_catalog_version(
    seen: &mut std::collections::HashMap<String, u64>,
    host_id: &str,
    version: u64,
) -> bool {
    let last = seen.entry(host_id.to_owned()).or_insert(0);
    if version > *last {
        *last = version;
        true
    } else {
        false
    }
}

/// Resolve the Host a cold start paints first. An already-current active Host
/// that is still present in the cache wins, so a second `Bootstrap` (for
/// example on return to foreground) neither drops an explicitly selected Host
/// nor restarts the monitor/page on a different one. Otherwise use the same
/// precedence as shell reconciliation: retained last session, configured
/// default, first online cached Host, then the first cached Host. A pointer to
/// a Host that is no longer in the cache is ignored rather than painted against
/// stale rows.
fn bootstrap_target(
    status: &crate::app_state::backend::ShellStatus,
    active_host: Option<&str>,
) -> Option<String> {
    active_host
        .filter(|host| {
            status
                .hosts
                .iter()
                .any(|candidate| candidate.host_id == *host)
        })
        .map(str::to_owned)
        .or_else(|| {
            select_active_host(
                &status.hosts,
                |host| host.host_id.clone(),
                |host| host.online,
                status
                    .last_session
                    .as_ref()
                    .map(|session| session.host_id.as_str()),
                status.default_host.as_deref(),
            )
        })
}

/// Errors where Cloud may have already committed the App Session even though
/// the client did not receive a definitive response. Core retains the pending
/// attempt credential on these errors so recovery can resolve the session
/// without re-exchanging the one-use authorization code.
fn is_uncertain_cloud_auth_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Timeout | ErrorCode::Unavailable | ErrorCode::HostOffline
    )
}

#[cfg(test)]
mod tests {
    use super::{is_uncertain_cloud_auth_error, note_catalog_version};
    use crate::app_state::error::ErrorCode;

    #[test]
    fn uncertain_cloud_auth_errors_match_policy() {
        assert!(is_uncertain_cloud_auth_error(ErrorCode::Timeout));
        assert!(is_uncertain_cloud_auth_error(ErrorCode::Unavailable));
        assert!(is_uncertain_cloud_auth_error(ErrorCode::HostOffline));
        assert!(!is_uncertain_cloud_auth_error(ErrorCode::Unauthorized));
        assert!(!is_uncertain_cloud_auth_error(ErrorCode::Revoked));
        assert!(!is_uncertain_cloud_auth_error(ErrorCode::InvalidInput));
    }

    #[test]
    fn catalog_versions_only_advance() {
        let mut seen = std::collections::HashMap::new();
        assert!(note_catalog_version(&mut seen, "host", 5));
        assert!(
            !note_catalog_version(&mut seen, "host", 5),
            "repeated version"
        );
        assert!(
            !note_catalog_version(&mut seen, "host", 4),
            "regressed version"
        );
        assert!(note_catalog_version(&mut seen, "host", 6));
        assert!(
            note_catalog_version(&mut seen, "other", 1),
            "versions are tracked per Host"
        );
    }
}
