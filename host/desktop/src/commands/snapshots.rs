use super::*;

/// Canonical runtime status for every window.
#[tauri::command]
pub fn runtime_snapshot(state: State<'_, AppState>) -> Result<RuntimeSnapshot, CommandError> {
    state.runtime_snapshot().map_err(CommandError::from)
}

/// Device and pairing details are available only to the local Hub windows.
#[tauri::command]
pub fn owner_snapshot(
    state: State<'_, AppState>,
) -> Result<whalerein_hub::OwnerSnapshot, CommandError> {
    state.owner_view()
}

impl AppState {
    pub(crate) fn owner_view(&self) -> Result<whalerein_hub::OwnerSnapshot, CommandError> {
        let runtime = self.runtime()?;
        let snapshot = runtime.snapshot();
        Ok(match runtime.router() {
            Ok(router) => router.owner_snapshot(snapshot),
            Err(_) => whalerein_hub::OwnerSnapshot {
                runtime: snapshot,
                ..Default::default()
            },
        })
    }
}

#[tauri::command]
pub fn owner_agent_incarnation(
    state: State<'_, AppState>,
    agent_id: String,
) -> Result<Option<whalerein_hub::OwnerAgentIncarnation>, CommandError> {
    state
        .hub()?
        .owner_agent_incarnation(&agent_id)
        .map_err(CommandError::from)
}

impl AppState {
    pub(crate) fn disconnect_owner_device(&self, device_id: &str) -> Result<(), CommandError> {
        self.runtime()?.router()?.disconnect_device(device_id);
        Ok(())
    }

    pub(crate) fn revoke_owner_device(&self, device_id: &str) -> Result<(), CommandError> {
        self.runtime()?
            .router()?
            .revoke_device(device_id)
            .map_err(CommandError::from)
    }

    pub(crate) fn decide_owner_pairing(
        &self,
        claim_id: &str,
        approve: bool,
    ) -> Result<(), CommandError> {
        // Capture the claim identity before the decision commits: the Hub API
        // reports only success/failure, and the owner snapshot stops listing
        // the request as soon as the claim is decided.
        //
        // A claim that was already pending when the current invitation was
        // minted cannot belong to it (it predates the QR being displayed), so
        // approving it keeps the new window waiting instead of terminating it.
        let outcome = (approve && self.pending_invitation_accepts_claim(claim_id))
            .then(|| self.claimed_device(claim_id));
        self.runtime()?
            .router()?
            .decide_pairing(claim_id, approve)
            .map_err(CommandError::from)?;
        if let Some(outcome) = outcome {
            // The approval committed on a claim created after the invitation
            // was minted, so the backend now owns the terminal `paired` outcome
            // the pairing window reports. Rejections and old claims keep the
            // invitation waiting.
            self.record_paired_outcome(outcome);
        }
        Ok(())
    }

    /// Device identity of one pending claim, as reported by the owner snapshot.
    ///
    /// A claim that is no longer listed still yields an outcome: the approval
    /// committed, only the device identity is unavailable for the detail copy.
    fn claimed_device(&self, claim_id: &str) -> crate::state::PairedOutcome {
        let reported = self.owner_view().ok().and_then(|snapshot| {
            snapshot
                .pairing_requests
                .iter()
                .find(|request| request.claim_id == claim_id)
                .map(|request| (request.device_id.clone(), request.display_name.clone()))
        });
        match reported {
            Some((device_id, display_name)) => crate::state::PairedOutcome {
                device_id: Some(device_id),
                display_name: Some(display_name),
            },
            None => crate::state::PairedOutcome {
                device_id: None,
                display_name: None,
            },
        }
    }

    pub(crate) async fn toggle_owner_agent(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<Vec<SourceView>, CommandError> {
        let result = if enabled {
            enable_source(self, id).await
        } else {
            disable_source(self, id).await
        };
        self.sync_sleep_guard();
        result
    }
}
