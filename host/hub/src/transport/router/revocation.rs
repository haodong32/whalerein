use super::*;

impl HostRouter {
    pub(crate) fn revocation(&self, request: HostRequest) -> HostResult {
        // Revocation notices are authoritative. Decode before registering in
        // flight so a malformed frame cannot poison a replay batch.
        let notice = match whalerein_proto::RevocationNotice::decode(request.body.as_slice()) {
            Ok(notice) => notice,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "revocation notice invalid",
                )
            }
        };
        // Register before waiting for the apply lock. A final notice that wins
        // the lock while an earlier notice is queued still sees it in flight
        // and cannot open the gate.
        let ticket_epoch = self.revocation_gate.enter();
        let mut batch = self.revocation_gate.lock();
        let result = self.apply_revocation_notice(&request, &notice);
        let succeeded = result.status == OnlineStatus::Succeeded as i32;
        self.revocation_gate
            .record(&mut batch, ticket_epoch, notice.r#final, succeeded);
        drop(batch);
        // Only the last in-flight notice of a fully successful batch opens the
        // gate. A failed apply keeps it closed for an authoritative replay.
        if self.revocation_gate.leave() {
            self.set_revocations_pending(false);
        }
        result
    }

    /// Apply one decoded revocation notice while the caller holds the apply
    /// lock. Returns a rejected result on every persistence/revoke failure so
    /// the batch can never be considered complete.
    pub(crate) fn apply_revocation_notice(
        &self,
        request: &HostRequest,
        notice: &whalerein_proto::RevocationNotice,
    ) -> HostResult {
        // Record the Device and grant generation durably, revoke the active
        // Host grant, then drop the channels/watches bound to the listed
        // devices. A partial or failed apply keeps the revocation gate closed
        // so Access replays the authoritative list instead of trusting an ack.
        let authority = match self.hub.authority() {
            Some(binding) => binding.authority.as_str().to_string(),
            None => {
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unavailable,
                    "service authority is unavailable",
                )
            }
        };
        let now = crate::util::now_unix_ms();
        let revoked_at = if notice.revoked_at_unix_ms != 0 {
            notice.revoked_at_unix_ms
        } else {
            now
        };
        let store = self.hub.store();
        let mut seen = std::collections::HashSet::new();
        let mut revoked_devices: Vec<String> = Vec::new();
        for device in &notice.device_ids {
            if !seen.insert(device.as_str()) {
                continue;
            }
            // The notice names the grant generation being revoked. A notice
            // older than the generation this Host installed is a stale replay:
            // acknowledge it and keep its watermark, but never revoke the
            // repaired grant or tear down its peer/channel/watch.
            let generation = notice
                .grant_generations
                .get(device)
                .copied()
                .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
                .unwrap_or(0);
            let installed = match store.installed_generation(&authority, device) {
                Ok(installed) => installed,
                Err(_) => {
                    self.record_diagnostic(
                        "revocation_apply_failed",
                        ErrorLayer::Router,
                        "installed grant generation lookup failed",
                    );
                    return self.reply(
                        request,
                        OnlineStatus::Rejected,
                        ErrorCode::Internal,
                        "revocation could not be applied",
                    );
                }
            };
            let stale = installed.is_some_and(|installed| generation < installed);
            if !stale {
                let active = match store.active_grant_for_device(&authority, device) {
                    Ok(active) => active,
                    Err(_) => {
                        self.record_diagnostic(
                            "revocation_apply_failed",
                            ErrorLayer::Router,
                            "revocation store lookup failed",
                        );
                        return self.reply(
                            request,
                            OnlineStatus::Rejected,
                            ErrorCode::Internal,
                            "revocation could not be applied",
                        );
                    }
                };
                if let Some(grant) = active {
                    if let Err(error) = self.hub.revoke_grant(&grant.grant_id, "revocation_notice")
                    {
                        let (code, detail) = hub_error(error);
                        self.record_diagnostic(
                            "revocation_apply_failed",
                            ErrorLayer::Router,
                            detail.clone(),
                        );
                        return self.reply(request, OnlineStatus::Rejected, code, &detail);
                    }
                }
            }
            if store
                .record_revocation(
                    &authority,
                    device,
                    generation,
                    &notice.replay_id,
                    revoked_at,
                    now,
                )
                .is_err()
            {
                self.record_diagnostic(
                    "revocation_apply_failed",
                    ErrorLayer::Router,
                    "revocation could not be persisted",
                );
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Internal,
                    "revocation could not be applied",
                );
            }
            if stale {
                continue;
            }
            // A revoked Device keeps no Noise key even when no active grant
            // row remains to revoke.
            let _ = store.delete_transport_peer(&authority, device);
            revoked_devices.push(device.clone());
        }
        // Only generations actually revoked may lose their live transport
        // state. A stale replay leaves the repaired channel and watch intact.
        self.channel_registry.revoke_devices(&revoked_devices);
        self.waits.cancel_devices(&revoked_devices);
        self.forget_session_authorities_for(&revoked_devices);
        // A revoked Device must not keep a direct path either; its binding was
        // derived from the grant generation this notice just fenced.
        for device in &revoked_devices {
            self.dispatcher.evict_device(device);
        }
        // A revoked grant must not keep byte-bearing attachment objects
        // readable. Clean up out of band so the ack stays immediate.
        for device in &revoked_devices {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let hub = Arc::clone(&self.hub);
                let identity = self.identity.clone();
                let host_id = self.host_id.clone();
                let access = self.access();
                let verify_cache = Arc::clone(&self.verify_cache);
                let device = device.clone();
                runtime.spawn(async move {
                    let Some(binding) = hub.authority() else {
                        return;
                    };
                    purge_device_attachments_with(
                        &hub,
                        &binding.authority,
                        access.as_ref(),
                        &identity,
                        &host_id,
                        &device,
                        &verify_cache,
                    )
                    .await;
                });
            }
        }
        let ack = whalerein_proto::RevocationAck {
            replay_id: notice.replay_id.clone(),
            device_ids: notice.device_ids.clone(),
        };
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        result.result_body = ack.encode_to_vec();
        result
    }

    /// Drop every authenticated channel and its watches. A channel belongs to the
    /// WebSocket connection that carried its handshake, so a replacement
    /// connection must never revive an old observation.
    pub(crate) fn reset_connection(&self) {
        self.fence_connection();
        // The first connection owns no earlier route; every later connection
        // attempt is a reconnect for the same Cloud route. `run` resets before
        // each attempt, including retries after a failed connect, matching the
        // `whalerein_hub_cloud_reconnects_total` "reconnect attempts" metric.
        let route_ready = self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some();
        if route_ready {
            if let Some(metrics) = self.hub_metrics() {
                metrics.record_cloud_reconnect();
            }
        }
    }

    pub(crate) fn fence_connection(&self) {
        // A replacement WebSocket connection must not accept a handshake until
        // Access replays the authoritative revocations for the new connection.
        self.revocation_gate.reset();
        self.set_revocations_pending(true);
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        // Scoped authorities are staged per connection replay. A replacement
        // connection must not inherit permits staged for the old one.
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.waits.cancel_all();
        self.channel_registry.reset();
    }

    /// Reap expired handshakes and channels (and their watches). The WebSocket
    /// presence loop calls this so a disconnected Device's watch is released at
    /// channel expiry even when no later handshake arrives to prune it.
    pub(crate) fn prune_expired(&self) {
        self.prune(crate::util::now_unix_ms());
    }

    pub(crate) fn prune(&self, now: i64) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.retain(|_, entry| entry.expires_at_unix_ms > now);
        drop(pending);
        self.pairing_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, claim| claim.expires_at_unix_ms > now);
        self.completed_pairings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, claim| claim.expires_at_unix_ms > now);
        // A staged session authority is a short-lived permit. Reaping it here
        // (the presence loop calls this) prevents an expired session from
        // retaining authority until the process restarts.
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, authority| authority.expires_at_unix_ms > now);
        self.channel_registry.prune(now);
    }

    /// Drop staged authorities for devices whose sessions were revoked.
    pub(crate) fn forget_session_authorities_for(&self, devices: &[String]) {
        if devices.is_empty() {
            return;
        }
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, authority| !devices.iter().any(|device| device == &authority.device_id));
    }

    #[cfg(test)]
    pub(crate) fn session_authority_count(&self) -> usize {
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) fn channel_count(&self) -> usize {
        self.channel_registry.channel_count()
    }

    #[cfg(test)]
    pub(crate) fn active_watch_ids(&self) -> Vec<String> {
        self.channel_registry.active_watch_ids()
    }

    #[cfg(test)]
    pub(crate) fn has_channel(&self, channel_id: &str) -> bool {
        self.channel_registry.has_channel(channel_id)
    }

    #[cfg(test)]
    pub(crate) fn channel_state_for_test(
        &self,
        channel_id: &str,
    ) -> Option<crate::runtime::channel::ChannelState> {
        self.channel_registry.channel_state(channel_id)
    }

    #[cfg(test)]
    pub(crate) fn close_channel_for_test(&self, channel_id: &str) {
        self.channel_registry.close_channel(channel_id);
    }

    #[cfg(test)]
    pub(crate) fn expire_channel_for_test(&self, channel_id: &str) {
        self.channel_registry
            .expire_channel_for_test(channel_id, crate::util::now_unix_ms());
    }

    pub(crate) fn reply(
        &self,
        request: &HostRequest,
        status: OnlineStatus,
        code: ErrorCode,
        message: &str,
    ) -> HostResult {
        HostResult {
            request_id: request.request_id.clone(),
            host_id: self.host_id.clone(),
            device_id: request.device_id.clone(),
            status: status as i32,
            command_id: request.command_id.clone(),
            payload_digest: request.payload_digest.clone(),
            result_body: Vec::new(),
            error_code: code as i32,
            trace_id: request.trace_id.clone(),
            error_message: message.to_string(),
            completed_at_unix_ms: crate::util::now_unix_ms(),
            protocol_version: APPLICATION_PROTOCOL,
            channel_id: request.channel_id.clone(),
            relay_version: relay_version(),
            result_reference: None,
        }
    }

    pub(crate) fn reply_empty(&self, request: &HostRequest, status: OnlineStatus) -> HostResult {
        self.reply(request, status, ErrorCode::Unspecified, "")
    }
}
