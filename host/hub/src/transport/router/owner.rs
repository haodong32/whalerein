use std::collections::HashMap;

use prost::Message;
use serde::Serialize;
use whalerein_proto::{PairingClaim, PairingClaimResult, PairingClaimStatus, PairingPhase};

use super::{
    hub_error, purge_device_attachments_with, sha256_bytes, ErrorCode, HostRequest, HostResult,
    HostRouter, OnlineStatus, RuntimeSnapshot,
};
use crate::store::presence::{device_metadata, StandaloneClaim};
use crate::{CatalogInstance, HubError, HubResult, PublicKeyRef, ServiceMode};

/// Local owner view. This type is never returned from a remote runtime request.
#[derive(Default, Serialize)]
pub struct OwnerSnapshot {
    pub runtime: RuntimeSnapshot,
    pub clients: Vec<OwnerClient>,
    pub paired_devices: Vec<OwnerPairedDevice>,
    pub pairing_requests: Vec<OwnerPairingRequest>,
}

#[derive(Serialize)]
pub struct OwnerClient {
    pub device_id: String,
    pub display_name: String,
    pub platform: String,
    pub connected_at: i64,
    pub last_activity: i64,
    pub agents: Vec<OwnerAgent>,
    pub sessions: usize,
    pub watches: usize,
}

#[derive(Serialize)]
pub struct OwnerAgent {
    pub agent_id: String,
    pub name: String,
}

#[derive(Serialize)]
pub struct OwnerPairedDevice {
    pub device_id: String,
    pub display_name: String,
    pub platform: String,
    pub revoked: bool,
    pub last_activity: Option<i64>,
    pub connected: bool,
}

#[derive(Serialize)]
pub struct OwnerPairingRequest {
    pub claim_id: String,
    pub device_id: String,
    pub display_name: String,
    pub platform: String,
    pub key_fingerprint: String,
    pub expires_at: i64,
}

impl HostRouter {
    pub fn owner_snapshot(&self, runtime: RuntimeSnapshot) -> OwnerSnapshot {
        self.owner_snapshot_with_catalog(runtime, None)
    }

