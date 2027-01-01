//! Native authorization-code exchange and callback recovery.

use super::*;

impl AccountClient {
    /// Begin one native iOS authorization-code attempt.
    ///
    /// Core generates the attempt ID, PKCE verifier/challenge and the local
    /// credential/revocation pair, asks Cloud for the hosted URL, then retains
    /// the URL's state and deadline with the attempt in the SecretStore. An
    /// unexpired pending attempt for the same platform is preserved and the
    /// start is refused (`Conflict`) so a restart cannot overwrite the only
    /// credential able to recover/revoke a session Cloud may have committed;
    /// callers recover or cancel it first. An expired attempt (or a pending
    /// attempt for the other platform, kept source-compatible for explicit
    /// platform switching) is replaced so its late callback cannot win.
    pub async fn auth_start(&self) -> CoreResult<CloudAuthAttempt> {
        self.auth_start_platform(CloudAuthPlatform::Ios).await
    }

    /// Begin one native authorization-code attempt for `platform`.
    pub async fn auth_start_platform(
        &self,
        platform: CloudAuthPlatform,
    ) -> CoreResult<CloudAuthAttempt> {
        let attempt_id = hex::encode(crate::util::random_bytes(16));
        {
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            // A restarted client (or any second caller) must not overwrite an
            // unexpired pending attempt: its credential/revocation material is
            // the only way to recover or revoke a session Cloud may already
            // have committed. Recovery happens before start in Core; direct
            // callers must cancel or recover the retained attempt explicitly.
            if state
                .ios
                .as_ref()
                .is_some_and(|pending| pending.expires > unix_now() && pending.platform == platform)
            {
                return Err(CoreError::Conflict(
                    "a pending Cloud sign-in attempt must be recovered or cancelled before starting another"
                        .into(),
                ));
            }
            state.native_start = Some(attempt_id.clone());
            self.save(&state)?;
        }
        let credential = new_token();
        let revocation = new_token();
        let verifier = new_token();
        let proof_key = new_proof_key();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Begin<'a> {
            attempt_id: &'a str,
            credential_digest: String,
            revocation_digest: String,
            code_challenge: &'a str,
            code_challenge_method: &'a str,
            redirect_uri: &'a str,
            proof_public_key: String,
            /// Android Cloud routes bind the attempt to the app instance.
            /// iOS keeps its existing body.
            #[serde(skip_serializing_if = "Option::is_none")]
            instance_id: Option<&'a str>,
        }
        let manifest = self.instance.manifest()?;
        let android_instance = match platform {
            CloudAuthPlatform::Android => Some(
                manifest
                    .as_ref()
                    .map(|manifest| manifest.id.as_str())
                    .ok_or(CoreError::Unauthorized)?,
            ),
            CloudAuthPlatform::Ios => None,
        };
        let response = self
            .http
            .post(self.endpoint(platform.attempts_path())?)
            .json(&Begin {
                attempt_id: &attempt_id,
                credential_digest: token_digest(&credential),
                revocation_digest: token_digest(&revocation),
                code_challenge: &challenge,
                code_challenge_method: "S256",
                redirect_uri: platform.redirect_uri(self.cloud_environment()),
                proof_public_key: session_proof_public_key(&proof_key)
                    .ok_or_else(|| CoreError::InvalidInput("session proof key".into()))?,
                instance_id: android_instance,
            })
            .send()
            .await
            .map_err(request_error)?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BeginResponse {
            authorization_url: String,
            expires_at: u64,
        }
        let begin: BeginResponse = decode_created(response).await?;
        let url =
            Url::parse(&begin.authorization_url).map_err(|_| CoreError::ProtocolIncompatible)?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || !platform.validate_authorization_url(&url, &self.issuer)
        {
            return Err(CoreError::ProtocolIncompatible);
        }
        let cloud_state = single_query_value(&url, "state")
            .filter(|value| !value.is_empty() && value.len() <= 512)
            .ok_or(CoreError::ProtocolIncompatible)?;
        let now = unix_now();
        if begin.expires_at <= now || begin.expires_at > now.saturating_add(MAX_LOGIN) {
            return Err(CoreError::ProtocolIncompatible);
        }
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if state.native_start.as_deref() != Some(attempt_id.as_str()) {
            return Err(CoreError::Unauthorized);
        }
        state.native_start = None;
        state.ios = Some(IOSAttempt {
            attempt_id: attempt_id.clone(),
            credential,
            revocation,
            verifier,
            challenge,
            state: cloud_state,
            expires: begin.expires_at,
            proof_key,
            platform,
            exchange_started: false,
        });
        self.save(&state)?;
        Ok(CloudAuthAttempt {
            url: url.into(),
            attempt_id,
        })
    }

    /// Complete the exact pending iOS attempt from one callback URL.
    ///
    /// The attempt leaves the pending slot only after Cloud returns a valid
    /// session, so an expired, cancelled, replayed or mismatched callback leaves
    /// the instance signed out (or in its prior verified state) and can never
    /// establish a session. The URL's raw code is never persisted or logged.
    pub async fn auth_complete(&self, callback_url: &str) -> CoreResult<SignedInAccount> {
        let (mut attempt, code, cloud_state) = {
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            let attempt = state.ios.as_mut().ok_or(CoreError::Unauthorized)?;
            if attempt.proof_key.is_empty() {
                return Err(CoreError::AuthenticationRequired);
            }
            let parsed = Url::parse(callback_url)
                .map_err(|_| CoreError::InvalidInput("invalid Cloud sign-in callback".into()))?;
            if !attempt
                .platform
                .accepts_callback(&parsed, self.cloud_environment())
                || parsed
                    .query_pairs()
                    .any(|(key, _)| key == "error" || key == "error_description")
            {
                return Err(CoreError::Unauthorized);
            }
            let code = single_query_value(&parsed, "code")
                .filter(|value| !value.is_empty() && value.len() <= 4096)
                .ok_or(CoreError::Unauthorized)?;
            let cloud_state = single_query_value(&parsed, "state")
                .filter(|value| !value.is_empty() && value.len() <= 512)
                .ok_or(CoreError::Unauthorized)?;
            if attempt.expires <= unix_now() {
                state.ios = None;
                self.save(&state)?;
                return Err(CoreError::Unauthorized);
            }
            if attempt.exchange_started
                || !same_secret(&attempt.state, &cloud_state)
                || URL_SAFE_NO_PAD.encode(Sha256::digest(attempt.verifier.as_bytes()))
                    != attempt.challenge
            {
                return Err(CoreError::Unauthorized);
            }

            // Persist the reservation before sending the one-use code. An
            // interrupted exchange can only recover via the original credential.
            attempt.exchange_started = true;
            let attempt = attempt.clone();
            self.save(&state)?;
            (attempt, Zeroizing::new(code), Zeroizing::new(cloud_state))
        };

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Exchange<'a> {
            attempt_id: &'a str,
            code: &'a str,
            state: &'a str,
            code_verifier: &'a str,
        }
        let response = self
            .http
            .post(self.endpoint(attempt.platform.exchange_path())?)
            .json(&Exchange {
                attempt_id: &attempt.attempt_id,
                code: &code,
                state: &cloud_state,
                code_verifier: &attempt.verifier,
            })
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        let response: IOSSessionResponse = match decode_scoped(response).await {
            Ok(session) => session,
            Err(error)
                if status.is_success()
                    || matches!(error, CoreError::Timeout | CoreError::Unavailable(_)) =>
            {
                // Cloud may already have committed the session. Keep the
                // attempt so recovery can use the original credential.
                return Err(error);
            }
            Err(error) => {
                // Cloud consumed the attempt even for a rejected exchange. Drop
                // it so the same attempt can never be retried.
                let _lock = self.lock("account.lock").await?;
                let mut state = load_state(&self.secrets)?;
                if state
                    .ios
                    .as_ref()
                    .is_some_and(|pending| pending.attempt_id == attempt.attempt_id)
                {
                    state.ios = None;
                    self.save(&state)?;
                }
                return Err(error);
            }
        };
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        let active = response.session;
        self.check_native_attempt(&mut state, &attempt, &active.session_id)?;
        if response.state != "active" || self.validate_native_session(&active).is_err() {
            // Cloud committed an App Session but the response is not an
            // installable session. Queue the session's revocation with the
            // attempt credential before retiring the attempt; otherwise the
            // only credential that can sign it out is dropped and a live
            // remote session leaks until it expires.
            queue_session_revocation(
                &mut state,
                &active.session_id,
                std::mem::take(&mut attempt.revocation),
            );
            state.ios = None;
            self.save(&state)?;
            return Err(CoreError::ProtocolIncompatible);
        }
        self.install_native_session(&mut state, &mut attempt, active)
    }

    /// Recover an exchange whose response was lost after Cloud may have
    /// committed the App Session. Uses only the attempt's original credential
    /// with the scoped `/me`, clears the attempt on success and never replays
    /// the authorization code. An inconclusive lookup keeps the attempt.
    pub async fn auth_recover(&self) -> CoreResult<SignedInAccount> {
        let mut attempt = {
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            let attempt = state.ios.take().ok_or(CoreError::Unauthorized)?;
            if attempt.expires <= unix_now() {
                self.save(&state)?;
                return Err(CoreError::Unauthorized);
            }
            if attempt.proof_key.is_empty() {
                // This attempt has no recoverable proof material; retire the
                // dead pending record while holding `account.lock` instead of
                // leaving it on disk forever (state.ios was already taken).
                self.save(&state)?;
                return Err(CoreError::AuthenticationRequired);
            }
            attempt
        };
        let response = self
            .http
            .get(self.endpoint("me")?)
            .bearer_auth(&attempt.credential)
            .send()
            .await
            .map_err(request_error)?;
        let active: ActiveSession = match decode_success(response).await {
            Ok(active) => active,
            Err(error) if matches!(error, CoreError::Unauthorized | CoreError::Revoked) => {
                // 401/403 (or a revoked device) is a definitive rejection of
                // the attempt credential: Cloud consumed the attempt and will
                // never yield a session from it, so retire the pending record.
                // Uncertain failures (timeout, 5xx, transport) keep it above.
                self.retire_pending_attempt(&attempt.attempt_id).await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if let Err(error) = self.validate_native_session(&active) {
            // The scoped `/me` answered for this attempt, so Cloud holds the
            // session; queue its revocation before retiring the attempt (a
            // concurrent cancel may already have retired it) so a rejected
            // recovery cannot leak a live App Session.
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            if state
                .ios
                .as_ref()
                .is_some_and(|pending| pending.attempt_id == attempt.attempt_id)
            {
                state.ios = None;
            }
            queue_session_revocation(&mut state, &active.session_id, attempt.revocation.clone());
            self.save(&state)?;
            return Err(error);
        }
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        self.check_native_attempt(&mut state, &attempt, &active.session_id)?;
        self.install_native_session(&mut state, &mut attempt, active)
    }

    /// Whether local durable state holds a pending native attempt (including
    /// an expired one, which recovery retires). Used by Core's cold-restart
    /// recovery decision without exposing any attempt credential.
    pub(crate) fn has_pending_auth_attempt(&self) -> CoreResult<bool> {
        Ok(load_state(&self.secrets)?.ios.is_some())
    }

    /// Remove a definitively dead pending attempt, only if it is still the
    /// same attempt that was recovered (a concurrent cancel/new start wins).
    async fn retire_pending_attempt(&self, attempt_id: &str) -> CoreResult<()> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if state
            .ios
            .as_ref()
            .is_some_and(|pending| pending.attempt_id == attempt_id)
        {
            state.ios = None;
            self.save(&state)?;
        }
        Ok(())
    }

    fn validate_native_session(&self, active: &ActiveSession) -> CoreResult<()> {
        self.validate_active(active)?;
        let verified = &active.account;
        if verified.account.id.is_empty()
            || verified.account.subject.is_empty()
            || verified.workspace.id.is_empty()
            || Url::parse(&verified.account.issuer).is_err()
        {
            return Err(CoreError::ProtocolIncompatible);
        }
        Ok(())
    }

    fn install_native_session(
        &self,
        state: &mut AccountState,
        attempt: &mut IOSAttempt,
        active: ActiveSession,
    ) -> CoreResult<SignedInAccount> {
        // The instance manifest is the local scope authority. A response for a
        // different account or workspace cannot replace an existing binding,
        // and the already-committed remote session must be queued for revocation.
        if let Err(error) = self.instance.bind_account(&active.account.scope()) {
            state.ios = None;
            queue_session_revocation(
                state,
                &active.session_id,
                std::mem::take(&mut attempt.revocation),
            );
            self.save(state)?;
            return Err(error);
        }
        state.ios = None;
        // A fresh sign-in revalidates any retained push journal: a workspace
        // sign-out, account disable or session revocation may have purged the
        // Cloud rows while this installation was signed out, and a journal
        // stamped for another account must never be replayed with this one.
        let next_scope = push::account_scope(&active.account);
        state.push.reconcile_after_sign_in(&next_scope);
        if let Some(mut previous) = state.active.take() {
            if previous.id != active.session_id {
                state.logouts.push(Logout {
                    id: std::mem::take(&mut previous.id),
                    revocation: std::mem::take(&mut previous.revocation),
                });
            }
        }
        state.active = Some(Session {
            id: active.session_id,
            credential: std::mem::take(&mut attempt.credential),
            revocation: std::mem::take(&mut attempt.revocation),
            expires: active.expires_at,
            verified: active.account.clone(),
            regional: None,
            proof_key: std::mem::take(&mut attempt.proof_key),
        });
        self.save(state)?;
        Ok(active.account)
    }

    fn check_native_attempt(
        &self,
        state: &mut AccountState,
        attempt: &IOSAttempt,
        session_id: &str,
    ) -> CoreResult<()> {
        if state
            .ios
            .as_ref()
            .is_some_and(|pending| pending.attempt_id == attempt.attempt_id)
        {
            return Ok(());
        }
        // A cancelled attempt may have established a session remotely before
        // its reply arrived. Queue revocation of exactly that session unless
        // a concurrent recovery already installed it locally.
        if queue_session_revocation(state, session_id, attempt.revocation.clone()) {
            self.save(state)?;
        }
        Err(CoreError::Unauthorized)
    }

    /// Cancel the pending iOS attempt. A callback that arrives afterwards can
    /// no longer complete the exchange locally.
    pub async fn auth_cancel(&self) -> CoreResult<()> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        state.ios = None;
        state.native_start = None;
        self.save(&state)
    }
}
