use super::*;

#[uniffi::export]
impl MobileCore {
    /// Begin the native iOS authorization-code flow. Core owns the attempt,
    /// PKCE material and Cloud state; only the hosted URL crosses this seam.
    pub fn cloud_auth_start(&self) -> Result<CloudAuthAttemptView, MobileError> {
        let attempt = self.run(QUERY_TIMEOUT, self.core.cloud_auth_start())?;
        Ok(CloudAuthAttemptView {
            url: attempt.url,
            attempt_id: attempt.attempt_id,
        })
    }

    /// Begin the Android authorization-code flow. The Cloud routes are the
    /// Android-scoped ones and the callback is the registered HTTPS App Link.
    pub fn cloud_auth_start_android(&self) -> Result<CloudAuthAttemptView, MobileError> {
        let attempt = self.run(QUERY_TIMEOUT, self.core.cloud_auth_start_android())?;
        Ok(CloudAuthAttemptView {
            url: attempt.url,
            attempt_id: attempt.attempt_id,
        })
    }

    /// Recover a lost exchange response with the pending attempt credential and
    /// the scoped `/me`. This never replays the authorization code.
    pub fn cloud_auth_recover(&self) -> Result<CloudAccountView, MobileError> {
        let account = self.run(QUERY_TIMEOUT, self.core.cloud_auth_recover())?;
        Ok(CloudAccountView::from(account))
    }

    /// Complete the exact pending attempt from the callback URL. Only this
    /// path establishes an account session for the native flow.
    pub fn cloud_auth_complete(
        &self,
        callback_url: String,
    ) -> Result<CloudAccountView, MobileError> {
        if callback_url.is_empty() || callback_url.len() > MAX_CALLBACK_BYTES {
            return Err(MobileError::invalid_input());
        }
        let account = self.run(QUERY_TIMEOUT, self.core.cloud_auth_complete(&callback_url))?;
        Ok(account.into())
    }

    /// Drop the pending attempt. A late callback can no longer complete it.
    pub fn cloud_auth_cancel(&self) -> Result<(), MobileError> {
        self.run(QUERY_TIMEOUT, self.core.cloud_auth_cancel())
    }

    /// Locally retained verified account plus pending remote sign-out state.
    pub fn cloud_status(&self) -> Result<CloudAccountStatusView, MobileError> {
        let account = self
            .core
            .account_status()
            .map_err(MobileError::from)?
            .map(CloudAccountView::from);
        let logout_pending = self
            .core
            .account_logout_pending()
            .map_err(MobileError::from)?;
        Ok(CloudAccountStatusView {
            account,
            logout_pending,
        })
    }

    /// Verify the current session against Cloud and refresh its expiry.
    pub fn cloud_refresh_status(&self) -> Result<CloudAccountView, MobileError> {
        let account = self.run(QUERY_TIMEOUT, self.core.refresh_account_status())?;
        Ok(account.into())
    }

    /// End this Cloud app session. `false` means the remote sign-out is still
    /// pending and will be retried on the next account request.
    pub fn cloud_sign_out(&self) -> Result<bool, MobileError> {
        let complete = self.run(COMMAND_TIMEOUT, self.core.logout())?;
        self.stop_watch();
        Ok(complete)
    }

    /// Account app sessions. Only stable session metadata is returned.
    pub fn cloud_account_sessions(&self) -> Result<Vec<CloudAccountSessionView>, MobileError> {
        let sessions = self.run(QUERY_TIMEOUT, self.core.cloud_account_sessions())?;
        Ok(sessions.into_iter().map(Into::into).collect())
    }

    /// Revoke one account app session and return its resulting state.
    pub fn cloud_revoke_session(&self, session_id: String) -> Result<String, MobileError> {
        validate_id(&session_id)?;
        let state = self.run(
            COMMAND_TIMEOUT,
            self.core.revoke_cloud_account_session(&session_id),
        )?;
        Ok(state.as_str().to_owned())
    }

    /// Revoke every account app session and return the resulting state.
    pub fn cloud_revoke_all_sessions(&self) -> Result<String, MobileError> {
        let state = self.run(
            COMMAND_TIMEOUT,
            self.core.revoke_all_cloud_account_sessions(),
        )?;
        Ok(state.as_str().to_owned())
    }

    /// The account's Cloud computer directory.
    pub fn cloud_hosts(&self) -> Result<Vec<CloudDirectoryHostView>, MobileError> {
        let hosts = self.run(QUERY_TIMEOUT, self.core.account_hosts())?;
        Ok(hosts.into_iter().map(Into::into).collect())
    }

    /// Connect one explicitly selected eligible Cloud computer. Core confirms
    /// the grant and persists recovery state before this returns.
    pub fn connect_cloud(&self, host_id: String) -> Result<CloudConnectResultView, MobileError> {
        validate_id(&host_id)?;
        let outcome = self.run(COMMAND_TIMEOUT, self.core.connect_cloud(&host_id))?;
        Ok(outcome.into())
    }
}
