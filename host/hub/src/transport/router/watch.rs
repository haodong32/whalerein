//! Remote watch registration, routing and replacement.

use super::*;

#[cfg(feature = "test-support")]
#[derive(Default)]
pub(super) struct FixtureFrameDrop {
    session: Mutex<Option<String>>,
    dropped: AtomicU64,
}

#[cfg(feature = "test-support")]
impl FixtureFrameDrop {
    fn arm(&self, session: String) {
        *self.session.lock().unwrap() = Some(session);
    }

    pub(super) fn consume(&self, session: &str) -> bool {
        let mut armed = self.session.lock().unwrap();
        if armed.as_deref() != Some(session) {
            return false;
        }
        armed.take();
        self.dropped.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(feature = "test-support")]
#[derive(Default)]
pub(crate) struct FixtureWatchDrops {
    pub(super) history: FixtureFrameDrop,
    pub(super) delta: FixtureFrameDrop,
}

impl HostRouter {
    #[cfg(feature = "test-support")]
    pub fn fixture_drop_assistant_history(&self, session: String) {
        self.fixture_watch_drops.history.arm(session);
    }

    #[cfg(feature = "test-support")]
    pub fn fixture_dropped_assistant_history(&self) -> u64 {
        self.fixture_watch_drops.history.count()
    }

    #[cfg(feature = "test-support")]
    pub fn fixture_drop_live_delta(&self, session: String) {
        self.fixture_watch_drops.delta.arm(session);
    }

    #[cfg(feature = "test-support")]
    pub fn fixture_dropped_live_deltas(&self) -> u64 {
        self.fixture_watch_drops.delta.count()
    }

    /// Observe published history positions without exporting event contents.
    #[cfg(feature = "test-support")]
    pub fn fixture_active_watch_heads(&self) -> Vec<(String, Option<String>)> {
        let (_, watches) = self.channel_summaries();
        watches
            .into_iter()
            .map(|entry| {
                let head = self.channel_registry.watch_history_head(&entry.id);
                (entry.id, head)
            })
            .collect()
    }

    pub(super) async fn watch_session(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        watch: whalerein_proto::WatchSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        if self.revocations_pending() {
            return Err((
                ErrorCode::RevocationsPending,
                "revocation replay pending".into(),
            ));
        }
        if self.device_revoked(device, request.grant_generation) {
            return Err((ErrorCode::Forbidden, "device revoked".into()));
        }
        let session = PublicSessionId::from_hex(&watch.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        // A replacement watch owns the Device session. Release the superseded
        // entry before acquiring another permit so a client that disappeared
        // cannot leave a stale watch behind. If the replacement aborts, the
        // prepared count is rolled back so the next successful watch never
        // reports a replacement that did not happen.
        let superseded = self
            .channel_registry
            .prepare_watch(&request.device_id, session.as_str());
        let outcome = self
            .watch_session_prepared(request, device, &session, watch, superseded)
            .await;
        if outcome.is_err() {
            self.channel_registry.abort_prepared_watch(
                &request.device_id,
                session.as_str(),
                superseded,
            );
        }
        outcome
    }

    async fn watch_session_prepared(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        session: &PublicSessionId,
        watch: whalerein_proto::WatchSession,
        prepared: usize,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let (channel, outbox) = {
            let channel = self
                .channel_registry
                .channel_for_watch(&request.channel_id, &request.device_id)
                .map_err(|error| {
                    let (code, detail) = channel_error(error);
                    self.record_diagnostic(
                        "watch_channel_rejected",
                        ErrorLayer::Router,
                        detail.clone(),
                    );
                    (code, detail)
                })?;
            let outbox = self.outbox().ok_or((
                ErrorCode::Unavailable,
                "event transport is not ready".into(),
            ))?;
            (channel, outbox)
        };
        let handle = {
            let mut attempts = 0u8;
            loop {
                match self.hub.watch(device, session).await {
                    Ok(handle) => break handle,
                    Err(crate::HubError::Busy) if attempts < 100 => {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    Err(error) => return Err(hub_error(error)),
                }
            }
        };
        let watch_id = hex::encode(crate::util::random_bytes(16));
        let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
        let key = whalerein_proto::SessionKey {
            host_id: self.host_id.clone(),
            session_id: session.as_str().to_string(),
        };
        let run_phase = self.session_run_phase(device, session).await;
        let state = whalerein_proto::SessionState {
            session: Some(key.clone()),
            live_epoch: format!("watch:{watch_id}"),
            revision: 0,
            history_head: handle
                .baseline
                .as_ref()
                .map_or_else(|| "history-start".into(), |cut| cut.0.clone()),
            run_phase,
            questions: None,
            projection_id: WATCH_PROJECTION.into(),
        };
        // Re-check the channel while installing the entry. A reconnect may
        // have replaced this channel while the Hub watch was starting; the
        // registry checks the same state under the lock it inserts into, so a
        // dead connection can never gain a live watch.
        if let Ok(agent) = self
            .hub
            .session_instance(&request.device_id, session.as_str())
        {
            self.channel_registry
                .associate_session(&request.channel_id, session.as_str(), agent);
        }
        let replaced = self
            .channel_registry
            .install_watch(
                watch_id.clone(),
                &request.channel_id,
                &request.device_id,
                session.as_str(),
                crate::util::now_unix_ms(),
                run_phase,
                cancel,
            )
            .map_err(|error| {
                let (code, detail) = channel_error(error);
                self.record_diagnostic("watch_install_failed", ErrorLayer::Router, detail.clone());
                (code, detail)
            })?;
        // Count only an installed replacement, not a preparation that later
        // aborted or was pruned.
        self.record_watch_replacements(prepared + replaced);
        if let Some(cut) = handle.baseline {
            self.channel_registry.note_watch_history(&watch_id, cut.0);
        }
        let question_interest = watch
            .interests
            .as_ref()
            .is_some_and(|interests| interests.questions);
        if question_interest {
            self.channel_registry.set_watch_question_interest(&watch_id);
        }
        let context = WatchContext {
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::clone(&self.fixture_watch_drops),
            hub: Arc::clone(&self.hub),
            device: device.clone(),
            registry: Arc::clone(&self.channel_registry),
            outbox,
            channel,
            host_id: self.host_id.clone(),
            device_id: request.device_id.clone(),
            watch_id: watch_id.clone(),
            session: key,
            public_session: session.clone(),
            identity: self.identity.clone(),
            authority: self
                .hub
                .authority()
                .map(|binding| binding.authority.as_str().to_string())
                .unwrap_or_default(),
            instance: self
                .hub
                .session_instance(&request.device_id, session.as_str())
                .unwrap_or_default(),
            session_authorities: Arc::clone(&self.session_authorities),
        };
        let registry = Arc::clone(&self.channel_registry);
        let cleanup_id = watch_id.clone();
        tokio::spawn(async move {
            run_watch(handle.events, cancel_rx, context).await;
            // A watch whose source closed (withdrawn session, adapter drop)
            // removes itself so `CheckVersions` cannot observe a dead watch.
            registry.remove_watch(&cleanup_id, None);
        });
        let questions = if question_interest {
            Some(self.question_descriptor(device, session).await)
        } else {
            None
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::WatchReady(
                whalerein_proto::WatchReady {
                    watch_id,
                    state: Some(state),
                    lease_ms: 60_000,
                    questions,
                },
            )),
            ..Default::default()
        })
    }