    /// Owner view that reuses an owner catalog already projected for this read.
    ///
    /// The owner projection only needs each Agent's public id and label. A
    /// caller that built the catalog for the same read (the tray shares one
    /// across the keep-awake contract, runtime snapshot and source rows) passes
    /// it here instead of triggering another full catalog projection.
    pub fn owner_snapshot_with_catalog(
        &self,
        runtime: RuntimeSnapshot,
        catalog: Option<&[CatalogInstance]>,
    ) -> OwnerSnapshot {
        self.sync_channel_authority();
        let mut snapshot = OwnerSnapshot {
            runtime,
            ..Default::default()
        };
        let Some(binding) = self.hub.authority() else {
            return snapshot;
        };
        let authority = binding.authority.as_str();
        let live = self.channel_registry.client_presence();
        let metadata: std::collections::BTreeMap<_, _> = self
            .hub
            .store()
            .paired_devices(authority)
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.device_id.clone(), row))
            .collect();
        let agents: HashMap<_, _> = match catalog {
            Some(catalog) => catalog
                .iter()
                .map(|agent| (agent.public_id.clone(), agent.label.clone()))
                .collect(),
            None => self
                .hub
                .owner_catalog()
                .unwrap_or_default()
                .into_iter()
                .map(|agent| (agent.public_id, agent.label))
                .collect(),
        };
        snapshot.paired_devices = metadata
            .values()
            .map(|device| {
                let client = live.get(&device.device_id);
                let (display_name, platform) =
                    device_metadata(&device.device_id, &device.display_name, &device.platform);
                OwnerPairedDevice {
                    device_id: device.device_id.clone(),
                    display_name,
                    platform,
                    revoked: device.revoked,
                    last_activity: client
                        .map(|presence| presence.last_activity)
                        .or(device.last_activity),
                    connected: client.is_some() && !device.revoked,
                }
            })
            .collect();
        snapshot.clients = live
            .into_iter()
            .filter(|(id, _)| !metadata.get(id).is_some_and(|row| row.revoked))
            .map(|(device_id, presence)| {
                let (name, platform) = metadata
                    .get(&device_id)
                    .map(|row| (row.display_name.as_str(), row.platform.as_str()))
                    .unwrap_or_default();
                let (display_name, platform) = device_metadata(&device_id, name, platform);
                OwnerClient {
                    device_id,
                    display_name,
                    platform,
                    connected_at: presence.connected_at,
                    last_activity: presence.last_activity,
                    agents: presence
                        .agents
                        .into_iter()
                        .filter_map(|agent_id| {
                            let name = agents.get(&agent_id)?.clone();
                            Some(OwnerAgent { agent_id, name })
                        })
                        .collect(),
                    sessions: presence.sessions.len(),
                    watches: presence.watches,
                }
            })
            .collect();
        snapshot.runtime.connected_clients = snapshot.clients.len();
        if binding.mode == ServiceMode::Standalone {
            snapshot.pairing_requests = self
                .hub
                .store()
                .pending_standalone_claims(authority, crate::util::now_unix_ms())
                .unwrap_or_default()
                .into_iter()
                .map(|claim| OwnerPairingRequest {
                    claim_id: claim.claim_id,
                    device_id: claim.device_id,
                    display_name: claim.display_name,
                    platform: claim.platform,
                    key_fingerprint: PublicKeyRef::from_public_key(&claim.public_key).as_hex(),
                    expires_at: claim.expires_at,
                })
                .collect();
        }
        snapshot
    }

    pub fn disconnect_device(&self, device_id: &str) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pending.retain(|_, request| request.device != device_id);
        let devices = [device_id.to_owned()];
        self.channel_registry.revoke_devices(&devices);
        self.waits.cancel_devices(&devices);
        // A direct path is bound to this Device's Access anchor; disconnecting
        // the Device closes every connection instance it registered.
        self.dispatcher.evict_device(device_id);
    }

    pub fn revoke_device(&self, device_id: &str) -> HubResult<()> {
        let binding = self.hub.authority().ok_or(HubError::NoAuthority)?;
        if binding.mode != ServiceMode::Standalone {
            return Err(HubError::RightDenied);
        }
        if self.hub.store().enqueue_owner_revocation(
            binding.authority.as_str(),
            device_id,
            crate::util::now_unix_ms(),
        )? {
            self.hub.notify_grant_revocation();
        }
        self.disconnect_device(device_id);
        Ok(())
    }

    pub fn decide_pairing(&self, claim_id: &str, approve: bool) -> HubResult<()> {
        let binding = self.hub.authority().ok_or(HubError::NoAuthority)?;
        if binding.mode != ServiceMode::Standalone {
            return Err(HubError::RightDenied);
        }
        if !self.hub.store().decide_standalone_claim(
            binding.authority.as_str(),
            claim_id,
            approve,
            crate::util::now_unix_ms(),
        )? {
            return Err(HubError::InvitationInvalid);
        }
        Ok(())
    }
}

