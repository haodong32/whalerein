//! Shell, host connectivity, pairing and cloud-account intents.

use super::*;
use crate::app_state::scope::AccountScope;

/// A refresh loads the shell at most twice: once, plus one retry when the Cloud
/// account fence moved while the first load was pending.
const SHELL_LOAD_ATTEMPTS: usize = 2;

impl AppController {
    pub(super) async fn refresh_shell(&self) -> AppResult<()> {
        for attempt in 1..=SHELL_LOAD_ATTEMPTS {
            let (token, load) = self
                .shared
                .mutate_mut(|state| (state.scope(AccountScope::Same), state.shell.begin_load()));
            let expected = token.account_key().cloned();
            match self.shared.backend.load_shell().await {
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
                        state.apply_shell_load(load, status);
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
        let mut subscription = self
            .shared
            .backend
            .start_host_monitor(hosts)
            .await
            .map_err(AppError::from)?;
        let shared = Arc::clone(&self.shared);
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
                        shared.commit(&token, |state| {
                            let prev = state.shell.apply_connection(snapshot);
                            if now_connected && state.session_list.host_id() == host_id {
                                let transitioned_to_connected =
                                    prev.is_some_and(|p| p != crate::api::ConnectionState::Connected);
                                if transitioned_to_connected || state.session_list.needs_reconcile() {
                                    should_reconcile = true;
                                }
                            }
                        });
                        if should_reconcile {
                            conversation::schedule_session_list_reconcile(
                                Arc::clone(&shared),
                                host_id.clone(),
                            );
                        }
                        if now_connected {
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
                            let is_active_host = {
                                let state = shared.state.lock().expect("app state");
                                state.session_list.host_id() == host_id
                            };
                            if is_active_host {
                                conversation::schedule_session_list_reconcile(
                                    Arc::clone(&shared),
                                    host_id.clone(),
                                );
                            }
                            conversation::schedule_conversation_auto_reconnect(
                                Arc::clone(&shared),
                                host_id,
                            );
                        }
                    }
                }
            }
        });
        *self.shared.host_monitor.lock().expect("host monitor") = Some(task);
        Ok(())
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
        self.shared.reset_identity_scope();
        let _ = self.shared.backend.stop_host_monitor().await;
        self.cancel_wait();
        self.clear_last_session().await;
        self.shared.update(|state| state.reset_identity());
        self.refresh_shell().await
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

    /// Start one Standalone pairing attempt.
    ///
    /// Dispatch returns as soon as the attempt is running and publishes the
    /// shell transition; the confirmed prompt arrives later through the shell
    /// projection because Core's decision callback is synchronous.
    pub(super) async fn pairing_start(&self, invitation: &str) -> AppResult<()> {
        // Invitation pairing is Standalone-only. Reject a Cloud instance before
        // validating the invitation, arming the prompt supervisor, or spawning
        // the backend future, so a Cloud shell never observes a pairing
        // transition. Core's pairing facade keeps the same guard as the second
        // line of defense.
        if self.shared.backend.service() != crate::api::ClientService::Standalone {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        crate::app_state::policy::validate_invitation(invitation)?;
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
            runtime
                .attempt
                .as_mut()
                .and_then(|attempt| attempt.decision.take())
        };
        let Some(sender) = sender else {
            return Err(AppError::new(ErrorCode::Conflict));
        };
        sender
            .send(decision)
            .map_err(|_| AppError::new(ErrorCode::Conflict))
    }

    /// Reject the pending prompt and abort the attempt.
    pub(super) fn pairing_cancel(&self) -> AppResult<()> {
        let mut runtime = self.shared.pairing.lock().expect("pairing");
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

    fn fail_cloud_auth(
        &self,
        generation: u64,
        scope: &str,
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

    fn fail_cloud_account_read(&self, token: &ScopeToken, scope: &str, error: AppError) -> bool {
        self.shared
            .commit(token, |state| {
                state.mutate_cloud(|cloud| cloud.fail_signed_in(scope, error));
            })
            .is_some()
    }

    /// Capture a result token and publish the operation's loading state in one
    /// transition, so the token and the operation start in the same scope.
    fn begin_cloud_operation(&self, scope: AccountScope, cloud_scope: &str) -> ScopeToken {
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
    fn begin_cloud_read(&self, cloud_scope: &str) -> AppResult<(ScopeToken, ScopeToken)> {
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
        if environment.len() > 64 || environment.chars().any(char::is_control) {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let platform = if android { "android" } else { "ios" };
        let generation = self.begin_cloud_auth();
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
                    false,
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
            Ok(account) => {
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

    pub(super) async fn cloud_auth_complete(&self, callback_url: &str) -> AppResult<()> {
        if callback_url.is_empty() || callback_url.len() > 8192 {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let generation = self.begin_cloud_auth();
        match self.shared.backend.cloud_auth_complete(callback_url).await {
            Ok(account) => {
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
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let exchange_uncertain = matches!(
                    error.code,
                    ErrorCode::Timeout | ErrorCode::Unavailable | ErrorCode::HostOffline
                );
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
                let Some(keep_last_session) = self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| cloud.signed_out(!confirmed));
                    state.shell.clear_non_local_connections();
                    state.shell.last_session_is_local()
                }) else {
                    return Ok(());
                };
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
        let (token, failure_token) =
            self.begin_cloud_read(crate::app_state::stores::cloud::SCOPE_SESSIONS)?;
        match self.shared.backend.cloud_account_sessions().await {
            Ok(sessions) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| cloud.sessions(sessions));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_account_read(
                    &failure_token,
                    crate::app_state::stores::cloud::SCOPE_SESSIONS,
                    error.clone(),
                ) {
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
        let read_token = self
            .shared
            .mutate_mut(|state| state.mutate_cloud(|cloud| cloud.fence_directory_read()));
        if let Ok(hosts) = self.shared.backend.cloud_directory().await {
            self.shared.commit(&token, |state| {
                state.mutate_cloud(|cloud| {
                    if cloud.directory_read_applies(read_token) {
                        cloud.directory(hosts);
                    }
                });
            });
        }
        Ok(())
    }

    pub(super) async fn cloud_devices(&self) -> AppResult<()> {
        let token = self.shared.mutate_mut(|state| -> AppResult<ScopeToken> {
            if state.shell.cloud_account_key().is_none() {
                return Err(AppError::new(ErrorCode::Unauthorized));
            }
            Ok(state.scope(AccountScope::SignedIn))
        })?;
        match self.shared.backend.cloud_devices().await {
            Ok((devices, limit, active_count)) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| cloud.devices(devices, limit, active_count));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.fail_cloud_account_read(
                    &token,
                    crate::app_state::stores::cloud::SCOPE_DEVICES,
                    error.clone(),
                );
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
        match self.shared.backend.cloud_devices().await {
            Ok((devices, limit, active_count)) => {
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| cloud.devices(devices, limit, active_count));
                });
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
                self.shared.commit(&token, |state| {
                    state.mutate_cloud(|cloud| {
                        cloud.fail(
                            crate::app_state::stores::cloud::SCOPE_DEVICES,
                            error.clone(),
                        )
                    });
                });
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
        let read_token = self
            .shared
            .mutate_mut(|state| state.mutate_cloud(|cloud| cloud.fence_directory_read()));
        if let Ok(hosts) = self.shared.backend.cloud_directory().await {
            self.shared.commit(&token, |state| {
                state.mutate_cloud(|cloud| {
                    if cloud.directory_read_applies(read_token) {
                        cloud.directory(hosts);
                    }
                });
            });
        }
        // Removal also retires the Host's local pairing (and any default or
        // last-session pointer). Reload the shell projection now so the
        // removed Host disappears even when it was locally paired; a failed
        // reload leaves the accepted removal and directory result intact and
        // the next refresh repairs the projection.
        let _ = self.refresh_shell().await;
        Ok(())
    }

    pub(super) fn apply_cloud_failure(&self, scope: &str, error: AppError) {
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

#[cfg(test)]
mod tests {
    use super::note_catalog_version;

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
