//! Explicit Cloud pairing with a recoverable operation and authenticated peer.

use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use whalerein_proto::{validate_id, ErrorCode, ExternalAuthorization, IdKind, PairingClaimRequest};

use super::*;
use crate::{
    access::{http::CloudPairingState, AccessError, AccessErrorKind},
    account::native::AccountClient,
    pairing::{PairingReplay, PairingUri},
    security::device::DeviceIdentity,
};

const HOST_PAIRING_INDEX: &str = "cloud-pending-pairings.json";

#[derive(Clone, Serialize, Deserialize)]
struct CloudPairing {
    id: String,
    host: String,
    #[serde(default)]
    session_id: Option<String>,
    device: String,
    device_public_key: Vec<u8>,
    ephemeral_seed: [u8; 32],
    device_nonce: String,
    device_token: String,
    marker: Option<String>,
    epoch: Option<String>,
    route: Option<PairingRoute>,
    finish: Option<PairingClaimRequest>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PairingRoute {
    access: Url,
    prologue_hash: String,
    host_fingerprint: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizePairing<'a> {
    operation_id: &'a str,
    device_id: &'a str,
    device_identity_key: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    device_name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    platform: &'a str,
}

fn default_client_platform() -> &'static str {
    if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "cli"
    }
}

fn default_client_device_name() -> String {
    if cfg!(target_os = "ios") {
        return "iPhone".to_owned();
    }
    if cfg!(target_os = "android") {
        return "Android".to_owned();
    }
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "CLI".to_owned()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizedPairing {
    operation_id: String,
    authorization: ExternalAuthorization,
    route: AuthorizedRoute,
    host_identity_key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizedRoute {
    region: String,
    access_origin: Url,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudRevocationState {
    RevocationPending,
    Revoked,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct CloudRevocationOutcome {
    pub operation_id: String,
    pub state: CloudRevocationState,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudClientDevice {
    pub client_id: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub last_seen_at: String,
    #[serde(default)]
    pub is_current: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudClientDirectory {
    #[serde(default)]
    pub clients: Vec<CloudClientDevice>,
    #[serde(default)]
    pub limit: u32,
    #[serde(default)]
    pub active_count: u32,
}

impl Core {
    fn read_cloud_pairing_index(&self) -> CoreResult<Option<BTreeMap<String, String>>> {
        match std::fs::read(self.data_dir().join(HOST_PAIRING_INDEX)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| CoreError::Security("Cloud pairing index is invalid".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(CoreError::Config(
                "Cloud pairing index is unavailable".into(),
            )),
        }
    }

    fn write_cloud_pairing_index(&self, index: &BTreeMap<String, String>) -> CoreResult<()> {
        let bytes = serde_json::to_vec(index)
            .map_err(|_| CoreError::Internal("could not encode Cloud pairing index".into()))?;
        crate::configuration::writer::write_atomically(
            &self.data_dir().join(HOST_PAIRING_INDEX),
            &bytes,
        )?;
        Ok(())
    }

    fn ensure_cloud_pairing_index(&self) -> CoreResult<BTreeMap<String, String>> {
        if let Some(index) = self.read_cloud_pairing_index()? {
            return Ok(index);
        }
        let index = BTreeMap::new();
        self.write_cloud_pairing_index(&index)?;
        Ok(index)
    }

    fn load_pending_cloud_pairing(&self, host: &str) -> CoreResult<Option<CloudPairing>> {
        let Some(index) = self.read_cloud_pairing_index()? else {
            return Ok(None);
        };
        let Some(id) = index.get(host) else {
            return Ok(None);
        };
        let pending = self
            .load_cloud_pairing::<CloudPairing>(&pending_pairing_secret(id))?
            .filter(|pending| pending.id == *id && pending.host == host)
            .ok_or_else(|| {
                CoreError::Security("Indexed Cloud pairing material is unavailable".into())
            })?;
        Ok(Some(pending))
    }

    fn save_pending_cloud_pairing(&self, operation: &CloudPairing) -> CoreResult<()> {
        let mut index = self.ensure_cloud_pairing_index()?;
        if index.contains_key(&operation.host) {
            return Err(CoreError::Conflict(
                "a connection attempt already exists for this Host".into(),
            ));
        }
        self.save_cloud_pairing(&pending_pairing_secret(&operation.id), operation)?;
        index.insert(operation.host.clone(), operation.id.clone());
        self.write_cloud_pairing_index(&index)
    }

    fn update_pending_cloud_pairing(&self, operation: &CloudPairing) -> CoreResult<()> {
        let _guard = self.identity_lock()?;
        let index = self.ensure_cloud_pairing_index()?;
        if index.get(&operation.host) != Some(&operation.id) {
            return Err(CoreError::PairingFenced);
        }
        self.save_cloud_pairing(&pending_pairing_secret(&operation.id), operation)
    }

    fn cloud_pairing_lock(&self, host: &str) -> CoreResult<crate::security::device::ProfileLock> {
        crate::security::device::ProfileLock::acquire_cloud_pairing(self.data_dir(), host)
            .map_err(pairing_recovery::pairing_admission_error)
    }

    fn clear_pending_cloud_pairing(&self, host: &str) -> CoreResult<()> {
        let mut index = self.ensure_cloud_pairing_index()?;
        if let Some(id) = index.remove(host) {
            self.write_cloud_pairing_index(&index)?;
            self.options.secrets.delete(&pending_pairing_secret(&id))?;
        }
        Ok(())
    }

    /// Retire exactly the pending operation the caller observed, never a newer
    /// attempt that replaced it for the same Host.
    fn clear_pending_cloud_pairing_if_current(&self, operation: &CloudPairing) -> CoreResult<()> {
        let _identity = self.identity_lock()?;
        let mut index = self.ensure_cloud_pairing_index()?;
        if index
            .get(&operation.host)
            .is_some_and(|id| id == &operation.id)
        {
            index.remove(&operation.host);
            self.write_cloud_pairing_index(&index)?;
        }
        self.options
            .secrets
            .delete(&pending_pairing_secret(&operation.id))?;
        Ok(())
    }

    /// Retire a saved operation that never reached an authorized route after a
    /// terminal Cloud refusal or authentication loss. Route-saved operations
    /// still recover through reconciliation after a later sign-in.
    fn retire_unrouted_pairing_on_failure(
        &self,
        operation: &CloudPairing,
        error: &CoreError,
    ) -> CoreResult<()> {
        if operation.route.is_some() || !pairing_failure_retires_unrouted(error) {
            return Ok(());
        }
        self.clear_pending_cloud_pairing_if_current(operation)
    }

    pub fn pending_cloud_pairing(&self) -> CoreResult<Option<(String, String)>> {
        Ok(self.pending_cloud_pairings()?.into_iter().next())
    }

    pub fn pending_cloud_pairings(&self) -> CoreResult<Vec<(String, String)>> {
        Ok(self
            .read_cloud_pairing_index()?
            .unwrap_or_default()
            .into_iter()
            .map(|(host, id)| (id, host))
            .collect())
    }

    pub fn has_cloud_pairing_operation(&self, operation_id: &str) -> CoreResult<bool> {
        if !valid_operation_id(operation_id)
            || self
                .instance
                .as_ref()
                .is_none_or(|instance| instance.cloud.is_none())
        {
            return Ok(false);
        }
        let pending = self
            .pending_cloud_pairings()?
            .iter()
            .any(|(id, _)| id == operation_id);
        Ok(pending
            || self
                .options
                .secrets
                .load(&pairing_receipt(operation_id))?
                .is_some())
    }

    fn cloud_pairing_identity_locked(
        &self,
        guard: &crate::security::device::ProfileLock,
        operation: &CloudPairing,
    ) -> CoreResult<Arc<DeviceIdentity>> {
        let identity = self.device_identity_locked(guard)?;
        if identity.device_id == operation.device || self.current_config().is_some() {
            return Ok(identity);
        }
        let region = AccountClient::local_regional_session(&self.options.secrets, None)?;
        if operation.session_id.as_ref().is_none_or(String::is_empty)
            || region.is_some_and(|region| region.device_id != operation.device)
        {
            return Ok(identity);
        }
        let admission =
            crate::security::device::ProfileLock::acquire_admission_waiting(self.data_dir())
                .map_err(pairing_recovery::pairing_admission_error)?;
        if revoked_commands::marker_in(admission.directory())? != operation.marker
            || revoked_commands::pairing_epoch_in(admission.directory())? != operation.epoch
        {
            return Err(CoreError::PairingFenced);
        }
        // An app-container move can change the path-keyed profile slot even
        // across sign-in. The instance binds the account, the retained
        // operation pins the device key, and a bound session cannot change devices.
        let restored = Arc::new(crate::security::device::restore_pairing_identity(
            &self.options.secrets,
            self.data_dir(),
            &operation.device,
            &operation.device_public_key,
        )?);
        *self.identity.lock().expect("identity mutex") = Some(restored.clone());
        Ok(restored)
    }

    /// Connect an explicitly selected Cloud Host using the verified account.
    pub async fn connect_cloud(&self, host_id: &str) -> CoreResult<PairingOutcome> {
        if host_id.is_empty() {
            return Err(CoreError::InvalidInput("Host identity missing".into()));
        }
        if validate_id(IdKind::Host, host_id).is_err() {
            return Err(CoreError::InvalidInput(
                "Host identity is not routable".into(),
            ));
        }
        if let Err(error) = self.require_cloud_account() {
            if let Some(operation) = self.load_pending_cloud_pairing(host_id)? {
                self.retire_unrouted_pairing_on_failure(&operation, &error)?;
            }
            return Err(error);
        }
        self.ensure_instance_state()?;
        let _host = self.cloud_pairing_lock(host_id)?;
        // Pairing authorizes the Host's current regional target. Follow the
        // account directory route before pending recovery, grant reuse or a
        // fresh pairing so a migrated Host (or a Host on another regional
        // authority) is not rejected against a stale persisted Access URL.
        // The app backend and the CLI both call this path, so the route is
        // resolved once here.
        let _ = self.refresh_cloud_host_route(host_id).await;
        let (identity, existing) = {
            let guard = self.identity_lock()?;
            self.refresh_regional_state()?;
            let existing = self.load_pending_cloud_pairing(host_id)?;
            let identity = match existing.as_ref() {
                Some(operation) => self.cloud_pairing_identity_locked(&guard, operation)?,
                None => self.device_identity_locked(&guard)?,
            };
            (identity, existing)
        };
        if let Some(operation) = existing {
            let client = self.account_client(false).await?;
            let result = self.run_cloud_pairing(&client, &identity, operation).await;
            if !matches!(result, Err(CoreError::PairingFenced))
                || self.load_pending_cloud_pairing(host_id)?.is_some()
            {
                return result;
            }
        }

        if let Some(outcome) = self.reuse_cloud_grant(host_id).await? {
            self.set_default_host(host_id)?;
            return Ok(outcome);
        }

        let guard = self.identity_lock()?;
        if self.device_identity_locked(&guard)?.device_id != identity.device_id {
            return Err(CoreError::PairingFenced);
        }
        let admission =
            crate::security::device::ProfileLock::acquire_admission_waiting(self.data_dir())
                .map_err(pairing_recovery::pairing_admission_error)?;
        let marker = revoked_commands::marker_in(admission.directory())?;
        let epoch = revoked_commands::ensure_pairing_epoch_in(admission.directory())?;
        drop(admission);
        if let Some(state) = marker.as_deref() {
            if !matches!(
                revoked_commands::confirmed_phase(state),
                Some("saved" | "lost")
            ) || self.config_store().load()?.is_some()
            {
                return Err(CoreError::Revoked);
            }
        }
        let mut existing_token = load_device_token(&self.options.secrets, &identity.device_id)?;
        if existing_token.is_none() {
            for (_, host) in self.pending_cloud_pairings()? {
                if let Some(pending) = self
                    .load_pending_cloud_pairing(&host)?
                    .filter(|pending| pending.device == identity.device_id)
                {
                    existing_token = Some(pending.device_token);
                    break;
                }
            }
        }
        let operation = CloudPairing {
            id: Self::new_command_id(),
            host: host_id.to_owned(),
            session_id: self.cloud_session_id()?,
            device: identity.device_id.clone(),
            device_public_key: identity.key.public_key().to_vec(),
            ephemeral_seed: crate::util::random_bytes(32)
                .try_into()
                .expect("32 random bytes"),
            device_nonce: crate::util::random_id(16),
            device_token: existing_token
                .unwrap_or_else(|| URL_SAFE_NO_PAD.encode(crate::util::random_bytes(32))),
            marker,
            epoch,
            route: None,
            finish: None,
        };
        self.save_pending_cloud_pairing(&operation)?;
        drop(guard);
        let client = self.account_client(false).await?;
        self.run_cloud_pairing(&client, &identity, operation).await
    }

    /// Resume only the original authorized operation.
    pub async fn recover_cloud_pairing(&self, operation_id: &str) -> CoreResult<PairingOutcome> {
        if !valid_operation_id(operation_id) {
            return Err(CoreError::InvalidInput(
                "invalid pairing operation identity".into(),
            ));
        }
        if !self.has_cloud_pairing_operation(operation_id)? {
            return Err(CoreError::NotFound("pairing operation".into()));
        }
        self.require_cloud_account()?;
        let host =
            match self.load_cloud_pairing::<PairingOutcome>(&pairing_receipt(operation_id))? {
                Some(receipt) => receipt.host_id,
                None => self
                    .pending_cloud_pairings()?
                    .into_iter()
                    .find_map(|(id, host)| (id == operation_id).then_some(host))
                    .ok_or_else(|| CoreError::NotFound("pairing operation".into()))?,
            };
        let _host = self.cloud_pairing_lock(&host)?;
        if let Some(outcome) =
            self.load_cloud_pairing::<PairingOutcome>(&pairing_receipt(operation_id))?
        {
            self.refresh_regional_state()?;
            self.verify_cloud_receipt(&outcome).await?;
            let _identity = self.identity_lock()?;
            if self
                .load_pending_cloud_pairing(&host)?
                .is_some_and(|operation| operation.id == operation_id)
            {
                self.finish_cloud_receipt(&outcome)?;
            }
            return Ok(outcome);
        }
        let (operation, identity) = {
            let guard = self.identity_lock()?;
            self.refresh_regional_state()?;
            let operation = self
                .load_pending_cloud_pairing(&host)?
                .filter(|operation| operation.id == operation_id)
                .ok_or_else(|| CoreError::NotFound("pairing operation".into()))?;
            let identity = self.cloud_pairing_identity_locked(&guard, &operation)?;
            (operation, identity)
        };
        let client = self.account_client(false).await?;
        self.run_cloud_pairing(&client, &identity, operation).await
    }

    /// Submit or recover the original Cloud revocation intent for this Host and Device.
    pub async fn revoke_cloud(&self, host_id: &str) -> CoreResult<CloudRevocationOutcome> {
        if validate_id(IdKind::Host, host_id).is_err() {
            return Err(CoreError::InvalidInput(
                "Host identity is not routable".into(),
            ));
        }
        self.require_cloud_account()?;
        let _guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        self.ensure_authorized_host(host_id)?;
        let config = self.require_config()?;
        let client = self.account_client(false).await?;
        let key = self.cloud_revoke_key(&config.device_id, host_id);
        let stored: Option<String> = self.load_cloud_pairing(&key)?;
        let mut operation_id: String = match stored.clone() {
            Some(id) => id,
            None => {
                let id = Self::new_command_id();
                self.save_cloud_pairing(&key, &id)?;
                id
            }
        };
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Revoke<'a> {
            operation_id: &'a str,
        }
        let mut outcome: Option<CloudRevocationOutcome> = None;
        for attempt in 0..2 {
            let request = client
                .post_scoped(
                    &["hosts", host_id, "devices", &config.device_id, "revoke"],
                    &Revoke {
                        operation_id: &operation_id,
                    },
                )
                .await;
            match request {
                Ok(reply) => {
                    outcome = Some(reply);
                    break;
                }
                // A persisted operation id can become unusable without a local
                // key change (for example another profile sharing this client
                // rotated the installation). Cloud refuses a superseded or
                // rebound id with `409 intent_conflict`; retire that stale
                // record and its local state, then open exactly one fresh
                // operation. A fresh id is never superseded, and a genuine
                // refusal still surfaces on the retry.
                Err(CoreError::Conflict(_)) if stored.is_some() && attempt == 0 => {
                    self.options.secrets.delete(&key)?;
                    self.options.secrets.delete(&format!("{key}:state"))?;
                    operation_id = Self::new_command_id();
                    self.save_cloud_pairing(&key, &operation_id)?;
                }
                Err(error) => return Err(error),
            }
        }
        let Some(outcome) = outcome else {
            return Err(CoreError::Internal(
                "Cloud revocation intent did not settle".into(),
            ));
        };
        if outcome.operation_id.is_empty() {
            return Err(CoreError::Security(
                "Cloud revocation operation identity is missing".into(),
            ));
        }
        if outcome.operation_id != operation_id {
            // Host/Device revocation is target-idempotent in Cloud: an accepted
            // revocation row keeps the operation id recorded first, which may
            // belong to another profile or to an operator. The response is
            // bound to the authenticated Host/Device path; adopt that durable
            // identity so this profile's retries send the same key instead of
            // treating the already-committed revocation as a scope violation.
            self.save_cloud_pairing(&key, &outcome.operation_id)?;
        }
        // Access is the enforcement authority. Completion does not discard
        // unrelated Host pins or the local Device and operation history.
        if outcome.state == CloudRevocationState::Revoked {
            let _ = self
                .runtime
                .set_state(host_id, ConnectionState::Disconnected);
        }
        self.save_cloud_pairing(&format!("{key}:state"), &outcome.state)?;
        // A removed Host can no longer own the device's focused Live Activity.
        self.clear_push_live_activity_for_host(host_id).await;
        Ok(outcome)
    }

    /// Storage key for one profile's per-Host Cloud revocation intent.
    ///
    /// Cloud treats key rotation as an installation generation boundary: it
    /// records every accepted per-Host revoke id, registers the ids of the
    /// revoked rows it clears, and marks all of them superseded, so a
    /// pre-rotation id is refused with `409 intent_conflict` instead of
    /// removing the rotated (and re-paired) Host. Binding the stored operation
    /// id and its local state to the current installation key keeps a true
    /// retry on the same id while rotation starts a fresh operation.
    fn cloud_revoke_key(&self, device_id: &str, host_id: &str) -> String {
        let generation = crate::security::load_device_identity(&self.options.secrets, device_id)
            .ok()
            .flatten()
            .map(|identity| crate::util::sha256_hex(identity.public_key()))
            .unwrap_or_default();
        let scope = format!("{device_id}\n{generation}\n{host_id}");
        format!("cloud-revoke:{}", crate::util::sha256_hex(scope.as_bytes()))
    }

    /// List registered client devices in the signed-in Cloud workspace.
    pub async fn cloud_devices(&self) -> CoreResult<CloudClientDirectory> {
        self.require_cloud_account()?;
        let client = self.account_client(false).await?;
        let mut directory: CloudClientDirectory = client.get_scoped(&["clients"]).await?;
        let current_device_id = self.current_local_device_id();
        for device in &mut directory.clients {
            device.is_current = current_device_id.as_deref() == Some(device.client_id.as_str());
        }
        Ok(directory)
    }

    /// Revoke one client device in the signed-in Cloud workspace to free its quota slot.
    pub async fn revoke_cloud_device(&self, client_id: &str) -> CoreResult<CloudRevocationOutcome> {
        if validate_id(IdKind::Device, client_id).is_err() {
            return Err(CoreError::InvalidInput(
                "Device identity is not routable".into(),
            ));
        }
        self.require_cloud_account()?;
        let client = self.account_client(false).await?;
        self.revoke_cloud_device_with(&client, client_id).await
    }

    pub(super) async fn revoke_cloud_device_with(
        &self,
        client: &AccountClient,
        client_id: &str,
    ) -> CoreResult<CloudRevocationOutcome> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Revoke<'a> {
            operation_id: &'a str,
        }
        let operation_id = Self::new_command_id();
        let outcome: CloudRevocationOutcome = client
            .post_scoped(
                &["clients", client_id, "revoke"],
                &Revoke {
                    operation_id: &operation_id,
                },
            )
            .await?;
        if self.current_local_device_id().as_deref() == Some(client_id) {
            // Cloud ends every App session linked to a revoked installation;
            // retire the local account session before forgetting the local
            // device identity so no stale signed-in state survives.
            let _ = client.end_session_after_installation_revocation().await;
            self.clear_push_state_local();
            let _ = self.forget_local_device();
        }
        Ok(outcome)
    }

    /// Request removal of a computer from the signed-in Cloud workspace.
    ///
    /// Cloud accepts the durable intent with `202 removing` before Access
    /// confirms enforcement, and hides the Host from the native directory
    /// while the row is removing. Any accepted state therefore retires the
    /// local Host pairing too: the Host is no longer usable and keeping its
    /// pin, pending pairing or default/last-session pointer would leave a
    /// stale local Host after the directory no longer lists it.
    pub async fn remove_cloud_host(&self, host_id: &str) -> CoreResult<String> {
        if validate_id(IdKind::Host, host_id).is_err() {
            return Err(CoreError::InvalidInput(
                "Host identity is not routable".into(),
            ));
        }
        self.require_cloud_account()?;
        let _host = self.cloud_pairing_lock(host_id)?;
        let client = self.account_client(false).await?;
        #[derive(Serialize)]
        struct Empty {}
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RemovalResponse {
            state: String,
        }
        let response: RemovalResponse = client
            .post_scoped(&["hosts", host_id, "removal"], &Empty {})
            .await?;
        if !matches!(response.state.as_str(), "removed" | "removing") {
            return Err(CoreError::ProtocolIncompatible);
        }
        let _ = self
            .runtime
            .set_state(host_id, ConnectionState::Disconnected);
        self.retire_removed_cloud_host(host_id)?;
        // A removed Host can no longer own the device's focused Live Activity.
        self.clear_push_live_activity_for_host(host_id).await;
        Ok(response.state)
    }

    /// Drop the local pairing state for a Host that Cloud accepted for removal
    /// while retaining the signed-in account and device identity. A sibling
    /// Host is promoted when possible; removing the last Host clears pairing
    /// credentials, cache and token but not the Cloud account, so another
    /// Host can be paired without signing in again.
    fn retire_removed_cloud_host(&self, host_id: &str) -> CoreResult<()> {
        let _identity = self.identity_lock()?;
        self.clear_pending_cloud_pairing(host_id)?;
        if self.default_host()?.as_deref() == Some(host_id) {
            self.clear_default_host()?;
        }
        if self
            .last_session()?
            .is_some_and(|session| session.host_id == host_id)
        {
            self.clear_last_session()?;
        }
        let Some(mut config) = self.config_store().load()? else {
            return Ok(());
        };
        let primary = config.host_id == host_id;
        let additional = config.host_fingerprints.contains_key(host_id)
            || config.host_grant_ids.contains_key(host_id);
        if !primary && !additional {
            return Ok(());
        }
        if primary {
            let next = config
                .host_fingerprints
                .keys()
                .chain(config.host_grant_ids.keys())
                .find(|candidate| candidate.as_str() != host_id)
                .cloned();
            if let Some(next) = next {
                let pin = config.host_fingerprints.remove(&next);
                let grant = config.host_grant_ids.remove(&next);
                config.host_fingerprints.remove(host_id);
                config.host_grant_ids.remove(host_id);
                config.host_id = next;
                config.host_fingerprint = pin;
                config.host_grant_id = grant;
                self.config_store().save(&config)?;
                *self.config.write().expect("config lock") = Some(config);
                return Ok(());
            }
            let admission =
                crate::security::device::ProfileLock::acquire_admission_waiting(self.data_dir())
                    .map_err(pairing_recovery::pairing_admission_error)?;
            return self.clear_local_pairing_credentials(
                &config.device_id,
                admission.directory(),
                None,
            );
        }
        config.host_fingerprints.remove(host_id);
        config.host_grant_ids.remove(host_id);
        self.config_store().save(&config)?;
        *self.config.write().expect("config lock") = Some(config);
        Ok(())
    }

    pub(super) fn current_local_device_id(&self) -> Option<String> {
        if let Some(identity) = self.identity.lock().expect("identity mutex").as_ref() {
            return Some(identity.device_id.clone());
        }
        if let Some(config) = self.current_config() {
            if !config.device_id.is_empty() {
                return Some(config.device_id);
            }
        }
        crate::security::device::load_existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )
        .ok()
        .flatten()
    }

    pub(super) fn local_cloud_revocation_state(&self) -> CoreResult<Option<&'static str>> {
        if self
            .instance
            .as_ref()
            .is_none_or(|instance| instance.cloud.is_none())
        {
            return Ok(None);
        }
        let (Some(config), Some(host_id)) = (self.current_config(), self.default_host()?) else {
            return Ok(None);
        };
        Ok(
            match self.cloud_host_revocation(&config.device_id, &host_id)? {
                Some(CloudRevocationState::Revoked) => Some("revoked"),
                Some(CloudRevocationState::RevocationPending) => Some("revocation_pending"),
                None => None,
            },
        )
    }

    fn cloud_host_revocation(
        &self,
        device_id: &str,
        host_id: &str,
    ) -> CoreResult<Option<CloudRevocationState>> {
        let key = format!("{}:state", self.cloud_revoke_key(device_id, host_id));
        self.load_cloud_pairing(&key)
    }

    pub(super) fn cloud_grants_locally_revoked(&self) -> CoreResult<bool> {
        if self
            .instance
            .as_ref()
            .is_none_or(|instance| instance.cloud.is_none())
        {
            return Ok(false);
        }
        let Some(config) = self.current_config() else {
            return Ok(false);
        };
        for host in std::iter::once(&config.host_id).chain(config.host_fingerprints.keys()) {
            if self.cloud_host_revocation(&config.device_id, host)?
                != Some(CloudRevocationState::Revoked)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn clear_cloud_pairing_material(&self) -> CoreResult<()> {
        if self
            .instance
            .as_ref()
            .is_some_and(|instance| instance.cloud.is_some())
        {
            for (id, _) in self.pending_cloud_pairings()? {
                self.options.secrets.delete(&pending_pairing_secret(&id))?;
            }
            match std::fs::remove_file(self.data_dir().join(HOST_PAIRING_INDEX)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    return Err(CoreError::Config(
                        "could not remove Cloud pairing index".into(),
                    ))
                }
            }
        }
        Ok(())
    }

    fn require_cloud_account(&self) -> CoreResult<()> {
        if self
            .instance
            .as_ref()
            .is_none_or(|instance| instance.cloud.is_none())
        {
            return Err(CoreError::InvalidInput(
                "Cloud pairing requires the whalerein_cloud service".into(),
            ));
        }
        if self.account_status()?.is_none() {
            return Err(CoreError::Unauthorized);
        }
        Ok(())
    }

    async fn reuse_cloud_grant(&self, host_id: &str) -> CoreResult<Option<PairingOutcome>> {
        let Some(config) = self.current_config() else {
            return Ok(None);
        };
        if !(config.host_id == host_id && config.host_fingerprint.is_some())
            && !config.host_fingerprints.contains_key(host_id)
        {
            return Ok(None);
        }
        let region = self.cloud_transport().await?;
        self.reuse_cloud_grant_with_region(host_id, region).await
    }

    async fn reuse_cloud_grant_with_region(
        &self,
        host_id: &str,
        region: Option<crate::account::native::RegionalSession>,
    ) -> CoreResult<Option<PairingOutcome>> {
        let Some(config) = self.current_config() else {
            return Ok(None);
        };
        let pin = if config.host_id == host_id {
            config.host_fingerprint.as_ref()
        } else {
            config.host_fingerprints.get(host_id)
        };
        let Some(pin) = pin else { return Ok(None) };
        let base = Url::parse(&config.access_url).map_err(|_| CoreError::ProtocolIncompatible)?;
        let access = if let Some(region) = region {
            let origin = region
                .origin()
                .cloned()
                .ok_or(CoreError::AuthenticationRequired)?;
            let id = region.id.clone();
            let access = self.regional_access(origin.clone(), region)?;
            if origin != base {
                self.adopt_cloud_route(&access, &config, Some(host_id))
                    .await?;
                self.runtime.bind_cloud_session(&id);
            }
            access
        } else {
            self.access_client().await?
        };
        let (hosts, complete) = self
            .settle(access.inspect_hosts().await.map_err(CoreError::from))
            .await?;
        // Check the returned page before the truncation flag: a Host that is
        // present there is proven reusable even when Access truncated the
        // directory past its page limit.
        let Some(host) = hosts.into_iter().find(|host| host.host_id == host_id) else {
            // Access truncates the directory at its page limit. A partial
            // listing cannot prove the grant is gone, so report a retryable
            // outage instead of starting a fresh pairing over a still-valid
            // grant.
            if !complete {
                return Err(CoreError::Unavailable(
                    "the Host grant listing is incomplete; retry".into(),
                ));
            }
            // A complete listing without the pin has no grant left to reuse;
            // for example, client-key rotation revokes every Host grant while
            // leaving the local profile in place. Report that as "nothing to
            // reuse" so `connect_cloud` can start a fresh pairing and receipt
            // verification maps the stale receipt to `Revoked`, instead of
            // treating absence as a retryable outage that blocks re-pairing.
            return Ok(None);
        };
        if !crate::pairing::fingerprints_match(pin, &host.fingerprint) {
            return Err(CoreError::Security("Host fingerprint changed".into()));
        }
        let host_grant_id = config.host_grant_id_for(host_id).map(str::to_owned);
        Ok(Some(PairingOutcome {
            operation_id: None,
            host_id: host_id.into(),
            device_id: config.device_id,
            fingerprint: pin.clone(),
            access_url: access.base_url().to_string(),
            host_grant_id,
        }))
    }

    async fn run_cloud_pairing(
        &self,
        client: &AccountClient,
        identity: &DeviceIdentity,
        mut operation: CloudPairing,
    ) -> CoreResult<PairingOutcome> {
        if identity.device_id != operation.device
            || identity.key.public_key().as_slice() != operation.device_public_key.as_slice()
        {
            return Err(CoreError::Conflict(
                "pairing operation belongs to a different Device".into(),
            ));
        }
        if let Some(outcome) =
            self.load_cloud_pairing::<PairingOutcome>(&pairing_receipt(&operation.id))?
        {
            let region = client.regional_session(identity).await?;
            self.verify_cloud_receipt_with_region(&outcome, Some(region))
                .await?;
            let _identity = self.identity_lock()?;
            self.finish_cloud_receipt(&outcome)?;
            return Ok(outcome);
        }

        let current_session = match self.cloud_session_id() {
            Ok(session) => session,
            Err(error) => {
                self.retire_unrouted_pairing_on_failure(&operation, &error)?;
                return Err(error);
            }
        };
        if operation.session_id != current_session {
            return self
                .reconcile_cloud_pairing(client, identity, &operation)
                .await;
        }

        let region = match client.regional_session(identity).await {
            Ok(region) => region,
            Err(error) => {
                self.retire_unrouted_pairing_on_failure(&operation, &error)?;
                return Err(error);
            }
        };
        if operation.session_id.as_deref() != Some(region.id.as_str()) {
            let error = CoreError::AuthenticationRequired;
            self.retire_unrouted_pairing_on_failure(&operation, &error)?;
            return Err(error);
        }
        let device_name = default_client_device_name();
        let authorization: AuthorizedPairing = match client
            .post_scoped_for_session(
                &["hosts", &operation.host, "pairing"],
                &AuthorizePairing {
                    operation_id: &operation.id,
                    device_id: &operation.device,
                    device_identity_key: URL_SAFE_NO_PAD.encode(&operation.device_public_key),
                    device_name: &device_name,
                    platform: default_client_platform(),
                },
                operation.session_id.as_deref(),
            )
            .await
        {
            Ok(authorization) => authorization,
            Err(error) => {
                // A Cloud pairing-authorization refusal that can never succeed
                // for this operation id must invalidate the retained pending
                // operation even when an authorized route was already saved.
                // Retrying the same id after the Host's regional target moved
                // (409 intent_conflict / HostIneligible), after its
                // authorization expired, or after its grant was revoked would
                // otherwise return the same refusal forever and block every
                // fresh pairing attempt.
                let terminal = matches!(
                    error,
                    CoreError::NotFound(_)
                        | CoreError::InvalidInput(_)
                        | CoreError::Conflict(_)
                        | CoreError::AuthorizationExpired
                        | CoreError::HostRejected
                        | CoreError::DeviceQuotaExceeded
                        | CoreError::Revoked
                );
                // An authorization failure before any regional request cannot
                // have created a grant either; it must not block an unrelated
                // selection. Once a route is saved, authentication failures
                // stay recoverable through reconcile after a later login.
                let auth_failure_before_route = operation.route.is_none()
                    && matches!(
                        error,
                        CoreError::Unauthorized | CoreError::AuthenticationRequired
                    );
                if terminal || auth_failure_before_route {
                    self.clear_pending_cloud_pairing_if_current(&operation)?;
                }
                return Err(error);
            }
        };
        let route = self.validate_cloud_pairing(&operation, &authorization)?;
        // Resolve the permit for exactly the authorized route origin. A miss
        // is a security conflict: Cloud authorized an origin this session
        // holds no usable permit for, and another origin's credential must
        // never stand in for it.
        let region = match client
            .regional_session_for_origin(identity, Some(route.access.as_str()))
            .await
        {
            Ok(region) => region,
            Err(error) => {
                self.retire_unrouted_pairing_on_failure(&operation, &error)?;
                return Err(error);
            }
        };
        if region
            .permission_for(route.access.as_str())
            .is_none_or(|permit| permit.region != authorization.route.region)
        {
            return Err(CoreError::Security(
                "Cloud permission and pairing route differ".into(),
            ));
        }
        let access = self.regional_access(route.access.clone(), region)?;
        let expected_fingerprint = route.host_fingerprint.clone();
        let access_url = route.access.to_string();

        if operation.finish.is_none() {
            if operation.route.is_none() {
                operation.route = Some(route);
                self.update_pending_cloud_pairing(&operation)?;
            }
            let route = operation.route.as_ref().expect("validated pairing route");
            let uri = PairingUri {
                access_url: route.access.clone(),
                ws_url: None,
                host_id: operation.host.clone(),
                token: String::new(),
                token_hash_hex: route.prologue_hash.clone(),
                expected_fingerprint: None,
            };
            let (mut session, hello) = PairingInitiator::start_replayable(
                &uri,
                &identity.device_id,
                &identity.key,
                PairingReplay {
                    claim_id: &operation.id,
                    ephemeral_seed: &operation.ephemeral_seed,
                    device_nonce: &operation.device_nonce,
                    device_token: &operation.device_token,
                },
            )?;
            let hello_reply = match access
                .pair_cloud_claim(&authorization.authorization, &hello)
                .await
            {
                Ok(reply) => reply,
                Err(error)
                    if error.kind == AccessErrorKind::Http
                        && error.status == Some(410)
                        && error.code == Some(ErrorCode::Expired) =>
                {
                    // FINISH is persisted before sending it. Without it this
                    // expired attempt cannot have created a grant.
                    let _identity = self.identity_lock()?;
                    self.clear_pending_cloud_pairing(&operation.host)?;
                    return Err(CoreError::PairingFenced);
                }
                Err(error) => return Err(CoreError::from_pairing_hello_access(error)),
            };
            let confirmation = session.accept_hello(&hello_reply)?;
            if !crate::pairing::fingerprints_match(&confirmation.fingerprint, &expected_fingerprint)
            {
                return Err(CoreError::Security(
                    "Cloud pairing Host identity mismatch".into(),
                ));
            }
            session.confirm(&PairingDecision {
                approve: true,
                expected_fingerprint: Some(expected_fingerprint.clone()),
            })?;
            operation.finish = Some(session.write_finish()?);
            self.update_pending_cloud_pairing(&operation)?;
        }

        let finish = operation.finish.as_ref().expect("retained pairing FINISH");
        let reply = access
            .pair_cloud_claim(&authorization.authorization, finish)
            .await
            .map_err(CoreError::from_pairing_access)?;
        // The standalone initiator and this flow must apply the same FINISH
        // checks; only the error surface and the persistence differ.
        let committed_grant = match crate::pairing::validate_finish_reply(
            &reply,
            &operation.id,
            &operation.host,
            &operation.device,
            &operation.device_public_key,
            &finish.device_token,
        ) {
            Ok(grant) => grant,
            Err(crate::pairing::FinishRejection::GrantId) => {
                return Err(crate::pairing::PairingError::InvalidGrantId.into());
            }
            Err(_) => {
                return Err(CoreError::Security(
                    "Cloud pairing completion scope mismatch".into(),
                ));
            }
        };
        // The Host must return its committed opaque grant identity.
        let host_grant_id = (!committed_grant.is_empty()).then_some(committed_grant.as_str());
        self.commit_cloud_pairing(
            &operation,
            expected_fingerprint,
            access_url,
            access.cloud_session_id(),
            host_grant_id,
        )
    }

    async fn reconcile_cloud_pairing(
        &self,
        client: &AccountClient,
        identity: &DeviceIdentity,
        operation: &CloudPairing,
    ) -> CoreResult<PairingOutcome> {
        let Some(route) = &operation.route else {
            // No request can be sent before persisting the authorized route.
            let _identity = self.identity_lock()?;
            self.clear_pending_cloud_pairing(&operation.host)?;
            return Err(CoreError::PairingFenced);
        };
        let region = client
            .regional_session_for_origin(identity, Some(route.access.as_str()))
            .await?;
        if region.permission_for(route.access.as_str()).is_none() {
            return Err(CoreError::Conflict(
                "Previous connection outcome is uncertain in a different region".into(),
            ));
        }
        let access = self.regional_access(route.access.clone(), region)?;
        let (state, grant_id) = match access
            .cloud_pairing_outcome(&operation.host, &operation.id)
            .await
        {
            Err(AccessError {
                kind: AccessErrorKind::Http,
                status: Some(404),
                code: Some(ErrorCode::NotFound),
                ..
            }) if operation.finish.is_none() => {
                // A failed HELLO may leave no Access record. With no retained
                // FINISH there is no grant whose outcome we need to recover.
                (CloudPairingState::Terminal, String::new())
            }
            outcome => outcome?,
        };
        match state {
            CloudPairingState::Pending => Err(CoreError::Conflict(
                "Previous connection attempt is still being reconciled".into(),
            )),
            CloudPairingState::Terminal => {
                let _identity = self.identity_lock()?;
                self.clear_pending_cloud_pairing(&operation.host)?;
                Err(CoreError::PairingFenced)
            }
            CloudPairingState::Ready => {
                let (hosts, complete) = access.inspect_hosts().await?;
                // The recovered Host may simply be past Access's listing limit,
                // so a Host present in the returned page is confirmed even when
                // the listing was truncated.
                let Some(host) = hosts.iter().find(|host| host.host_id == operation.host) else {
                    if !complete {
                        // A truncated listing cannot prove the recovered grant
                        // is gone: keep recovery retryable instead of mapping a
                        // legitimate receipt to a security failure.
                        return Err(CoreError::Unavailable(
                            "the Host grant listing is incomplete; retry".into(),
                        ));
                    }
                    return Err(CoreError::Security(
                        "Recovered Host grant identity could not be confirmed".into(),
                    ));
                };
                if !crate::pairing::fingerprints_match(&host.fingerprint, &route.host_fingerprint) {
                    return Err(CoreError::Security(
                        "Recovered Host grant identity could not be confirmed".into(),
                    ));
                }
                // A recovered grant still needs the exact Host-owned grant
                // identity. Access returns it with the ready outcome; a peer
                // that omits it cannot establish a channel for this profile.
                if !crate::pairing::is_valid_host_grant_id(&grant_id) {
                    return Err(CoreError::Conflict(
                        "Recovered pairing outcome did not include a valid Host grant identity; upgrade Access or repeat pairing".into(),
                    ));
                }
                self.commit_cloud_pairing(
                    operation,
                    route.host_fingerprint.clone(),
                    route.access.to_string(),
                    access.cloud_session_id(),
                    Some(&grant_id),
                )
            }
        }
    }

    fn commit_cloud_pairing(
        &self,
        operation: &CloudPairing,
        expected_fingerprint: String,
        access_url: String,
        expected_session: Option<&str>,
        host_grant_id: Option<&str>,
    ) -> CoreResult<PairingOutcome> {
        let _identity = self.identity_lock()?;
        if self.cloud_session_id()?.as_deref() != expected_session {
            return Err(CoreError::AuthenticationRequired);
        }
        if self
            .load_pending_cloud_pairing(&operation.host)?
            .is_none_or(|pending| pending.id != operation.id)
        {
            return Err(CoreError::PairingFenced);
        }
        let finish = operation.finish.as_ref().ok_or_else(|| {
            CoreError::Security("Pairing completion has no retained FINISH".into())
        })?;
        let mut persisted = PersistedConfig::new(
            access_url.clone(),
            None,
            operation.host.clone(),
            operation.device.clone(),
        );
        persisted.host_fingerprint = Some(expected_fingerprint.clone());
        if let Some(grant_id) = host_grant_id {
            persisted.set_host_grant_id(&operation.host, grant_id);
        }
        let host_grant_id = persisted
            .host_grant_id_for(&operation.host)
            .map(str::to_owned);
        self.finish_pairing_config(
            persisted,
            &finish.device_token,
            operation.marker.as_deref(),
            operation.epoch.as_deref(),
        )?;
        let outcome = PairingOutcome {
            operation_id: Some(operation.id.clone()),
            host_id: operation.host.clone(),
            device_id: operation.device.clone(),
            fingerprint: expected_fingerprint,
            access_url,
            host_grant_id,
        };
        self.finish_cloud_receipt(&outcome)?;
        Ok(outcome)
    }

    async fn verify_cloud_receipt(&self, receipt: &PairingOutcome) -> CoreResult<()> {
        let region = self.cloud_transport().await?;
        self.verify_cloud_receipt_with_region(receipt, region).await
    }

    async fn verify_cloud_receipt_with_region(
        &self,
        receipt: &PairingOutcome,
        region: Option<crate::account::native::RegionalSession>,
    ) -> CoreResult<()> {
        let current = self
            .reuse_cloud_grant_with_region(&receipt.host_id, region)
            .await?;
        if current.is_none_or(|current| {
            current.device_id != receipt.device_id
                || !crate::pairing::fingerprints_match(&current.fingerprint, &receipt.fingerprint)
                || (self.cloud_session_id().ok().flatten().is_none()
                    && !crate::api::config::same_access_origin(
                        &current.access_url,
                        &receipt.access_url,
                    ))
        }) {
            return Err(CoreError::Revoked);
        }
        Ok(())
    }

    fn finish_cloud_receipt(&self, outcome: &PairingOutcome) -> CoreResult<()> {
        let id = outcome
            .operation_id
            .as_deref()
            .ok_or_else(|| CoreError::Internal("pairing operation ID is unavailable".into()))?;
        self.save_cloud_pairing(&pairing_receipt(id), outcome)?;
        self.set_default_host(&outcome.host_id)?;
        self.clear_pending_cloud_pairing(&outcome.host_id)?;
        Ok(())
    }

    fn validate_cloud_pairing(
        &self,
        operation: &CloudPairing,
        response: &AuthorizedPairing,
    ) -> CoreResult<PairingRoute> {
        let invalid = || CoreError::Security("Cloud pairing authorization scope mismatch".into());
        let auth = &response.authorization;
        let instance = self.instance.as_ref().ok_or_else(invalid)?;
        let cloud = instance.cloud.as_ref().ok_or_else(invalid)?;
        let scope = instance
            .manifest()?
            .and_then(|manifest| manifest.account)
            .ok_or(CoreError::Unauthorized)?;
        let host_key = URL_SAFE_NO_PAD
            .decode(&response.host_identity_key)
            .map_err(|_| invalid())?;
        let url = &response.route.access_origin;
        if response.operation_id != operation.id
            || auth.operation_id != operation.id
            || auth.host_id != operation.host
            || auth.device_id != operation.device
            || auth.workspace_id != scope.workspace
            || auth.region_id != response.route.region
            || auth.auth_version != "whalerein/v1/ext-auth-v1"
            || auth.purpose != "device_pairing"
            || Url::parse(&auth.issuer).ok()
                != cloud
                    .definition
                    .api_origin
                    .as_deref()
                    .and_then(|value| Url::parse(value).ok())
            || Url::parse(&auth.audience).ok().as_ref() != Some(url)
            || auth.device_public_keys.as_slice() != [operation.device_public_key.to_vec()]
            || host_key.len() != whalerein_crypto::HYBRID_PUBLIC_KEY_LEN
            || auth.host_public_keys.len() != 2
            || !auth
                .host_public_keys
                .iter()
                .any(|key| key.as_slice() == &host_key[..32])
            || !auth
                .host_public_keys
                .iter()
                .any(|key| key.as_slice() == &host_key[32..])
            || url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
            // Reuse the persisted Access URL bound (2048 bytes, plus the
            // shared raw-authority/origin policy) instead of accepting a Cloud
            // route that `finish_pairing_config` would refuse only after
            // FINISH. The Cloud-issued value must already be a storable
            // regional authority.
            || crate::api::config::persisted_access_url(url.as_str()).is_err()
        {
            return Err(invalid());
        }
        if self.current_config().is_some_and(|config| {
            !crate::api::config::same_access_origin(&config.access_url, url.as_str())
        }) {
            return Err(CoreError::Conflict(
                "Host is assigned to another regional authority".into(),
            ));
        }
        let host_key_hex = hex::encode(&host_key);
        let device_key_hex = hex::encode(&operation.device_public_key);
        let fields = [
            auth.issuer.as_str(),
            &auth.audience,
            &auth.workspace_id,
            &auth.region_id,
            &auth.enrollment_revision,
            &auth.host_id,
            &auth.device_id,
            &auth.operation_id,
            &host_key_hex,
            &device_key_hex,
        ];
        if fields
            .iter()
            .any(|field| field.is_empty() || field.contains(['\r', '\n']))
        {
            return Err(invalid());
        }
        let route = PairingRoute {
            access: url.clone(),
            prologue_hash: crate::util::sha256_hex(
                format!("whalerein/v1/cloud-pairing\n{}", fields.join("\n")).as_bytes(),
            ),
            host_fingerprint: crate::security::fingerprint(&host_key).map_err(|_| invalid())?,
        };
        if operation
            .route
            .as_ref()
            .is_some_and(|retained| retained.prologue_hash != route.prologue_hash)
        {
            return Err(invalid());
        }
        Ok(route)
    }

    fn load_cloud_pairing<T: DeserializeOwned>(&self, key: &str) -> CoreResult<Option<T>> {
        self.options
            .secrets
            .load(key)?
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|_| {
                    CoreError::Security("stored Cloud pairing operation is invalid".into())
                })
            })
            .transpose()
    }

    fn save_cloud_pairing<T: Serialize>(&self, key: &str, value: &T) -> CoreResult<()> {
        let bytes = serde_json::to_vec(value).map_err(|_| {
            CoreError::Internal("could not encode the Cloud pairing operation".into())
        })?;
        self.options.secrets.save(key, &bytes)?;
        Ok(())
    }
}