impl HostRouter {
    pub(super) fn standalone_pairing(
        &self,
        request: &HostRequest,
        claim: &PairingClaim,
        phase: PairingPhase,
        now: i64,
    ) -> Option<HostResult> {
        let binding = self.hub.authority()?;
        if binding.mode != ServiceMode::Standalone || phase == PairingPhase::Hello {
            return None;
        }
        let store = self.hub.store();
        let authority = binding.authority.as_str();
        let pending = match store.standalone_claim(authority, &claim.claim_id) {
            Ok(Some(pending)) => pending,
            Ok(None) if phase == PairingPhase::Finish => return None,
            Ok(None) => {
                return Some(self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Expired,
                    "pairing claim unavailable",
                ))
            }
            Err(_) => {
                return Some(self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Internal,
                    "pairing unavailable",
                ))
            }
        };
        let bound =
            pending.device_id == claim.device_id && pending.auth_hash == claim.device_auth_hash;
        let proof = match phase {
            PairingPhase::Status | PairingPhase::Finish => {
                pending.token_hash == claim.token_hash
                    && pending.finish_hash == sha256_bytes(&claim.handshake_message)
            }
            PairingPhase::Authorize => {
                pending.token_hash == claim.token_hash
                    && pending.public_key == super::claim_public_key(claim)
            }
            PairingPhase::Commit => pending.public_key == super::claim_public_key(claim),
            _ => false,
        };
        if !bound || !proof {
            return Some(self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing candidate mismatch",
            ));
        }
        if pending.expires_at <= now {
            return Some(self.standalone_pairing_response(
                request,
                &pending,
                PairingClaimStatus::Expired,
            ));
        }
        if phase == PairingPhase::Commit
            || (pending.status == PairingClaimStatus::Committed && phase == PairingPhase::Status)
        {
            let generation = if phase == PairingPhase::Commit {
                i64::try_from(claim.grant_generation)
                    .ok()
                    .filter(|generation| *generation > 0)
            } else {
                Some(pending.grant_generation)
            };
            let Some(generation) = generation else {
                return Some(self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "invalid grant generation",
                ));
            };
            let outcome = store.commit_standalone_claim(authority, &pending, generation, now);
            return Some(match outcome {
                Ok(()) => self.standalone_pairing_response(
                    request,
                    &pending,
                    PairingClaimStatus::Committed,
                ),
                Err(HubError::Revoked) => self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::PairingCommittedUnavailable,
                    "pairing grant revoked",
                ),
                Err(error) => {
                    let (code, detail) = hub_error(error);
                    self.reply(request, OnlineStatus::Rejected, code, &detail)
                }
            });
        }
        if phase == PairingPhase::Authorize
            && !matches!(
                pending.status,
                PairingClaimStatus::ApprovedPendingCommit | PairingClaimStatus::Committed
            )
        {
            let code = if pending.status == PairingClaimStatus::Rejected {
                ErrorCode::ApprovalRejected
            } else {
                ErrorCode::PairingFenced
            };
            return Some(self.reply(
                request,
                OnlineStatus::Rejected,
                code,
                "pairing claim not approved",
            ));
        }
        Some(self.standalone_pairing_response(request, &pending, pending.status))
    }

    pub(super) fn standalone_pairing_response(
        &self,
        request: &HostRequest,
        claim: &StandaloneClaim,
        status: PairingClaimStatus,
    ) -> HostResult {
        let authorized = matches!(
            status,
            PairingClaimStatus::ApprovedPendingCommit | PairingClaimStatus::Committed
        );
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        result.result_body = PairingClaimResult {
            host_public_key: self.identity.authorization_public_key().to_vec(),
            host_pq_public_key: self.identity.pq_public_key().to_vec(),
            host_fingerprint: self.fingerprint(),
            device_id: claim.device_id.clone(),
            device_public_key: claim.public_key.get(..32).unwrap_or_default().to_vec(),
            device_pq_public_key: claim.public_key.get(32..).unwrap_or_default().to_vec(),
            device_auth_hash: claim.auth_hash.clone(),
            grant_id: if authorized {
                claim.grant_id.clone()
            } else {
                String::new()
            },
            authorized,
            status: status as i32,
            ..Default::default()
        }
        .encode_to_vec();
        result
    }

    pub(crate) async fn flush_owner_revocations(&self) {
        let (Some(access), Some(binding)) = (self.access(), self.hub.authority()) else {
            return;
        };
        let authority = binding.authority.as_str();
        let store = self.hub.store();
        let _ = store.prune_standalone_claims(authority, crate::util::now_unix_ms());
        for intent in store.owner_revocations(authority).unwrap_or_default() {
            if self
                .hub
                .authority()
                .is_none_or(|current| current.authority != binding.authority)
            {
                break;
            }
            // A new active grant may have re-paired the same device.
            if store
                .active_grant_for_device(authority, &intent.device_id)
                .is_ok_and(|grant| grant.is_none())
            {
                purge_device_attachments_with(
                    &self.hub,
                    &binding.authority,
                    Some(&access),
                    &self.identity,
                    &self.host_id,
                    &intent.device_id,
                    &self.verify_cache,
                )
                .await;
            }
            if access
                .revoke_device(
                    &self.host_id,
                    &intent.device_id,
                    &intent.grant_id,
                    intent.generation,
                    &self.identity,
                )
                .await
                .is_ok()
            {
                let _ = store.acknowledge_owner_revocation(authority, &intent.grant_id);
            }
        }
    }

    pub(super) fn persist_device_activity(&self, device_id: &str, now: i64) {
        if let Some(binding) = self.hub.authority() {
            let _ =
                self.hub
                    .store()
                    .note_device_activity(binding.authority.as_str(), device_id, now);
        }
    }
}
