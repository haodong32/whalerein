//! Bootstrap status and authenticated channel establishment.

use super::*;

impl HostRouter {
    pub(super) fn self_status(&self, request: &HostRequest) -> HostResult {
        use whalerein_proto::{SelfStatus, SelfStatusRequest};
        let denied = || {
            self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "self-status proof rejected",
            )
        };
        let Ok(frame) = SelfStatusRequest::decode(request.body.as_slice()) else {
            return denied();
        };
        if validate_id(IdKind::Device, &frame.device_id).is_err() || frame.grant_id.contains('|') {
            return denied();
        }
        if frame.grant_id.is_empty()
            || frame.grant_id.len() > 128
            || !(16..=64).contains(&frame.challenge.len())
            || DeviceId::parse(frame.device_id.clone()).is_err()
        {
            return denied();
        }

        let now = crate::util::now_unix_ms();
        let challenge = hex::encode(&frame.challenge);
        let pending_id = format!("self-status:{challenge}");
        let key = self
            .hub
            .authority()
            .and_then(|binding| {
                self.hub
                    .store()
                    .self_status_peer(
                        binding.authority.as_str(),
                        &frame.device_id,
                        &frame.grant_id,
                    )
                    .ok()
                    .flatten()
            })
            .and_then(|key| key.try_into().ok());

