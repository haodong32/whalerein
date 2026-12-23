//! The only retained FINISH request lives in SecretStore, never config or logs.
use super::*;
use serde::{Deserialize, Serialize};
use whalerein_proto::{
    ErrorCode, PairingClaimRequest, PairingClaimResponse, PairingClaimStatus, PairingPhase,
};

#[derive(Serialize, Deserialize)]
pub(super) struct PendingPairing {
    pub config: PersistedConfig,
    pub finish: PairingClaimRequest,
    pub device_public_key: Vec<u8>,
    #[serde(default)]
    pub admission_marker: Option<String>,
    #[serde(default)]
    pub admission_epoch: Option<String>,
}

pub(super) fn pairing_admission_error(error: std::io::Error) -> CoreError {
    if crate::security::device::retryable_admission_error(&error) {
        CoreError::Unavailable("profile admission lock is busy; retry".into())
    } else {
        CoreError::Config("profile admission lock unavailable".into())
    }
}

/// Upper bound for retained forensic pairing records. The oldest record is
/// dropped first, so `pairing-history` stays readable on long-lived profiles.
const MAX_PAIRING_HISTORY: usize = 32;

/// Errors that close a retained FINISH: the original invitation can never be
/// used again, so retrying `operation recover <id>` would loop forever.
fn pairing_terminal(error: &CoreError) -> bool {
    error.pairing_closed()
        || matches!(
            error,
            CoreError::Api {
                code: Some(ErrorCode::Expired | ErrorCode::ApprovalRejected),
                ..
            }
        )
}

const PAIRING_POLL_INTERVAL: Duration = Duration::from_secs(1);
const PAIRING_POLL_LIMIT: Duration = Duration::from_secs(600);