fn pending_pairing_secret(operation_id: &str) -> String {
    format!("cloud-pairing-v1-pending:{operation_id}")
}

fn pairing_receipt(operation_id: &str) -> String {
    format!("cloud-pairing-v1-receipt:{operation_id}")
}

/// A refusal that can never converge for this operation id. Authentication
/// loss before any route is saved also retires an unrouted operation: no grant
/// can exist yet, and a later sign-in starts a fresh attempt.
fn pairing_failure_retires_unrouted(error: &CoreError) -> bool {
    matches!(
        error,
        CoreError::Unauthorized
            | CoreError::AuthenticationRequired
            | CoreError::Revoked
            | CoreError::AuthorizationExpired
            | CoreError::NotFound(_)
            | CoreError::InvalidInput(_)
            | CoreError::Conflict(_)
            | CoreError::HostRejected
            | CoreError::DeviceQuotaExceeded
    )
}

pub(super) fn valid_operation_id(operation_id: &str) -> bool {
    operation_id.len() == 32 && operation_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::instance::AccountScope;

    fn pairing_operation(core: &Core, host: &str) -> CloudPairing {
        let lock = core.identity_lock().unwrap();
        let identity = core.device_identity_locked(&lock).unwrap();
        CloudPairing {
            id: Core::new_command_id(),
            host: host.into(),
            session_id: None,
            device: identity.device_id.clone(),
            device_public_key: identity.key.public_key().to_vec(),
            ephemeral_seed: crate::util::random_bytes(32).try_into().unwrap(),
            device_nonce: crate::util::random_id(16),
            device_token: URL_SAFE_NO_PAD.encode(crate::util::random_bytes(32)),
            marker: None,
            epoch: None,
            route: None,
            finish: None,
        }
    }

    fn cloud_core(directory: &tempfile::TempDir) -> Core {
        let path = directory.path().join("client.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
        )
        .unwrap();
        let core = Core::open(&path, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
        core.ensure_instance_state().unwrap();
        core
    }

    #[test]
    fn pending_pairing_index_round_trips_fences_and_rejects_corruption() {
        let directory = tempfile::tempdir().unwrap();
        let core = cloud_core(&directory);
        assert_eq!(core.pending_cloud_pairings().unwrap(), Vec::new());
        assert!(core.pending_cloud_pairing().unwrap().is_none());

        let first = pairing_operation(&core, "host-a");
        core.save_pending_cloud_pairing(&first).unwrap();
        assert_eq!(
            core.pending_cloud_pairings().unwrap(),
            vec![(first.id.clone(), "host-a".into())]
        );
        assert_eq!(
            core.pending_cloud_pairing().unwrap(),
            Some((first.id.clone(), "host-a".into()))
        );
        assert!(core.has_cloud_pairing_operation(&first.id).unwrap());
        assert!(!core.has_cloud_pairing_operation("bad-id").unwrap());

        let duplicate = pairing_operation(&core, "host-a");
        assert!(matches!(
            core.save_pending_cloud_pairing(&duplicate),
            Err(CoreError::Conflict(_))
        ));
        let mut moved = first.clone();
        moved.host = "host-b".into();
        assert!(matches!(
            core.update_pending_cloud_pairing(&moved),
            Err(CoreError::PairingFenced)
        ));
        core.update_pending_cloud_pairing(&first).unwrap();

        let second = pairing_operation(&core, "host-b");
        core.save_pending_cloud_pairing(&second).unwrap();
        core.clear_pending_cloud_pairing("host-missing").unwrap();
        assert_eq!(
            core.pending_cloud_pairings().unwrap(),
            vec![
                (first.id.clone(), "host-a".into()),
                (second.id.clone(), "host-b".into())
            ]
        );
        core.clear_pending_cloud_pairing("host-a").unwrap();
        assert_eq!(
            core.pending_cloud_pairings().unwrap(),
            vec![(second.id, "host-b".into())]
        );

        let index = core.data_dir().join(HOST_PAIRING_INDEX);
        for corrupt in [b"{".as_slice(), b"[]".as_slice()] {
            std::fs::write(&index, corrupt).unwrap();
            assert!(matches!(
                core.pending_cloud_pairings(),
                Err(CoreError::Security(message)) if message.contains("index is invalid")
            ));
        }
    }

    #[test]
    fn pending_pairing_index_write_failure_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let core = cloud_core(&directory);
        let index = core.data_dir().join(HOST_PAIRING_INDEX);
        std::fs::create_dir(&index).unwrap();
        let operation = pairing_operation(&core, "host-a");
        let error = core.save_pending_cloud_pairing(&operation).unwrap_err();
        assert!(matches!(
            &error,
            CoreError::Config(message) if message.contains("index is unavailable")
        ));
        std::fs::remove_dir(&index).unwrap();
        let error = {
            crate::configuration::writer::FAULT.with(|fault| {
                fault.set(1);
                let result = core.save_pending_cloud_pairing(&operation);
                fault.set(0);
                result
            })
        }
        .unwrap_err();
        assert!(matches!(error, CoreError::Configuration(_)));
    }

    #[tokio::test]
    async fn cloud_ready_grant_reuse_checks_scope_without_new_pairing() {
        use crate::api::{test_support::FakeAccess, MemorySecretStore};

        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("client.toml");
        Core::write_config(
            &config,
            &ClientConfig::new(ClientService::Standalone, "fixture"),
        )
        .unwrap();
        let core = Core::open(&config, Arc::new(MemorySecretStore::new())).unwrap();
        let access = FakeAccess::start().await;
        let original = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        assert!(original.operation_id.is_some());

        let before = access.host.lock().unwrap().pair_hello_calls;
        let ready = core
            .reuse_cloud_grant(&original.host_id)
            .await
            .unwrap()
            .unwrap();
        assert!(ready.operation_id.is_none());
        assert_eq!(ready.device_id, original.device_id);
        assert_eq!(ready.host_id, original.host_id);
        core.verify_cloud_receipt(&original).await.unwrap();
        let mut wrong_scope = original;
        wrong_scope.device_id = "unrelated-fixture-device".into();
        assert!(matches!(
            core.verify_cloud_receipt(&wrong_scope).await,
            Err(CoreError::Revoked)
        ));
        assert_eq!(access.host.lock().unwrap().pair_hello_calls, before);
        assert_eq!(core.default_host().unwrap().as_deref(), Some("host-1"));
    }

    #[tokio::test]
    async fn cloud_ready_grant_reuse_accepts_an_uppercase_pinned_host_fingerprint() {
        use crate::api::{test_support::FakeAccess, MemorySecretStore};

        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("client.toml");
        Core::write_config(
            &config,
            &ClientConfig::new(ClientService::Standalone, "fixture"),
        )
        .unwrap();
        let core = Core::open(&config, Arc::new(MemorySecretStore::new())).unwrap();
        let access = FakeAccess::start().await;
        let original = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        // Config validation accepts uppercase hex; a legacy/manual pin may
        // differ only by case from the Access directory fingerprint.
        let mut current = core.current_config().unwrap();
        current.host_fingerprint = Some(original.fingerprint.to_ascii_uppercase());
        core.config_store().save(&current).unwrap();
        *core.config.write().unwrap() = Some(current);

        let ready = core
            .reuse_cloud_grant(&original.host_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.host_id, original.host_id);
        assert!(ready
            .fingerprint
            .eq_ignore_ascii_case(&original.fingerprint));
        core.verify_cloud_receipt(&original).await.unwrap();
    }

    #[tokio::test]
    async fn cloud_pairing_inspection_and_denial_keep_a_fresh_instance_read_only() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("cloud.toml");
        Core::write_config(
            &file,
            &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
        )
        .unwrap();
        let backend = Arc::new(crate::api::MemorySecretStore::new());
        let core = Core::open(&file, backend.clone()).unwrap();
        assert!(matches!(
            core.connect_cloud("").await,
            Err(CoreError::InvalidInput(_))
        ));
        for host in [
            "team:mac", "host+1", "host#1", "host*1", "host/1", ".", "..", r"a\b",
        ] {
            assert!(
                matches!(
                    core.connect_cloud(host).await,
                    Err(CoreError::InvalidInput(_))
                ),
                "unroutable Host id was accepted: {host:?}"
            );
        }
        assert!(matches!(
            core.connect_cloud("host-a").await,
            Err(CoreError::Unauthorized)
        ));
        assert!(core.pending_cloud_pairing().unwrap().is_none());
        assert!(!core.has_cloud_pairing_operation("bad-id").unwrap());
        let unknown = Core::new_command_id();
        assert!(!core.has_cloud_pairing_operation(&unknown).unwrap());
        assert!(matches!(
            core.recover_cloud_pairing(&unknown).await,
            Err(CoreError::NotFound(_))
        ));
        assert!(matches!(
            core.recover_cloud_pairing("bad-id").await,
            Err(CoreError::InvalidInput(_))
        ));
        assert!(core.local_revocation_state().unwrap().is_none());
        assert!(core.default_host().unwrap().is_none());
        assert!(!core.configured_data_dir().exists());
        assert!(backend.is_empty());
    }

    #[tokio::test]
    async fn cloud_pending_pairing_survives_restart_and_refuses_recovery_without_account() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
        )
        .unwrap();
        let backend = Arc::new(crate::api::MemorySecretStore::new());
        let core = Core::open(&path, backend.clone()).unwrap();
        core.ensure_instance_state().unwrap();
        core.set_default_host("previous-fixture-host").unwrap();
        let instance = core.instance.as_ref().unwrap();
        instance
            .bind_account(&AccountScope {
                issuer: instance
                    .cloud
                    .as_ref()
                    .unwrap()
                    .definition
                    .issuer
                    .clone()
                    .unwrap(),
                subject: "fixture-account".into(),
                workspace: "fixture-workspace".into(),
            })
            .unwrap();
        let operation = {
            let lock = core.identity_lock().unwrap();
            let identity = core.device_identity_locked(&lock).unwrap();
            CloudPairing {
                id: Core::new_command_id(),
                host: "pending-fixture-host".into(),
                session_id: None,
                device: identity.device_id.clone(),
                device_public_key: identity.key.public_key().to_vec(),
                ephemeral_seed: crate::util::random_bytes(32).try_into().unwrap(),
                device_nonce: crate::util::random_id(16),
                device_token: URL_SAFE_NO_PAD.encode(crate::util::random_bytes(32)),
                marker: None,
                epoch: None,
                route: None,
                finish: None,
            }
        };
        core.save_pending_cloud_pairing(&operation).unwrap();
        let first_host_lock = core.cloud_pairing_lock("pending-fixture-host").unwrap();
        let second_host_lock = core.cloud_pairing_lock("second-fixture-host").unwrap();
        assert!(core.cloud_pairing_lock("pending-fixture-host").is_err());
        drop(first_host_lock);
        drop(second_host_lock);
        let other = CloudPairing {
            id: Core::new_command_id(),
            host: "second-fixture-host".into(),
            ..operation.clone()
        };
        {
            let _guard = core.identity_lock().unwrap();
            core.save_pending_cloud_pairing(&other).unwrap();
        }
        drop(core);

        let core = Core::open(&path, backend).unwrap();
        assert!(matches!(
            core.recover_cloud_pairing(&Core::new_command_id()).await,
            Err(CoreError::NotFound(_))
        ));
        assert!(matches!(
            core.recover_cloud_pairing(&operation.id).await,
            Err(CoreError::Unauthorized)
        ));
        assert_eq!(
            core.pending_cloud_pairings().unwrap(),
            vec![
                (operation.id.clone(), operation.host.clone()),
                (other.id.clone(), other.host.clone())
            ],
        );
        assert!(core.has_cloud_pairing_operation(&other.id).unwrap());
        {
            let _guard = core.identity_lock().unwrap();
            core.clear_pending_cloud_pairing(&operation.host).unwrap();
        }
        assert!(!core.has_cloud_pairing_operation(&operation.id).unwrap());
        assert_eq!(
            core.pending_cloud_pairings().unwrap(),
            vec![(other.id, other.host)]
        );
        assert_eq!(
            core.default_host().unwrap().as_deref(),
            Some("previous-fixture-host")
        );
        assert!(load_device_token(&core.options.secrets, &operation.device)
            .unwrap()
            .is_none());
    }

    #[test]
    fn cloud_pairing_scope_and_replay_check_the_exact_operation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("cloud.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "cloud"),
        )
        .unwrap();
        let secrets = Arc::new(crate::api::MemorySecretStore::new());
        let core = Core::open(&path, secrets.clone()).unwrap();
        core.ensure_instance_state().unwrap();
        let instance = core.instance.as_ref().unwrap();
        let definition = &instance.cloud.as_ref().unwrap().definition;
        instance
            .bind_account(&AccountScope {
                issuer: definition.issuer.clone().unwrap(),
                subject: "subject-fixture".into(),
                workspace: "workspace-fixture".into(),
            })
            .unwrap();
        let grant = core.identity_lock().unwrap();
        let identity = core.device_identity_locked(&grant).unwrap();
        let operation = CloudPairing {
            id: Core::new_command_id(),
            host: "host-fixture".into(),
            session_id: None,
            device: identity.device_id.clone(),
            device_public_key: identity.key.public_key().to_vec(),
            ephemeral_seed: crate::util::random_bytes(32).try_into().unwrap(),
            device_nonce: crate::util::random_id(16),
            device_token: URL_SAFE_NO_PAD.encode(crate::util::random_bytes(32)),
            marker: None,
            epoch: None,
            route: None,
            finish: None,
        };
        let host_key = crate::security::StaticIdentity::generate();
        let authorized = AuthorizedPairing {
            operation_id: operation.id.clone(),
            authorization: ExternalAuthorization {
                auth_version: "whalerein/v1/ext-auth-v1".into(),
                issuer: definition.api_origin.clone().unwrap(),
                audience: "https://access.fixture.test".into(),
                purpose: "device_pairing".into(),
                workspace_id: "workspace-fixture".into(),
                region_id: "region-fixture".into(),
                operation_id: operation.id.clone(),
                enrollment_revision: "revision-fixture".into(),
                host_id: operation.host.clone(),
                host_public_keys: vec![
                    host_key.public_key()[..32].to_vec(),
                    host_key.public_key()[32..].to_vec(),
                ],
                device_id: operation.device.clone(),
                device_public_keys: vec![operation.device_public_key.to_vec()],
                ..ExternalAuthorization::default()
            },
            route: AuthorizedRoute {
                region: "region-fixture".into(),
                access_origin: Url::parse("https://access.fixture.test").unwrap(),
            },
            host_identity_key: URL_SAFE_NO_PAD.encode(host_key.public_key()),
        };
        let route = core
            .validate_cloud_pairing(&operation, &authorized)
            .unwrap();
        assert_eq!(
            route.host_fingerprint,
            crate::security::fingerprint(host_key.public_key()).expect("fixture Host key")
        );
        // A slashless persisted origin names the same regional authority.
        *core.config.write().expect("config lock") = Some(PersistedConfig::new(
            "https://access.fixture.test".into(),
            None,
            operation.host.clone(),
            operation.device.clone(),
        ));
        assert!(core.validate_cloud_pairing(&operation, &authorized).is_ok());
        let uri = PairingUri {
            access_url: route.access,
            ws_url: None,
            host_id: operation.host.clone(),
            token: String::new(),
            token_hash_hex: route.prologue_hash,
            expected_fingerprint: None,
        };
        let start = || {
            PairingInitiator::start_replayable(
                &uri,
                &identity.device_id,
                &identity.key,
                PairingReplay {
                    claim_id: &operation.id,
                    ephemeral_seed: &operation.ephemeral_seed,
                    device_nonce: &operation.device_nonce,
                    device_token: &operation.device_token,
                },
            )
            .unwrap()
            .1
        };
        let first = start();
        let retry = start();
        assert!(first == retry, "recovery must reproduce the exact HELLO");
        let mut invalid = authorized;
        invalid.authorization.workspace_id = "different-workspace".into();
        assert!(matches!(
            core.validate_cloud_pairing(&operation, &invalid),
            Err(CoreError::Security(_))
        ));
    }

    #[test]
    fn cloud_route_access_origin_obeys_the_persisted_url_length_bound() {
        let root = tempfile::tempdir().unwrap();
        let core = cloud_core(&root);
        let instance = core.instance.as_ref().unwrap();
        let definition = &instance.cloud.as_ref().unwrap().definition;
        instance
            .bind_account(&AccountScope {
                issuer: definition.issuer.clone().unwrap(),
                subject: "subject-fixture".into(),
                workspace: "workspace-fixture".into(),
            })
            .unwrap();
        let operation = pairing_operation(&core, "host-fixture");
        let host_key = crate::security::StaticIdentity::generate();
        let authorized_with_origin = |origin: Url| AuthorizedPairing {
            operation_id: operation.id.clone(),
            authorization: ExternalAuthorization {
                auth_version: "whalerein/v1/ext-auth-v1".into(),
                issuer: definition.api_origin.clone().unwrap(),
                audience: origin.to_string(),
                purpose: "device_pairing".into(),
                workspace_id: "workspace-fixture".into(),
                region_id: "region-fixture".into(),
                operation_id: operation.id.clone(),
                enrollment_revision: "revision-fixture".into(),
                host_id: operation.host.clone(),
                host_public_keys: vec![
                    host_key.public_key()[..32].to_vec(),
                    host_key.public_key()[32..].to_vec(),
                ],
                device_id: operation.device.clone(),
                device_public_keys: vec![operation.device_public_key.to_vec()],
                ..ExternalAuthorization::default()
            },
            route: AuthorizedRoute {
                region: "region-fixture".into(),
                access_origin: origin,
            },
            host_identity_key: URL_SAFE_NO_PAD.encode(host_key.public_key()),
        };
        let origin = |len: usize| {
            let prefix = "https://";
            let suffix = "/";
            let host = "a".repeat(len - prefix.len() - suffix.len());
            let raw = format!("{prefix}{host}{suffix}");
            assert_eq!(raw.len(), len);
            let parsed = Url::parse(&raw).unwrap();
            // The bound is bytes, and URL normalization must not change it.
            assert_eq!(parsed.as_str().len(), len);
            parsed
        };
        assert!(
            core.validate_cloud_pairing(&operation, &authorized_with_origin(origin(2048)))
                .is_ok(),
            "rejected a Cloud route Access origin that persisted configuration accepts"
        );
        assert!(
            matches!(
                core.validate_cloud_pairing(&operation, &authorized_with_origin(origin(2049))),
                Err(CoreError::Security(_))
            ),
            "accepted a Cloud route Access origin that persisted configuration rejects"
        );
    }
}
