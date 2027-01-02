//! Pairing claims and durable owner decisions.

use super::*;

impl HostRouter {
    /// Bind the single invitation the local Pairing window is currently showing.
    ///
    /// `token_hash` is the lowercase hex SHA-256 of the Access invitation token,
    /// which is exactly the value Access forwards as the claim's `token_hash`.
    /// `None` invalidates the invitation: a closed or cancelled window must admit
    /// no new claim.
    pub fn set_active_pairing_token(&self, token_hash: Option<String>) {
        *self
            .active_pairing_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            token_hash.map(|value| value.to_ascii_lowercase());
    }

    #[cfg(feature = "test-support")]
    pub fn active_pairing_token(&self) -> Option<String> {
        self.active_pairing_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Install (or clear) the local owner notification for a claim this Host
    /// admitted without a manual approval.
    pub fn set_pairing_completion_hook(&self, hook: Option<PairingCompletionHook>) {
        *self
            .pairing_completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// Consume the active invitation when it matches `token_hash`.
    ///
    /// An invitation is single use: the match and the clear happen under one
    /// lock, so two FINISH requests can never both be admitted from one window.
    fn take_matching_pairing_token(&self, token_hash: &str) -> bool {
        let mut active = self
            .active_pairing_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = active
            .as_deref()
            .is_some_and(|active| active.eq_ignore_ascii_case(token_hash));
        if matches {
            *active = None;
        }
        matches
    }

    /// Whether a local owner UI owns claim admission.
    ///
    /// The desktop shell installs [`Self::set_pairing_completion_hook`] with its
    /// Pairing window, which switches admission to the displayed invitation. An
    /// embedded relay (integration harness, CLI host) leaves it unset and keeps
    /// the manual owner-decision API.
    fn owner_window_attached(&self) -> bool {
        self.pairing_completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    fn notify_pairing_completion(&self, completion: StandalonePairingCompletion) {
        let hook = self
            .pairing_completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(completion);
        }
    }

    pub(super) async fn pairing(&self, request: HostRequest) -> HostResult {
        use whalerein_proto::{
            PairingClaim, PairingClaimResult, PairingClaimStatus, PairingHello, PairingHelloReply,
            PairingPhase,
        };
        if self.revocations_pending() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::RevocationsPending,
                "revocation replay pending",
            );
        }
        let claim = match PairingClaim::decode(request.body.as_slice()) {
            Ok(claim) => claim,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "pairing claim invalid",
                )
            }
        };
        let phase = PairingPhase::try_from(claim.phase).unwrap_or(PairingPhase::Unspecified);
        let now = crate::util::now_unix_ms();
        if claim.expires_at_unix_ms != 0 && claim.expires_at_unix_ms < now {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "pairing claim expired",
            );
        }
        let token_required = matches!(phase, PairingPhase::Hello | PairingPhase::Finish);
        if validate_id(IdKind::Claim, &claim.claim_id).is_err()
            || validate_id(IdKind::Device, &claim.device_id).is_err()
            || claim.token_hash.contains('|')
            || (token_required && claim.token_hash.is_empty())
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "pairing claim incomplete",
            );
        }
        if let Some(result) = self.standalone_pairing(&request, &claim, phase, now) {
            return result;
        }
        // COMMIT is the only phase that names the grant generation Access is
        // activating. Earlier phases carry no generation and create no grant,
        // and Access has already fenced its own revoked devices there.
        if matches!(phase, PairingPhase::Commit) {
            if let Ok(device) = DeviceId::parse(claim.device_id.clone()) {
                if self.device_revoked(&device, claim.grant_generation) {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "device revoked",
                    );
                }
            }
        }
        match phase {
            PairingPhase::Hello => {
                if self
                    .pairing_pending
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .len()
                    >= MAX_PENDING_HANDSHAKES
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::RateLimited,
                        "too many pending handshakes",
                    );
                }
                if claim.handshake_message.is_empty() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "pairing hello missing",
                    );
                }
                let prologue = crate::transport::crypto::pairing_prologue(
                    &self.host_id,
                    &claim.token_hash,
                    &claim.claim_id,
                );
                let incoming = match IncomingHello::parse(&prologue, &claim.handshake_message) {
                    Ok(incoming) => incoming,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Unauthorized,
                            "pairing hello rejected",
                        )
                    }
                };
                let hello = match PairingHello::decode(incoming.payload()) {
                    Ok(hello) => hello,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::InvalidArgument,
                            "pairing hello invalid",
                        )
                    }
                };
                if hello.device_id != claim.device_id
                    || hello.host_id != self.host_id
                    || hello.protocol_version != APPLICATION_PROTOCOL
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "pairing identity mismatch",
                    );
                }
                let reply = PairingHelloReply {
                    host_id: self.host_id.clone(),
                    device_id: claim.device_id.clone(),
                    protocol_version: APPLICATION_PROTOCOL,
                    capabilities: Some(host_capabilities()),
                    host_nonce: hex::encode(crate::util::random_bytes(16)),
                };
                let (handshake, message) =
                    match incoming.respond(self.identity.signing(), &reply.encode_to_vec()) {
                        Ok(response) => response,
                        Err(_) => {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::Internal,
                                "pairing reply failed",
                            )
                        }
                    };
                self.pairing_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        claim.claim_id.clone(),
                        PairingPending {
                            device: claim.device_id.clone(),
                            device_public_key: claim_public_key(&claim),
                            handshake,
                            display_name: hello.display_name,
                            platform: hello.os,
                            token_hash: claim.token_hash.clone(),
                            expires_at_unix_ms: if claim.expires_at_unix_ms == 0 {
                                now + 120_000
                            } else {
                                claim.expires_at_unix_ms
                            },
                        },
                    );
                let result = PairingClaimResult {
                    handshake_message: message,
                    host_public_key: self.identity.authorization_public_key().to_vec(),
                    host_pq_public_key: self.identity.pq_public_key().to_vec(),
                    host_fingerprint: self.fingerprint(),
                    device_id: claim.device_id,
                    device_public_key: claim.device_public_key,
                    device_pq_public_key: claim.device_pq_public_key,
                    authorized: false,
                    device_auth_hash: Vec::new(),
                    grant_id: String::new(),
                    status: PairingClaimStatus::Unspecified as i32,
                };
                let mut result_host = self.reply_empty(&request, OnlineStatus::Succeeded);
                result_host.result_body = result.encode_to_vec();
                result_host
            }
            PairingPhase::Finish => {
                if claim.handshake_message.is_empty() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "pairing finish missing",
                    );
                }
                let pending = self
                    .pairing_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&claim.claim_id);
                let Some(pending) = pending else {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing claim is not pending",
                    );
                };
                if pending.device != claim.device_id
                    || pending.token_hash != claim.token_hash
                    || (pending.expires_at_unix_ms != 0 && pending.expires_at_unix_ms < now)
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing claim changed",
                    );
                }
                let (session, payload) = match pending.handshake.finish(&claim.handshake_message) {
                    Ok(finish) => finish,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Unauthorized,
                            "pairing finish rejected",
                        )
                    }
                };
                let finish = match PairingFinish::decode(payload.as_slice()) {
                    Ok(finish) => finish,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::InvalidArgument,
                            "pairing finish invalid",
                        )
                    }
                };
                if finish.device_id != claim.device_id || finish.host_id != self.host_id {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "pairing identity mismatch",
                    );
                }
                if finish.host_fingerprint != self.fingerprint() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "host fingerprint not confirmed",
                    );
                }
                if claim.device_auth_hash.len() != 32
                    || claim.device_auth_hash.as_slice() != finish.device_auth_hash.as_slice()
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing credential binding mismatch",
                    );
                }
                let remote = session.peer.as_bytes();
                if !pending.device_public_key.is_empty()
                    && remote.as_slice() != pending.device_public_key.as_slice()
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "pairing key mismatch",
                    );
                }
                if DeviceId::parse(claim.device_id.clone()).is_err() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "device id invalid",
                    );
                }
                if let Some(binding) = self
                    .hub
                    .authority()
                    .filter(|binding| binding.mode == ServiceMode::Standalone)
                {
                    use crate::store::presence::{device_metadata, StandaloneClaim};
                    if claim.device_auth_hash.len() != 32 {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Unauthorized,
                            "pairing credential binding required",
                        );
                    }
                    let store = self.hub.store();
                    match store
                        .active_grant_for_device(binding.authority.as_str(), &claim.device_id)
                    {
                        Ok(None) => {}
                        Ok(Some(_)) => {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::PairingFenced,
                                "an active grant already authorizes this device",
                            );
                        }
                        Err(_) => {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::Internal,
                                "pairing unavailable",
                            );
                        }
                    }
                    let (display_name, platform) =
                        device_metadata(&claim.device_id, &pending.display_name, &pending.platform);
                    let intent = StandaloneClaim {
                        claim_id: claim.claim_id.clone(),
                        device_id: claim.device_id.clone(),
                        public_key: remote.to_vec(),
                        auth_hash: finish.device_auth_hash,
                        finish_hash: sha256_bytes(&claim.handshake_message).to_vec(),
                        token_hash: pending.token_hash,
                        display_name,
                        platform,
                        expires_at: if claim.expires_at_unix_ms > 0 {
                            claim.expires_at_unix_ms.min(pending.expires_at_unix_ms)
                        } else {
                            pending.expires_at_unix_ms
                        },
                        status: PairingClaimStatus::PendingApproval,
                        grant_id: String::new(),
                        grant_generation: 0,
                    };
                    if self.owner_window_attached() {
                        // The desktop Pairing window is the whole proof of
                        // consent: the owner is displaying exactly one
                        // invitation, so a FINISH that names any other one —
                        // window already closed, newer invitation, kept QR —
                        // is fenced before it can stage a claim nobody is
                        // looking at. Consuming the value in the same step
                        // keeps the invitation single use.
                        if !self.take_matching_pairing_token(&intent.token_hash) {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::PairingFenced,
                                "pairing invitation is not active",
                            );
                        }
                        let approved = StandaloneClaim {
                            status: PairingClaimStatus::ApprovedPendingCommit,
                            grant_id: crate::util::random_hex(16),
                            ..intent
                        };
                        return match store.stage_auto_approved_standalone_claim(
                            binding.authority.as_str(),
                            &approved,
                            now,
                        ) {
                            Ok(true) => {
                                self.notify_pairing_completion(StandalonePairingCompletion {
                                    device_id: approved.device_id.clone(),
                                    display_name: approved.display_name.clone(),
                                });
                                self.standalone_pairing_response(
                                    &request,
                                    &approved,
                                    approved.status,
                                )
                            }
                            Ok(false) => self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::PairingFenced,
                                "pairing invitation already claimed",
                            ),
                            Err(_) => self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::Internal,
                                "pairing unavailable",
                            ),
                        };
                    }
                    // An embedded relay without an owner UI keeps the manual
                    // owner-decision API: stage the claim for `decide_pairing`.
                    return match store.stage_standalone_claim(binding.authority.as_str(), &intent) {
                        Ok(true) => {
                            self.standalone_pairing_response(&request, &intent, intent.status)
                        }
                        Ok(false) => self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::PairingFenced,
                            "pairing invitation already claimed",
                        ),
                        Err(_) => self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Internal,
                            "pairing unavailable",
                        ),
                    };
                }
                self.completed_pairings
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        claim.claim_id.clone(),
                        CompletedPairing {
                            device: claim.device_id.clone(),
                            device_public_key: remote.to_vec(),
                            device_auth_hash: finish.device_auth_hash.clone(),
                            display_name: pending.display_name,
                            platform: pending.platform,
                            token_hash: pending.token_hash,
                            expires_at_unix_ms: if claim.expires_at_unix_ms == 0 {
                                now + 120_000
                            } else {
                                claim.expires_at_unix_ms
                            },
                        },
                    );
                let result = PairingClaimResult {
                    handshake_message: Vec::new(),
                    host_public_key: self.identity.authorization_public_key().to_vec(),
                    host_pq_public_key: self.identity.pq_public_key().to_vec(),
                    host_fingerprint: self.fingerprint(),
                    device_id: claim.device_id,
                    device_public_key: session.peer.ed25519().to_vec(),
                    device_pq_public_key: session.peer.ml_dsa65().to_vec(),
                    authorized: false,
                    device_auth_hash: finish.device_auth_hash,
                    grant_id: String::new(),
                    status: PairingClaimStatus::Unspecified as i32,
                };
                let mut result_host = self.reply_empty(&request, OnlineStatus::Succeeded);
                result_host.result_body = result.encode_to_vec();
                result_host
            }
            PairingPhase::Authorize => self.pairing_authorize(&request, &claim, now),
            PairingPhase::Commit => self.pairing_commit(&request, &claim, now),
            _ => self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::UnsupportedCapability,
                "pairing phase is not served here",
            ),
        }
    }

    fn pairing_authorize(
        &self,
        request: &HostRequest,
        claim: &whalerein_proto::PairingClaim,
        now: i64,
    ) -> HostResult {
        let completed = self
            .completed_pairings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&claim.claim_id)
            .map(|completed| CompletedPairing {
                device: completed.device.clone(),
                device_public_key: completed.device_public_key.clone(),
                device_auth_hash: completed.device_auth_hash.clone(),
                display_name: completed.display_name.clone(),
                platform: completed.platform.clone(),
                token_hash: completed.token_hash.clone(),
                expires_at_unix_ms: completed.expires_at_unix_ms,
            });
        let Some(completed) = completed else {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing not finished",
            );
        };
        if completed.device != claim.device_id
            || (!claim.token_hash.is_empty() && completed.token_hash != claim.token_hash)
            || (completed.expires_at_unix_ms != 0 && completed.expires_at_unix_ms < now)
            || claim_public_key(claim) != completed.device_public_key
        {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing candidate mismatch",
            );
        }
        let result = whalerein_proto::PairingClaimResult {
            device_id: completed.device,
            device_public_key: completed.device_public_key[..32].to_vec(),
            device_pq_public_key: completed.device_public_key[32..].to_vec(),
            authorized: true,
            ..Default::default()
        };
        let mut host = self.reply_empty(request, OnlineStatus::Succeeded);
        host.result_body = result.encode_to_vec();
        host
    }

    fn pairing_commit(
        &self,
        request: &HostRequest,
        claim: &whalerein_proto::PairingClaim,
        now: i64,
    ) -> HostResult {
        let completed = self
            .completed_pairings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&claim.claim_id)
            .map(|completed| CompletedPairing {
                device: completed.device.clone(),
                device_public_key: completed.device_public_key.clone(),
                device_auth_hash: completed.device_auth_hash.clone(),
                display_name: completed.display_name.clone(),
                platform: completed.platform.clone(),
                token_hash: completed.token_hash.clone(),
                expires_at_unix_ms: completed.expires_at_unix_ms,
            });
        let Some(completed) = completed else {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing not finished",
            );
        };
        if completed.device != claim.device_id
            || (!claim.token_hash.is_empty() && completed.token_hash != claim.token_hash)
            || (completed.expires_at_unix_ms != 0 && completed.expires_at_unix_ms < now)
            || claim_public_key(claim) != completed.device_public_key
        {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing candidate mismatch",
            );
        }
        let device = match DeviceId::parse(claim.device_id.clone()) {
            Ok(device) => device,
            Err(_) => {
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "device id invalid",
                )
            }
        };
        let key: [u8; HYBRID_PUBLIC_KEY_LEN] =
            match completed.device_public_key.as_slice().try_into() {
                Ok(key) => key,
                Err(_) => {
                    return self.reply(
                        request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing key invalid",
                    )
                }
            };
        let cloud = self.hub.service_status().mode == Some(crate::ServiceMode::Cloud);
        let admitted = if cloud {
            self.hub.admit_cloud_paired(&device, &key)
        } else {
            self.hub.admit_paired_device(&device, &key)
        };
        let grant = match admitted {
            Ok(grant) => grant,
            Err(error) => {
                let (code, detail) = hub_error(error);
                return self.reply(request, OnlineStatus::Rejected, code, &detail);
            }
        };
        if let Some(binding) = self.hub.authority() {
            let name = if claim.display_name.is_empty() {
                &completed.display_name
            } else {
                &claim.display_name
            };
            let platform = if claim.platform.is_empty() {
                &completed.platform
            } else {
                &claim.platform
            };
            let (name, platform) =
                crate::store::presence::device_metadata(&claim.device_id, name, platform);
            if self
                .hub
                .store()
                .set_grant_metadata(
                    binding.authority.as_str(),
                    &grant.grant_id,
                    &name,
                    &platform,
                )
                .is_err()
            {
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Internal,
                    "grant metadata unavailable",
                );
            }
        }
        // COMMIT is the pairing phase that names the grant generation Access
        // is activating. Persist it with the grant so a later stale notice
        // cannot revoke this repaired generation.
        if !self.persist_installed_generation(device.as_str(), claim.grant_generation) {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Internal,
                "installed grant generation could not be persisted",
            );
        }
        self.completed_pairings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&claim.claim_id);
        let result = whalerein_proto::PairingClaimResult {
            host_public_key: self.identity.authorization_public_key().to_vec(),
            host_pq_public_key: self.identity.pq_public_key().to_vec(),
            host_fingerprint: self.fingerprint(),
            device_id: completed.device,
            device_public_key: completed.device_public_key[..32].to_vec(),
            device_pq_public_key: completed.device_public_key[32..].to_vec(),
            authorized: true,
            device_auth_hash: completed.device_auth_hash,
            grant_id: grant.grant_id,
            handshake_message: Vec::new(),
            status: whalerein_proto::PairingClaimStatus::Committed as i32,
        };
        let mut host = self.reply_empty(request, OnlineStatus::Succeeded);
        host.result_body = result.encode_to_vec();
        host
    }
}