impl Core {
    /// Return minimal durable records of pairings that committed but can no longer be recovered.
    pub fn pairing_history(&self) -> CoreResult<Vec<crate::api::PairingHistoryRecord>> {
        if self.instance.is_some() && !self.options.data_dir.is_dir() {
            return Ok(Vec::new());
        }
        let Some(device_id) = crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )?
        else {
            return Ok(Vec::new());
        };
        let Some(bytes) = self
            .options
            .secrets
            .load(&keys::pairing_history(&device_id))?
        else {
            return Ok(Vec::new());
        };
        let mut records: Vec<crate::api::PairingHistoryRecord> = serde_json::from_slice(&bytes)
            .map_err(|_| CoreError::Security("invalid pairing history".into()))?;
        if records.len() > MAX_PAIRING_HISTORY {
            records.drain(0..records.len() - MAX_PAIRING_HISTORY);
        }
        Ok(records)
    }

    /// Persist a bounded history snapshot. Oldest records are dropped first.
    fn save_pairing_history(
        &self,
        device_id: &str,
        records: &mut Vec<crate::api::PairingHistoryRecord>,
    ) -> CoreResult<()> {
        if records.len() > MAX_PAIRING_HISTORY {
            records.drain(0..records.len() - MAX_PAIRING_HISTORY);
        }
        let encoded = serde_json::to_vec(records)
            .map_err(|_| CoreError::Internal("could not encode pairing history".into()))?;
        self.options
            .secrets
            .save(&keys::pairing_history(device_id), &encoded)?;
        Ok(())
    }

    /// A newly confirmed pairing supersedes records that a previous recovery
    /// already resolved. Unresolved records stay: they may still describe an
    /// uncertain grant that needs manual verification.
    fn prune_resolved_pairing_history_for_host(&self, device_id: &str, host_id: &str) {
        let Ok(mut records) = self.pairing_history() else {
            return;
        };
        let before = records.len();
        records.retain(|item| !(item.host_id == host_id && item.status == "confirmed"));
        if records.len() != before {
            let _ = self.save_pairing_history(device_id, &mut records);
        }
    }

    /// Replay only the retained FINISH until we get its first answer, then
    /// observe the same authenticated claim without submitting Noise again.
    pub(super) async fn await_standalone_approval(
        &self,
        access: &AccessClient,
        pending: &PendingPairing,
    ) -> CoreResult<PairingClaimResponse> {
        let mut request = pending.finish.clone();
        let mut deadline = tokio::time::Instant::now() + PAIRING_POLL_LIMIT;
        loop {
            let response = tokio::time::timeout_at(deadline, access.pair_claim(&request)).await;
            match response {
                Ok(Ok(reply)) => {
                    if reply.claim_id != request.claim_id
                        || reply.host_id != pending.config.host_id
                        || reply.device_id != request.device_id
                        || reply.phase != request.phase
                    {
                        return Err(CoreError::Security(
                            "pairing status response mismatch".into(),
                        ));
                    }
                    if reply.protocol_version != whalerein_proto::PROTOCOL_VERSION {
                        return Err(CoreError::ProtocolIncompatible);
                    }
                    match PairingClaimStatus::try_from(reply.status).unwrap_or_default() {
                        PairingClaimStatus::Committed => return Ok(reply),
                        PairingClaimStatus::Rejected => {
                            return Err(CoreError::Api {
                                code: Some(ErrorCode::ApprovalRejected),
                                message: "the Host owner rejected the pairing request".into(),
                            });
                        }
                        PairingClaimStatus::Expired => {
                            return Err(CoreError::Api {
                                code: Some(ErrorCode::Expired),
                                message: "the pairing request expired".into(),
                            });
                        }
                        PairingClaimStatus::PendingApproval
                        | PairingClaimStatus::ApprovedPendingCommit => {
                            if request.phase == PairingPhase::Finish as i32 {
                                let remaining = reply
                                    .expires_at_unix_ms
                                    .saturating_sub(crate::util::now_unix_ms())
                                    .max(0) as u64;
                                deadline = deadline.min(
                                    tokio::time::Instant::now() + Duration::from_millis(remaining),
                                );
                            }
                        }
                        PairingClaimStatus::Unspecified => {
                            return Err(CoreError::ProtocolIncompatible);
                        }
                    }
                }
                Ok(Err(error)) => {
                    let retryable = error.is_retryable_transport();
                    let error = CoreError::invitation_claim_classification(&error)
                        .unwrap_or_else(|| CoreError::from_pairing_access(error));
                    let polling = request.phase == PairingPhase::Status as i32;
                    if !polling
                        || (!retryable && !matches!(error, CoreError::PairingCommittedUnconfirmed))
                    {
                        return Err(error);
                    }
                }
                Err(_) => return Err(CoreError::Timeout),
            }
            request.phase = PairingPhase::Status as i32;
            if tokio::time::Instant::now() + PAIRING_POLL_INTERVAL >= deadline {
                return Err(CoreError::Timeout);
            }
            tokio::time::sleep(PAIRING_POLL_INTERVAL).await;
        }
    }

    pub(super) fn settle_pairing_terminal(
        &self,
        pending: &PendingPairing,
        error: &CoreError,
    ) -> CoreResult<()> {
        if matches!(
            error,
            CoreError::PairingCommittedUnavailable | CoreError::PairingCommittedUnconfirmed
        ) {
            let mut records = self.pairing_history()?;
            let record = crate::api::PairingHistoryRecord {
                claim_id: pending.finish.claim_id.clone(),
                host_id: pending.config.host_id.clone(),
                fingerprint: pending
                    .config
                    .host_fingerprint
                    .clone()
                    .ok_or_else(|| CoreError::Security("pending Host pin missing".into()))?,
                status: if matches!(error, CoreError::PairingCommittedUnavailable) {
                    "committed_unavailable"
                } else {
                    "committed_host_confirmation_unknown"
                }
                .into(),
            };
            if let Some(existing) = records
                .iter_mut()
                .find(|item| item.claim_id == record.claim_id)
            {
                if existing.host_id != record.host_id
                    || !crate::pairing::fingerprints_match(
                        &existing.fingerprint,
                        &record.fingerprint,
                    )
                {
                    return Err(CoreError::Security(
                        "pairing history identity conflict".into(),
                    ));
                }
                match (existing.status.as_str(), record.status.as_str()) {
                    (
                        "committed_host_confirmation_unknown" | "unconfirmed_revoked",
                        "committed_unavailable",
                    ) => existing.status = record.status,
                    (
                        "committed_host_confirmation_unknown",
                        "committed_host_confirmation_unknown",
                    )
                    | ("committed_unavailable", "committed_unavailable")
                    | ("committed_unavailable", "committed_host_confirmation_unknown")
                    | ("unconfirmed_revoked", "committed_host_confirmation_unknown") => {}
                    _ => return Err(CoreError::Security("invalid pairing history state".into())),
                }
            } else {
                records.push(record);
            }
            self.save_pairing_history(&pending.config.device_id, &mut records)?;
        }
        if pairing_terminal(error) {
            self.options
                .secrets
                .delete(&keys::pending_pairing(&pending.config.device_id))?;
        }
        Ok(())
    }

    fn record_pairing_confirmation_if_observed(&self, pending: &PendingPairing) -> CoreResult<()> {
        let mut records = self.pairing_history()?;
        if let Some(record) = records
            .iter_mut()
            .find(|item| item.claim_id == pending.finish.claim_id)
        {
            if record.host_id != pending.config.host_id
                || pending
                    .config
                    .host_fingerprint
                    .as_deref()
                    .is_none_or(|pin| !crate::pairing::fingerprints_match(pin, &record.fingerprint))
            {
                return Err(CoreError::Security(
                    "pairing history identity conflict".into(),
                ));
            }
            if record.status == "committed_host_confirmation_unknown" {
                record.status = "confirmed".into();
                self.save_pairing_history(&pending.config.device_id, &mut records)?;
            }
        }
        Ok(())
    }

    /// Preserve only an opaque identity after confirmed global revocation, then
    /// remove the retained FINISH (which contains a transport credential).
    pub(super) fn redact_pending_pairing_after_revocation(
        &self,
        device_id: &str,
        directory: &std::fs::File,
    ) -> CoreResult<()> {
        // A pairing explicitly started after completed revocation belongs to
        // this same generation; startup cleanup must not erase its FINISH.
        if let (Ok(Some(mut pending)), Ok(marker), Ok(epoch)) = (
            self.load_pending_pairing(device_id),
            super::revoked_commands::marker_in(directory),
            super::revoked_commands::pairing_epoch_in(directory),
        ) {
            if marker
                .as_deref()
                .and_then(super::revoked_commands::confirmed_phase)
                .is_some_and(|phase| matches!(phase, "saved" | "lost"))
                && pending.admission_marker == marker
            {
                if pending.admission_epoch == epoch {
                    return Ok(());
                }
                // An older pending record that already names this exact
                // completed marker was admitted after that revocation. Bind
                // the newly introduced epoch without discarding its FINISH.
                if pending.admission_epoch.is_none() && epoch.is_some() {
                    pending.admission_epoch = epoch;
                    let bytes = serde_json::to_vec(&pending).map_err(|_| {
                        CoreError::Internal("could not encode pending pairing".into())
                    })?;
                    self.options
                        .secrets
                        .save(&keys::pending_pairing(device_id), &bytes)?;
                    return Ok(());
                }
            }
        }
        let retained = (|| -> CoreResult<()> {
            let Some(pending) = self.load_pending_pairing(device_id)? else {
                return Ok(());
            };
            let claim = &pending.finish.claim_id;
            if claim.len() != 32
                || !claim
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            {
                return Err(CoreError::Security(
                    "invalid pending pairing identity".into(),
                ));
            }
            let record = crate::api::PairingHistoryRecord {
                claim_id: claim.clone(),
                host_id: pending.config.host_id.clone(),
                fingerprint: pending
                    .config
                    .host_fingerprint
                    .clone()
                    .ok_or_else(|| CoreError::Security("pending Host pin missing".into()))?,
                status: "unconfirmed_revoked".into(),
            };
            let mut history = self.pairing_history()?;
            if let Some(existing) = history.iter().find(|item| item.claim_id == record.claim_id) {
                if existing.host_id != record.host_id
                    || !crate::pairing::fingerprints_match(
                        &existing.fingerprint,
                        &record.fingerprint,
                    )
                {
                    return Err(CoreError::Security(
                        "pairing history identity conflict".into(),
                    ));
                }
            } else {
                history.push(record);
            }
            self.save_pairing_history(device_id, &mut history)?;
            Ok(())
        })();
        // Attempt deletion even if the redacted snapshot cannot be written.
        let deleted = self
            .options
            .secrets
            .delete(&keys::pending_pairing(device_id))
            .map_err(CoreError::from);
        retained.and(deleted)
    }

    pub(super) fn load_pending_pairing(
        &self,
        device_id: &str,
    ) -> CoreResult<Option<PendingPairing>> {
        let Some(bytes) = self
            .options
            .secrets
            .load(&keys::pending_pairing(device_id))?
        else {
            return Ok(None);
        };
        let pending: PendingPairing = serde_json::from_slice(&bytes)
            .map_err(|_| CoreError::Security("invalid pending pairing".into()))?;
        self.validate_transport_profile(&pending.config)?;
        if pending.config.device_id != device_id
            || pending.finish.device_id != device_id
            || pending.finish.phase != PairingPhase::Finish as i32
            || !pending.finish.confirmed
            || pending.finish.device_token.is_empty()
            || pending.device_public_key.len() != whalerein_crypto::HYBRID_PUBLIC_KEY_LEN
        {
            return Err(CoreError::Security(
                "invalid pending pairing binding".into(),
            ));
        }
        Ok(Some(pending))
    }

    pub(super) fn save_pending_pairing(
        &self,
        pending: &PendingPairing,
        expected_marker: Option<&str>,
    ) -> CoreResult<()> {
        // The pending record is the recovery journal for an already committed
        // FINISH. Never retain a profile that `load_pending_pairing` would
        // reject, or a malformed invitation would make recovery unreachable
        // after the Host commit.
        self.validate_transport_profile(&pending.config)?;
        let guard =
            crate::security::device::ProfileLock::acquire_admission_waiting(&self.options.data_dir)
                .map_err(pairing_admission_error)?;
        let marker = super::revoked_commands::marker_in(guard.directory())?;
        if marker.as_deref() != expected_marker
            || super::revoked_commands::pairing_epoch_in(guard.directory())?
                != pending.admission_epoch
        {
            return Err(CoreError::Revoked);
        }
        if let Some(value) = marker.as_deref() {
            // A service denial retains trust and does not authorize cleanup;
            // the user's explicit new pairing may proceed and clears the
            // observation marker only after the new profile commits.
            let service_denial = value.starts_with("pending:observe:");
            if !service_denial
                && (!matches!(
                    super::revoked_commands::confirmed_phase(value),
                    Some("saved" | "lost")
                ) || self.config_store().load()?.is_some())
            {
                return Err(CoreError::Revoked);
            }
        }
        let bytes = serde_json::to_vec(pending)
            .map_err(|_| CoreError::Internal("could not encode pending pairing".into()))?;
        // A confirmed fingerprint for this Host supersedes resolved forensic
        // records from earlier pairing attempts; keep unresolved ones.
        self.prune_resolved_pairing_history_for_host(
            &pending.config.device_id,
            &pending.config.host_id,
        );
        self.options
            .secrets
            .save(&keys::pending_pairing(&pending.config.device_id), &bytes)?;
        Ok(())
    }

    pub fn pending_standalone_pairing(&self) -> CoreResult<Option<(String, String)>> {
        if !self.options.data_dir.is_dir() {
            return Ok(None);
        }
        let Some(device_id) = crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )?
        else {
            return Ok(None);
        };
        Ok(self
            .load_pending_pairing(&device_id)?
            .map(|pending| (pending.finish.claim_id, pending.config.host_id)))
    }

    pub fn has_standalone_pairing_operation(&self, operation_id: &str) -> CoreResult<bool> {
        if !super::cloud_pairing::valid_operation_id(operation_id)
            || self
                .instance
                .as_ref()
                .is_some_and(|instance| instance.cloud.is_some())
        {
            return Ok(false);
        }
        let pending = self
            .pending_standalone_pairing()?
            .is_some_and(|(id, _)| id == operation_id);
        Ok(pending
            || self
                .options
                .secrets
                .load(&standalone_receipt(operation_id))?
                .is_some())
    }

    /// Recover the exact retained invitation operation without reusing the invitation.
    pub async fn recover_standalone_pairing(
        &self,
        operation_id: &str,
    ) -> CoreResult<PairingOutcome> {
        if !self.has_standalone_pairing_operation(operation_id)? {
            return Err(CoreError::NotFound("Standalone pairing operation".into()));
        }
        let guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        if let Some(bytes) = self
            .options
            .secrets
            .load(&standalone_receipt(operation_id))?
        {
            let receipt: PairingOutcome = serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::Security("invalid Standalone pairing receipt".into()))?;
            let config = self.require_config()?;
            if config.device_id != receipt.device_id
                || !crate::api::config::same_access_origin(&config.access_url, &receipt.access_url)
                || receipt.operation_id.as_deref() != Some(operation_id)
                || !self.inspect_regional_hosts().await?.iter().any(|host| {
                    host.host_id == receipt.host_id
                        && crate::pairing::fingerprints_match(
                            &host.fingerprint,
                            &receipt.fingerprint,
                        )
                })
            {
                return Err(CoreError::Revoked);
            }
            if self
                .pending_standalone_pairing()?
                .is_some_and(|(id, _)| id == operation_id)
            {
                self.complete_standalone_pairing(&receipt)?;
            }
            return Ok(receipt);
        }
        let identity = self.device_identity_locked(&guard)?;
        let pending = self
            .load_pending_pairing(&identity.device_id)?
            .filter(|pending| pending.finish.claim_id == operation_id)
            .ok_or_else(|| CoreError::NotFound("Standalone pairing operation".into()))?;
        self.resume_pending_pairing(pending, &identity).await
    }

    pub(super) fn complete_standalone_pairing(&self, outcome: &PairingOutcome) -> CoreResult<()> {
        if self.instance.is_some() {
            let id = outcome
                .operation_id
                .as_deref()
                .ok_or_else(|| CoreError::Internal("pairing operation ID is unavailable".into()))?;
            let bytes = serde_json::to_vec(outcome)
                .map_err(|_| CoreError::Internal("could not encode pairing receipt".into()))?;
            self.options.secrets.save(&standalone_receipt(id), &bytes)?;
            self.set_default_host(&outcome.host_id)?;
            self.options
                .secrets
                .delete(&keys::pending_pairing(&outcome.device_id))?;
        }
        Ok(())
    }

    /// Resume a previously confirmed pairing after a lost response or restart.
    /// This reuses the original credential and FINISH, never a new device grant.
    #[cfg(test)]
    pub async fn resume_pairing(&self) -> CoreResult<PairingOutcome> {
        let guard = self.identity_lock()?;
        let identity = self.device_identity_locked(&guard)?;
        let Some(pending) = self.load_pending_pairing(&identity.device_id)? else {
            return Err(if self.is_paired() {
                CoreError::Conflict(
                    "this device is already paired; use `whalerein pair <invitation>` to add a Host, or `whalerein revoke` before pairing again".into(),
                )
            } else {
                CoreError::NotFound(
                    "no pending pairing; start a new pairing with `whalerein pair <invitation>`"
                        .into(),
                )
            });
        };
        self.resume_pending_pairing(pending, &identity).await
    }

    pub(super) async fn resume_pending_pairing(
        &self,
        pending: PendingPairing,
        identity: &crate::security::device::DeviceIdentity,
    ) -> CoreResult<PairingOutcome> {
        if pending.device_public_key != identity.key.public_key() {
            return Err(CoreError::Security(
                "pending pairing belongs to another key".into(),
            ));
        }
        if let Some(current) = self.config.read().expect("config lock").as_ref() {
            if current != &pending.config
                && (current.device_id != pending.config.device_id
                    || !crate::api::config::same_access_origin(
                        &current.access_url,
                        &pending.config.access_url,
                    ))
            {
                return Err(CoreError::Conflict(
                    "pending pairing differs from current configuration".into(),
                ));
            }
        }
        if let Some(current) = self.current_config() {
            let existing = if current.host_id == pending.config.host_id {
                current.host_fingerprint.as_ref()
            } else {
                current.host_fingerprints.get(&pending.config.host_id)
            };
            if let Some(existing) = existing {
                if pending
                    .config
                    .host_fingerprint
                    .as_deref()
                    .is_none_or(|pin| !crate::pairing::fingerprints_match(pin, existing))
                {
                    return Err(CoreError::Security(
                        "pending Host fingerprint changed".into(),
                    ));
                }
            }
        }
        let (_, access_http, provider_http) = self.http_clients()?;
        let access = AccessClient::with_clients(
            Url::parse(&pending.config.access_url)
                .map_err(|_| CoreError::Config("invalid pending endpoint".into()))?,
            None,
            access_http,
            provider_http,
            self.diagnostics.clone(),
        )?;
        let reply = match self.await_standalone_approval(&access, &pending).await {
            Ok(reply) => reply,
            Err(error) => {
                self.settle_pairing_terminal(&pending, &error)?;
                return Err(error);
            }
        };
        if reply.claim_id != pending.finish.claim_id
            || reply.host_id != pending.config.host_id
            || reply.device_id != identity.device_id
            || reply.device_token != pending.finish.device_token
            || reply.protocol_version != whalerein_proto::PROTOCOL_VERSION
            || !crate::pairing::matches_device_key(&reply, &pending.device_public_key)
        {
            return Err(CoreError::Security(
                "pairing recovery response mismatch".into(),
            ));
        }
        if reply.grant_id.is_empty() || !crate::pairing::is_valid_host_grant_id(&reply.grant_id) {
            return Err(crate::pairing::PairingError::InvalidGrantId.into());
        }
        self.record_pairing_confirmation_if_observed(&pending)?;
        // An exact retry returns the same Host-owned grant identity.
        let mut persisted = pending.config;
        let host_id = persisted.host_id.clone();
        persisted.set_host_grant_id(&host_id, &reply.grant_id);
        let outcome = PairingOutcome {
            operation_id: Some(pending.finish.claim_id.clone()),
            host_id: host_id.clone(),
            device_id: identity.device_id.clone(),
            fingerprint: persisted
                .host_fingerprint
                .clone()
                .ok_or_else(|| CoreError::Security("pending Host pin missing".into()))?,
            access_url: persisted.access_url.clone(),
            host_grant_id: persisted.host_grant_id_for(&host_id).map(str::to_owned),
        };
        self.finish_pairing_config(
            persisted,
            &pending.finish.device_token,
            pending.admission_marker.as_deref(),
            pending.admission_epoch.as_deref(),
        )?;
        self.complete_standalone_pairing(&outcome)?;
        Ok(outcome)
    }

    pub(super) fn finish_pairing_config(
        &self,
        persisted: PersistedConfig,
        token: &str,
        expected_marker: Option<&str>,
        expected_epoch: Option<&str>,
    ) -> CoreResult<()> {
        // Validate before any admission, credential or fence side effect. An
        // invalid profile must not clear a revocation fence or store a token.
        self.validate_transport_profile(&persisted)?;
        let _admission =
            crate::security::device::ProfileLock::acquire_admission_waiting(&self.options.data_dir)
                .map_err(pairing_admission_error)?;
        let marker = revoked_commands::marker_in(_admission.directory())?;
        let epoch = revoked_commands::pairing_epoch_in(_admission.directory())?;
        // The confirmed revocation fence is removed before publishing the new
        // profile so no other process can observe a live profile next to a
        // confirmed revocation marker. If that publish then fails, the
        // retained pending FINISH still names the removed fence; accept it
        // only while the durable epoch proves no later revocation occurred.
        let marker_matches = marker.as_deref() == expected_marker
            || (marker.is_none()
                && expected_marker
                    .and_then(revoked_commands::confirmed_phase)
                    .is_some()
                && expected_epoch.is_some()
                && epoch.as_deref() == expected_epoch);
        if !marker_matches || epoch.as_deref() != expected_epoch {
            return Err(CoreError::Revoked);
        }
        let original_device_id = persisted.device_id.clone();
        let device_id = &original_device_id;
        let mut pending_observation = None;
        if let Some(state) = marker {
            if super::revoked_commands::confirmed_phase(&state) == Some("conflict") {
                return Err(CoreError::Unavailable(
                    "revocation cleanup requires manual inspection before pairing".into(),
                ));
            }
            if state.starts_with("confirmed") {
                if self.config_store().load()?.is_some() {
                    return Err(CoreError::Unavailable(
                        "authorization verification or cleanup must finish before pairing".into(),
                    ));
                }
                // Finish any interrupted old cleanup before beginning a new grant.
                self.clear_local_pairing_credentials(device_id, _admission.directory(), None)?;
                if super::revoked_commands::confirmed_phase(&state) != Some("saved") {
                    let warning = self.options.data_dir.join("revocation-retention-warning");
                    let mut options = std::fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    match options.open(warning) {
                        Ok(file) => file.sync_all().map_err(|_| {
                            CoreError::Internal("retention warning could not be saved".into())
                        })?,
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => {
                            return Err(CoreError::Internal(
                                "retention warning could not be saved".into(),
                            ));
                        }
                    }
                }
                super::revoked_commands::remove_marker_in(_admission.directory())?;
            } else if state.starts_with("pending:observe:") {
                // A service denial retains local trust and authorizes no
                // cleanup. The user's explicit new pairing supersedes the
                // observation, which is cleared only after the new profile
                // and credentials commit below.
                pending_observation = Some(state);
            } else {
                return Err(CoreError::Unavailable(
                    "authorization verification or cleanup must finish before pairing".into(),
                ));
            }
        }
        let persisted = if let Some(mut current) = self.config_store().load()? {
            if current == persisted {
                current
            } else {
                if current.device_id != persisted.device_id
                    || !crate::api::config::same_access_origin(
                        &current.access_url,
                        &persisted.access_url,
                    )
                {
                    return Err(CoreError::Conflict(
                        "pairing profile changed during admission".into(),
                    ));
                }
                let pin = persisted
                    .host_fingerprint
                    .clone()
                    .ok_or_else(|| CoreError::Security("pending Host pin missing".into()))?;
                if current.host_id == persisted.host_id {
                    if current
                        .host_fingerprint
                        .as_ref()
                        .is_some_and(|existing| !crate::pairing::fingerprints_match(existing, &pin))
                    {
                        return Err(CoreError::Security("Host fingerprint changed".into()));
                    }
                    current.host_fingerprint = Some(pin);
                } else {
                    if current
                        .host_fingerprints
                        .get(&persisted.host_id)
                        .is_some_and(|existing| !crate::pairing::fingerprints_match(existing, &pin))
                    {
                        return Err(CoreError::Security("Host fingerprint changed".into()));
                    }
                    current
                        .host_fingerprints
                        .insert(persisted.host_id.clone(), pin);
                }
                // The Host-assigned grant identity is committed in the same
                // atomic profile write as the pin. An empty answer from a
                // legacy Host never clears a previously confirmed grant.
                if let Some(grant) = persisted.host_grant_id.as_deref() {
                    current.set_host_grant_id(&persisted.host_id, grant);
                }
                current
            }
        } else {
            persisted
        };
        self.validate_transport_profile(&persisted)?;
        // Capture the exact pre-attempt credentials after any superseded
        // revocation material was cleared. They are restored only if the
        // profile write fails before the replacement can be observed.
        let previous_token = self.options.secrets.load(&keys::device_token(device_id))?;
        let previous_cache_key = self.options.secrets.load(&keys::cache_key(device_id))?;
        // Publish the cache key and transport credential before the profile:
        // once another process can read the new profile, it must be able to
        // load both. A failure while writing them has not published anything.
        let credentials = (|| -> CoreResult<()> {
            load_or_create_cache_key(&self.options.secrets, device_id)?;
            crate::security::store_device_token(&self.options.secrets, device_id, token)?;
            Ok(())
        })();
        if let Err(error) = credentials {
            self.restore_pairing_secrets_after_failed_commit(
                device_id,
                &previous_token,
                &previous_cache_key,
            )?;
            return Err(error);
        }
        if let Err(error) = self.config_store().save(&persisted) {
            // `write_atomically` can report an error after the replacement was
            // renamed into place (for example a failed directory sync). Only
            // roll credentials back when the store is proven not to contain
            // the replacement; if it is installed or unreadable, keep the
            // credentials consistent with a possibly paired profile and leave
            // the retained FINISH for an idempotent retry.
            if !self.pairing_config_installed_or_unknown(&persisted) {
                self.restore_pairing_secrets_after_failed_commit(
                    device_id,
                    &previous_token,
                    &previous_cache_key,
                )?;
            }
            return Err(error);
        }
        // The new profile and credentials are durable; the superseded service
        // observation no longer describes this enrollment.
        if let Some(marker) = pending_observation.as_deref() {
            super::revoked_commands::clear_owned_pending_in(_admission.directory(), marker)?;
        }
        #[cfg(feature = "protocol-testing")]
        if let Some(path) = std::env::var_os("WHALEREIN_TEST_PAIR_COMMITTED_BARRIER") {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"paused")
                .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            while path.exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        *self.config.write().expect("config lock") = Some(persisted.clone());
        self.runtime.accept_pairing();
        let _ = self
            .runtime
            .set_state(&persisted.host_id, ConnectionState::Disconnected);
        // Configured instances retain the exact FINISH until the caller
        // commits the receipt and default selection.
        if self.instance.is_none() {
            let _ = self
                .options
                .secrets
                .delete(&keys::pending_pairing(device_id));
        }
        self.diagnostics
            .record_stage("core", "pairing", "succeeded", "none");
        Ok(())
    }

    /// Restore the credentials that existed before a failed profile commit.
    ///
    /// A previously paired profile keeps its old transport credential; a fresh
    /// profile removes the attempt's token and generated cache key.
    fn restore_pairing_secrets_after_failed_commit(
        &self,
        device_id: &str,
        previous_token: &Option<Vec<u8>>,
        previous_cache_key: &Option<Vec<u8>>,
    ) -> CoreResult<()> {
        let mut failed = false;
        for (key, previous) in [
            (keys::device_token(device_id), previous_token),
            (keys::cache_key(device_id), previous_cache_key),
        ] {
            let result = match previous {
                Some(bytes) => self.options.secrets.save(&key, bytes),
                None => self.options.secrets.delete(&key),
            };
            failed |= result.is_err();
        }
        if failed {
            return Err(CoreError::Internal(
                "pairing credentials could not be restored after a failed commit".into(),
            ));
        }
        Ok(())
    }

    /// Whether a failed configuration write may already have installed the
    /// replacement. An unreadable store is treated as indeterminate so the
    /// credentials are not rolled back from a possibly paired profile.
    fn pairing_config_installed_or_unknown(&self, expected: &PersistedConfig) -> bool {
        match self.config_store().load() {
            Ok(Some(current)) => {
                let mut expected = expected.clone();
                expected.schema = current.schema.clone();
                current == expected
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }
}

fn standalone_receipt(operation_id: &str) -> String {
    format!("standalone-pairing-receipt:{operation_id}")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod multi_host_tests;