    pub(super) async fn check_versions(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        check: whalerein_proto::CheckVersions,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&check.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let watch = self.channel_registry.watch_for(
            &request.device_id,
            &request.channel_id,
            session.as_str(),
        );
        let Some(watch_id) = watch else {
            // A Host restart loses observations but keeps sessions. Certify
            // that this device still has access before asking it to reattach.
            self.hub
                .check_watch_access(device, &session)
                .map_err(hub_error)?;
            return Err((ErrorCode::Expired, "watch is not active".into()));
        };
        let questions = if self.channel_registry.watch_question_interest(&watch_id) {
            let descriptor = self.question_descriptor(device, &session).await;
            if self
                .channel_registry
                .watch_for(&request.device_id, &request.channel_id, session.as_str())
                .as_ref()
                != Some(&watch_id)
            {
                return Err((ErrorCode::Expired, "watch was replaced".into()));
            }
            Some(descriptor)
        } else {
            None
        };
        // One authoritative snapshot: the registry stores the last emitted
        // `(revision, run phase)` pair, written together under the lock that
        // advances the revision (`RunPhaseChanged` in `helpers.rs` and the
        // initial pair installed above). Reading both in one call means the
        // response never pairs a revision with another transition's phase, and
        // the adapter no longer has to be sampled (its own read could be stale
        // or race the event stream).
        let Some((revision, run_phase)) = self.channel_registry.watch_state_snapshot(&watch_id)
        else {
            // The watch was released between the lookup above and the snapshot
            // read. Treat it like any other no-longer-active watch.
            return Err((ErrorCode::Expired, "watch is not active".into()));
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::VersionChecks(
                whalerein_proto::VersionChecks {
                    checks: vec![whalerein_proto::VersionCheck {
                        watch_id: watch_id.clone(),
                        revision,
                        run_phase,
                        live_epoch: format!("watch:{watch_id}"),
                        history_head: self
                            .channel_registry
                            .watch_history_head(&watch_id)
                            .unwrap_or_else(|| "history-end".into()),
                        projection_id: WATCH_PROJECTION.into(),
                        questions,
                    }],
                },
            )),
            ..Default::default()
        })
    }

    async fn session_run_phase(&self, device: &DeviceId, session: &PublicSessionId) -> i32 {
        match self.hub.session_run_phase(device, session).await {
            Ok(true) => whalerein_proto::RunPhase::Running as i32,
            Ok(false) | Err(_) => whalerein_proto::RunPhase::Idle as i32,
        }
    }

    pub(super) fn unwatch_session(
        &self,
        request: &HostRequest,
        unwatch: &whalerein_proto::UnwatchSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        // Unwatch is scoped to the authenticated Device. A watch id minted for
        // another Device (or already replaced) is ignored, not removed. It
        // shares the one removal path so cancellation cannot drift from
        // replacement and channel close.
        self.channel_registry
            .remove_watch(&unwatch.watch_id, Some(&request.device_id));
        Ok(ResponsePayload::default())
    }
}