        let answer = if frame.finish {
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .remove(&pending_id);
            let Some(pending) = pending else {
                return denied();
            };
            if pending.expires_at_unix_ms <= now
                || pending.device != frame.device_id
                || pending.grant_id != frame.grant_id
            {
                return denied();
            }
            let Ok((session, payload)) = pending.handshake.finish(&frame.handshake_frame) else {
                return denied();
            };
            if !payload.is_empty()
                || key.as_ref() != Some(session.peer.as_bytes())
                || pending.device_key != *session.peer.as_bytes()
            {
                return denied();
            }
            let Some(binding) = self.hub.authority() else {
                return denied();
            };
            let Ok(Some(grant)) = self
                .hub
                .store()
                .grant_by_id(binding.authority.as_str(), &frame.grant_id)
            else {
                return denied();
            };
            if grant.device_id != frame.device_id {
                return denied();
            }
            let plaintext = SelfStatus {
                grant_id: frame.grant_id.clone(),
                challenge: frame.challenge.clone(),
                active: grant.revoked_at.is_none(),
                revoked_at_unix_ms: grant.revoked_at.unwrap_or_default(),
                ..Default::default()
            };
            let channel = SecureChannel::new(&challenge, session.keys);
            let Ok(result) = channel.seal_response(
                b"whalerein/v1/self-status/result",
                &plaintext.encode_to_vec(),
            ) else {
                return denied();
            };
            result.encode_to_vec()
        } else {
            if frame.handshake_frame.len() > 4096 {
                return denied();
            }
            let prologue = whalerein_crypto::self_status_prologue(
                &self.host_id,
                &frame.device_id,
                &frame.grant_id,
            );
            let Ok(hello) = IncomingHello::parse(&prologue, &frame.handshake_frame) else {
                return denied();
            };
            if hello.payload() != frame.challenge {
                return denied();
            }
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            pending.retain(|_, entry| entry.expires_at_unix_ms > now);
            if pending.len() >= MAX_PENDING_HANDSHAKES || pending.contains_key(&pending_id) {
                return denied();
            }
            let Ok((handshake, response)) =
                hello.respond(self.identity.signing(), &frame.challenge)
            else {
                return denied();
            };
            pending.insert(
                pending_id,
                Pending {
                    device: frame.device_id.clone(),
                    grant_id: frame.grant_id.clone(),
                    connection_ref: String::new(),
                    device_key: key.unwrap_or([0; HYBRID_PUBLIC_KEY_LEN]),
                    handshake,
                    expires_at_unix_ms: now + 15_000,
                    offline_epoch: self.channel_registry.offline_epoch(&frame.device_id),
                    // Self-status channels are not event channels.
                    catalog_changed_events: false,
                },
            );
            response
        };
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        result.result_body = SelfStatus {
            grant_id: frame.grant_id,
            challenge: frame.challenge,
            handshake_frame: answer,
            finish: frame.finish,
            ..Default::default()
        }
        .encode_to_vec();
        result
    }

    pub(super) async fn handshake(&self, request: HostRequest) -> HostResult {
        if self.revocations_pending() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::RevocationsPending,
                "revocation replay pending",
            );
        }
        if request.channel_id.is_empty() || request.device_id.is_empty() || request.body.is_empty()
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "handshake envelope incomplete",
            );
        }
        let device = match DeviceId::parse(request.device_id.clone()) {
            Ok(device) => device,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "device id invalid",
                )
            }
        };
        if self.device_revoked(&device, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "device revoked",
            );
        }
        let Some((peer_key, grant_id)) = self.hub.transport_peer(&device).ok().flatten() else {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "device has no active grant",
            );
        };
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&request.channel_id);
        let Some(pending) = pending else {
            return self
                .start_handshake(request, device, peer_key, grant_id)
                .await;
        };
        if pending.device != request.device_id
            || pending.grant_id != grant_id
            || pending.connection_ref != request.connection_ref
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "handshake identity changed",
            );
        }
        if pending.expires_at_unix_ms <= crate::util::now_unix_ms() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "handshake expired",
            );
        }
        let (session, payload) = match pending.handshake.finish(&request.body) {
            Ok(result) => result,
            Err(_) => {
                // Access redelivers a request until its reply is acknowledged.
                // A retransmitted HELLO must restart the pending handshake
                // instead of being decoded as a malformed FINISH.
                let prologue = channel_prologue(
                    &self.host_id,
                    request.device_id.as_str(),
                    &request.channel_id,
                );
                if IncomingHello::parse(&prologue, &request.body).is_ok() {
                    return self
                        .start_handshake(request, device, peer_key, grant_id)
                        .await;
                }
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    "handshake finish rejected",
                );
            }
        };
        if !payload.is_empty()
            || session.peer.as_bytes() != &pending.device_key
            || pending.device_key != peer_key
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "device key or payload mismatch",
            );
        }
        let channel = Arc::new(SecureChannel::new(request.channel_id.clone(), session.keys));
        let now = crate::util::now_unix_ms();
        self.prune(now);
        // Persist the generation this channel is actually installing before it
        // becomes usable. A stale revocation replay compares against this
        // value, so it must not be inferred from an older handshake.
        if !self.persist_installed_generation(&request.device_id, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Internal,
                "installed grant generation could not be persisted",
            );
        }
        // The registry owns replacement: a reused channel id replaces itself,
        // while idle sibling channels for the same Device are reclaimed and a
        // sibling with a live watch is left alone.
        let _pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.device_revoked(&device, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "device revoked",
            );
        }
        if let Err(error) = self.channel_registry.install_fenced(
            ChannelInstall {
                channel_id: request.channel_id.clone(),
                device: request.device_id.clone(),
                grant_id,
                secure: channel,
                catalog_changed_events: pending.catalog_changed_events,
            },
            now,
            pending.offline_epoch,
        ) {
            let (code, detail) = channel_error(error);
            self.record_diagnostic("channel_install_failed", ErrorLayer::Router, detail.clone());
            return self.reply(&request, OnlineStatus::Rejected, code, &detail);
        }
        self.persist_device_activity(&request.device_id, now);
        self.reply_empty(&request, OnlineStatus::Succeeded)
    }

    async fn start_handshake(
        &self,
        request: HostRequest,
        device: DeviceId,
        peer_key: [u8; HYBRID_PUBLIC_KEY_LEN],
        grant_id: String,
    ) -> HostResult {
        let now = crate::util::now_unix_ms();
        self.prune(now);
        {
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.len() >= MAX_PENDING_HANDSHAKES {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::RateLimited,
                    "too many pending handshakes",
                );
            }
        }
        if self.channel_registry.contains(&request.channel_id) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Conflict,
                "channel already installed",
            );
        }
        let prologue = channel_prologue(
            &self.host_id,
            request.device_id.as_str(),
            &request.channel_id,
        );
        let incoming = match IncomingHello::parse(&prologue, &request.body) {
            Ok(incoming) => incoming,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    "handshake hello rejected",
                )
            }
        };
        let hello = match ChannelHello::decode(incoming.payload()) {
            Ok(hello) => hello,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "hello is not a ChannelHello",
                )
            }
        };
        if hello.device_id != request.device_id || hello.host_id != self.host_id {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "hello identity mismatch",
            );
        }
        if hello.protocol_version != APPLICATION_PROTOCOL {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "application protocol mismatch",
            );
        }
        if hello.routing_version != ROUTING_VERSION {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "routing version mismatch",
            );
        }
        if hello.grant_id.is_empty() || hello.grant_id != grant_id {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "channel grant mismatch",
            );
        }
        let ready = ChannelReady {
            host_id: self.host_id.clone(),
            device_id: request.device_id.clone(),
            protocol_version: APPLICATION_PROTOCOL,
            capabilities: Some(host_capabilities()),
            host_nonce: hex::encode(crate::util::random_bytes(16)),
            receive: Some(whalerein_proto::ReceiveAdvertisement {
                profile: whalerein_proto::TransportProfile::Default as i32,
                budget: Some(whalerein_proto::TransportBudget {
                    packet_bytes: whalerein_proto::default_transport_profile_values().packet_bytes,
                    envelope_bytes: 16 * 1024 * 1024,
                    bulk_concurrency: 4,
                    reserved_bytes: 32 * 1024 * 1024,
                    transfer_timeout_ms: 120_000,
                }),
                connection_generation: next_receive_generation(),
                relay_version: relay_version(),
            }),
            grant_id: grant_id.clone(),
            routing_version: ROUTING_VERSION,
        };
        let (handshake, message) =
            match incoming.respond(self.identity.signing(), &ready.encode_to_vec()) {
                Ok(response) => response,
                Err(_) => {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Internal,
                        "handshake write failed",
                    )
                }
            };
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                request.channel_id.clone(),
                Pending {
                    device: device.as_str().to_string(),
                    connection_ref: request.connection_ref.clone(),
                    grant_id,
                    device_key: peer_key,
                    handshake,
                    expires_at_unix_ms: now + 60_000,
                    offline_epoch: self
                        .channel_registry
                        .offline_epoch(request.device_id.as_str()),
                    catalog_changed_events: hello.catalog_changed_events,
                },
            );
        let mut result = self.reply_empty(&request, OnlineStatus::Succeeded);
        result.result_body = message;
        result
    }
}
