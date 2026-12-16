//! Shell, host connectivity, pairing and cloud-account intents.

use super::*;

/// A refresh loads the shell at most twice: once, plus one retry when the Cloud
/// account fence moved while the first load was pending.
const SHELL_LOAD_ATTEMPTS: usize = 2;

impl AppController {
    fn cloud_account_fence(&self) -> (Option<(String, String)>, u64) {
        let state = self.shared.state.lock().expect("app state");
        (
            state.shell.cloud_account_key(),
            state.shell.cloud_account_generation(),
        )
    }

    pub(super) async fn refresh_shell(&self) -> AppResult<()> {
        for attempt in 1..=SHELL_LOAD_ATTEMPTS {
            let (expected, expected_generation) = self.cloud_account_fence();
            let token = self.shared.mutate_mut(|state| state.shell.begin_load());
            match self.shared.backend.load_shell().await {
                Ok(status) => {
                    let status_account = status
                        .cloud
                        .account
                        .as_ref()
                        .map(|account| (account.account_id.clone(), account.issuer.clone()));
                    let mut applied = false;
                    let mut superseded = false;
                    self.shared.update(|state| {
                        if !state.shell.load_accepts(token) {
                            superseded = true;
                            return;
                        }
                        let current = state.shell.cloud_account_key();
                        let current_generation = state.shell.cloud_account_generation();
                        if shell_status_applies(
                            &expected,
                            expected_generation,
                            &status_account,
                            &current,
                            current_generation,
                        ) {
                            state.shell.apply_load(token, status);
                            applied = true;
                        }
                    });
                    if applied {
                        return Ok(());
                    }
                    if superseded || attempt == SHELL_LOAD_ATTEMPTS {
                        // Drop a stale result instead of reporting an error: a
                        // newer load or a concurrent account transition owns
                        // the shell, and its own outcome is authoritative.
                        self.shared.update(|state| state.shell.abandon_load(token));
                        return Ok(());
                    }
                }
                Err(error) => {
                    let error = AppError::from(error);
                    let mut applied = false;
                    let mut superseded = false;
                    self.shared.update(|state| {
                        if !state.shell.load_accepts(token) {
                            superseded = true;
                            return;
                        }
                        if state.shell.cloud_account_key() == expected
                            && state.shell.cloud_account_generation() == expected_generation
                        {
                            state.shell.fail_load(token, error.clone());
                            applied = true;
                        }
                    });
                    if applied {
                        return Err(error);
                    }
                    if superseded || attempt == SHELL_LOAD_ATTEMPTS {
                        self.shared.update(|state| state.shell.abandon_load(token));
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
        let mut subscription = self
            .shared
            .backend
            .start_host_monitor(hosts)
            .await
            .map_err(AppError::from)?;
        let shared = Arc::clone(&self.shared);
        let task = tokio::spawn(async move {
            while let Some(snapshot) = subscription.changes.recv().await {
                shared.update(|state| state.shell.apply_connection(snapshot));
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
        self.shared.update(|state| {
            state.conversation.close();
            state.attachments.reset_identity();
            state.session_list.reset_identity();
            state.session_management.reset_identity();
            state.shell.reset_identity();
        });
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
                        if prompt_open && decision_deadline.is_none() =>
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
                        timed_out = shared.reject_pairing_decision(generation);
                        decision_deadline = None;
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
            state.shell.cloud_mutate(|cloud| {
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
            state.shell.cloud_mutate(|cloud| {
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
        expected: &Option<(String, String)>,
        expected_generation: u64,
        scope: &str,
        error: AppError,
    ) -> bool {
        let mut applied = false;
        self.shared.update(|state| {
            let current_generation = state.shell.cloud_account_generation();
            state.shell.cloud_mutate(|cloud| {
                if cloud_account_result_applies(
                    expected,
                    expected_generation,
                    cloud.account_key(),
                    current_generation,
                ) {
                    cloud.fail(scope, error);
                    applied = true;
                }
            });
        });
        applied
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
                    state.shell.cloud_mutate(|cloud| {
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
                    state.shell.cloud_mutate(|cloud| {
                        if cloud.auth_result_applies(generation) {
                            cloud.attempt_cleared();
                            cloud.account(account);
                            applied = true;
                        }
                    });
                    if applied {
                        state.shell.clear_connections();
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
                    state.shell.cloud_mutate(|cloud| {
                        if cloud.auth_result_applies(generation) {
                            cloud.attempt_cleared();
                            cloud.account(account);
                            applied = true;
                        }
                    });
                    if applied {
                        state.shell.clear_connections();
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
                    state.shell.cloud_mutate(|cloud| {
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
        let (expected, expected_generation) = self.cloud_account_fence();
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_ACCOUNT));
        });
        match self.shared.backend.refresh_cloud_account().await {
            Ok(account) => {
                self.shared.update(|state| {
                    if cloud_account_result_applies(
                        &expected,
                        expected_generation,
                        state.shell.cloud_account_key(),
                        state.shell.cloud_account_generation(),
                    ) {
                        state.shell.cloud_mutate(|cloud| cloud.account(account));
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let mut applied = false;
                self.shared.update(|state| {
                    if !cloud_account_result_applies(
                        &expected,
                        expected_generation,
                        state.shell.cloud_account_key(),
                        state.shell.cloud_account_generation(),
                    ) {
                        return;
                    }
                    if matches!(
                        error.code,
                        ErrorCode::Unauthorized
                            | ErrorCode::AuthenticationRequired
                            | ErrorCode::AuthorizationExpired
                    ) {
                        // A revoked or expired session has no retained account; the
                        // shell must show the sign-in state plus the failure. There
                        // is no local sign-out left to confirm remotely.
                        state.shell.cloud_mutate(|cloud| cloud.signed_out(false));
                    }
                    state.shell.cloud_mutate(|cloud| {
                        cloud.fail(
                            crate::app_state::stores::cloud::SCOPE_ACCOUNT,
                            error.clone(),
                        )
                    });
                    applied = true;
                });
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_sign_out(&self) -> AppResult<()> {
        let (expected, expected_generation) = self.cloud_account_fence();
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_SIGNOUT));
        });
        match self.shared.backend.cloud_sign_out().await {
            Ok(confirmed) => {
                let mut applied = false;
                self.shared.update(|state| {
                    let current_generation = state.shell.cloud_account_generation();
                    state.shell.cloud_mutate(|cloud| {
                        if expected.as_ref() == cloud.account_key().as_ref()
                            && current_generation == expected_generation
                        {
                            cloud.signed_out(!confirmed);
                            applied = true;
                        }
                    });
                    if applied {
                        state.shell.clear_connections();
                    }
                });
                if !applied {
                    return Ok(());
                }
                self.clear_last_session().await;
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let mut applied = false;
                self.shared.update(|state| {
                    let current_generation = state.shell.cloud_account_generation();
                    state.shell.cloud_mutate(|cloud| {
                        if expected.as_ref() == cloud.account_key().as_ref()
                            && current_generation == expected_generation
                        {
                            cloud.fail(
                                crate::app_state::stores::cloud::SCOPE_SIGNOUT,
                                error.clone(),
                            );
                            applied = true;
                        }
                    });
                });
                if !applied {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn cloud_account_sessions(&self) -> AppResult<()> {
        let (expected, expected_generation) = self.cloud_account_fence();
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_SESSIONS));
        });
        match self.shared.backend.cloud_account_sessions().await {
            Ok(sessions) => {
                self.shared.update(|state| {
                    if cloud_account_read_applies(
                        &expected,
                        expected_generation,
                        state.shell.cloud_account_key(),
                        state.shell.cloud_account_generation(),
                    ) {
                        state.shell.cloud_mutate(|cloud| cloud.sessions(sessions));
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_account_read(
                    &expected,
                    expected_generation,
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
        let (expected, expected_generation) = self.cloud_account_fence();
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_REVOKE));
        });
        let result = match session_id {
            Some(session_id) => self.shared.backend.cloud_revoke_session(session_id).await,
            None => self.shared.backend.cloud_revoke_all_sessions().await,
        };
        match result {
            Ok(state_name) => {
                let session_id = session_id.map(str::to_owned);
                self.shared.update(|state| {
                    if cloud_account_read_applies(
                        &expected,
                        expected_generation,
                        state.shell.cloud_account_key(),
                        state.shell.cloud_account_generation(),
                    ) {
                        state.shell.cloud_mutate(|cloud| {
                            cloud.revoked(&state_name, session_id.as_deref());
                        });
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_account_read(
                    &expected,
                    expected_generation,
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
        let (expected, expected_generation) = self.cloud_account_fence();
        self.shared.update(|state| {
            state.shell.cloud_mutate(|cloud| {
                cloud.begin(crate::app_state::stores::cloud::SCOPE_DIRECTORY)
            });
        });
        match self.shared.backend.cloud_directory().await {
            Ok(hosts) => {
                self.shared.update(|state| {
                    if cloud_account_read_applies(
                        &expected,
                        expected_generation,
                        state.shell.cloud_account_key(),
                        state.shell.cloud_account_generation(),
                    ) {
                        state.shell.cloud_mutate(|cloud| cloud.directory(hosts));
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if !self.fail_cloud_account_read(
                    &expected,
                    expected_generation,
                    crate::app_state::stores::cloud::SCOPE_DIRECTORY,
                    error.clone(),
                ) {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    pub(super) async fn connect_cloud(&self, host_id: &str) -> AppResult<()> {
        if host_id.is_empty() || host_id.len() > 512 || host_id.chars().any(char::is_control) {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let (expected, expected_generation) = self.cloud_account_fence();
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.connect_started(host_id));
        });
        let outcome = match self.shared.backend.connect_cloud(host_id).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let error = AppError::from(error);
                let mut applied = false;
                self.shared.update(|state| {
                    if cloud_account_result_applies(
                        &expected,
                        expected_generation,
                        state.shell.cloud_account_key(),
                        state.shell.cloud_account_generation(),
                    ) {
                        state
                            .shell
                            .cloud_mutate(|cloud| cloud.connect_failed(error.clone()));
                        applied = true;
                    }
                });
                if !applied {
                    return Ok(());
                }
                return Err(error);
            }
        };
        let mut applied = false;
        self.shared.update(|state| {
            if cloud_account_result_applies(
                &expected,
                expected_generation,
                state.shell.cloud_account_key(),
                state.shell.cloud_account_generation(),
            ) {
                state
                    .shell
                    .cloud_mutate(|cloud| cloud.connect_finished(outcome));
                applied = true;
            }
        });
        if !applied {
            return Ok(());
        }
        // Connecting grants directory visibility; refresh it so the caller sees
        // the confirmed enrollment without a second user action.
        if let Ok(hosts) = self.shared.backend.cloud_directory().await {
            self.shared.update(|state| {
                if cloud_account_result_applies(
                    &expected,
                    expected_generation,
                    state.shell.cloud_account_key(),
                    state.shell.cloud_account_generation(),
                ) {
                    state.shell.cloud_mutate(|cloud| cloud.directory(hosts));
                }
            });
        }
        Ok(())
    }

    pub(super) fn apply_cloud_failure(&self, scope: &str, error: AppError) {
        self.shared.update(|state| {
            state.shell.cloud_mutate(|cloud| cloud.fail(scope, error));
        });
    }
}

/// A shell status belongs only to the account that was current when the load
/// started. A status that reports an account while none was expected (or the
/// reverse) may have been captured across an account transition, so it is
/// dropped instead of overwriting the current shell.
fn shell_status_applies(
    expected: &Option<(String, String)>,
    expected_generation: u64,
    observed: &Option<(String, String)>,
    current: &Option<(String, String)>,
    current_generation: u64,
) -> bool {
    observed == expected && current == expected && current_generation == expected_generation
}

/// A per-account read may still settle into the retained signed-out review
/// state, but it must never cross into a different signed-in account.
fn cloud_account_read_applies(
    expected: &Option<(String, String)>,
    expected_generation: u64,
    current: Option<(String, String)>,
    current_generation: u64,
) -> bool {
    match (expected, current) {
        (Some(expected), Some(current)) => {
            *expected == current && expected_generation == current_generation
        }
        (_, None) => true,
        (None, Some(_)) => false,
    }
}

/// Success and failure of an account refresh belong only to the account that
/// issued the refresh. A signed-out state or a different account ignores it.
fn cloud_account_result_applies(
    expected: &Option<(String, String)>,
    expected_generation: u64,
    current: Option<(String, String)>,
    current_generation: u64,
) -> bool {
    matches!(
        (expected, current),
        (Some(expected), Some(current))
            if *expected == current && expected_generation == current_generation
    )
}
