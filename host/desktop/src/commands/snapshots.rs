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
        self.runtime()?
            .router()?
            .decide_pairing(claim_id, approve)
            .map_err(CommandError::from)
    }

    pub(crate) async fn toggle_owner_agent(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<Vec<SourceView>, CommandError> {
        if enabled {
            enable_source(self, id).await
        } else {
            disable_source(self, id).await
        }
    }
}
