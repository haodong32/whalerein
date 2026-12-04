use super::*;

#[uniffi::export]
impl MobileCore {
    /// Start observing one Host-qualified session with Conversation and
    /// Questions interests on one Core observation.
    ///
    /// Replaces an existing watch; updates from a replaced watch are dropped.
    /// Pairing and command events are not scoped to the watch and survive.
    /// Returns the generation carried by this watch's events through `pollEvents`.
    pub fn start_watch(
        &self,
        host_id: String,
        session_id: String,
        baseline: WatchHistoryBaseline,
    ) -> Result<u64, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = SessionKey {
            host_id: host_id.clone(),
            session_id: session_id.clone(),
        };
        let interests = match baseline {
            WatchHistoryBaseline::Complete => ObservationInterests::both(),
            WatchHistoryBaseline::Recent {
                max_messages,
                max_bytes,
            } => ObservationInterests::paged_conversation(max_messages, max_bytes),
        };
        let (scope, previous) = {
            let mut state = self.lock_watch();
            let generation = self.next_watch_generation();
            state.generation = generation;
            state.host_id = host_id.clone();
            state.session_id = session_id.clone();
            state.active = true;
            let scope = WatchEventScope::pending(generation, host_id.clone(), session_id.clone());
            self.events.begin_watch(&scope);
            let previous = (state.watch.take(), state.watch_stopped.take());
            (scope, previous)
        };
        let generation = scope.generation;
        if let Some(abort) = previous.0 {
            abort.abort();
        }
        // Wait briefly for the replaced Core observation to release its profile
        // lease and one-observation slot before attaching the replacement.
        if let Some(stopped) = previous.1 {
            let _ = stopped.recv_timeout(Duration::from_secs(2));
        }

        let mut state = self.lock_watch();
        if state.generation != generation
            || self.watch_generation.load(Ordering::SeqCst) != generation
        {
            return Ok(generation);
        }

        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let core = self.core.clone();
        let events = self.events.clone();
        let generations = self.watch_generation.clone();
        let watch_state = self.watch.clone();
        let mut producer_scope = scope;
        let task_cancellation = Cancellation::new();
        let task = self.runtime.handle.spawn(async move {
            let _stopped = WatchStopSignal(Some(stopped_tx));
            let mut observation = core
                .observe_session(&key, interests, task_cancellation)
                .await;
            // A replacement aborts the old task asynchronously. Retry the
            // attach for a bounded window instead of surfacing a spurious
            // conflict to the caller.
            let mut attempts = 0;
            while matches!(observation, Err(ref error) if error.code() == "conflict")
                && attempts < 40
                && generations.load(Ordering::SeqCst) == generation
            {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(25)).await;
                observation = core
                    .observe_session(&key, interests, Cancellation::new())
                    .await;
            }
            let result = match observation {
                Ok(mut observation) => {
                    producer_scope =
                        producer_scope.with_observation(observation.observation_id().to_owned());
                    if !events.attach_watch(&producer_scope) {
                        observation.close().await;
                        return;
                    }
                    let mut seen_approvals = None;
                    while generations.load(Ordering::SeqCst) == generation {
                        let Some(event) = observation.next_event().await else {
                            break;
                        };
                        if event.session != key
                            || event.observation_id != observation.observation_id()
                            || event.generation != observation.generation()
                        {
                            continue;
                        }
                        match event.payload {
                            SessionEventPayload::Conversation(update) => {
                                for event in convert_update(&update, &mut seen_approvals) {
                                    events.push_watch(&producer_scope, event);
                                }
                            }
                            SessionEventPayload::Questions(view) => {
                                events.push_watch(
                                    &producer_scope,
                                    ConversationEvent::Questions {
                                        view: bounded_question_view(questions_view(&view)),
                                    },
                                );
                            }
                            SessionEventPayload::HistorySnapshot(snapshot) => {
                                let continuity = match snapshot.continuity {
                                    HistoryContinuity::Continuous => {
                                        HistoryContinuityView::Continuous
                                    }
                                    HistoryContinuity::Replacement => {
                                        HistoryContinuityView::Replacement
                                    }
                                };
                                events.push_watch(
                                    &producer_scope,
                                    ConversationEvent::HistorySnapshot {
                                        page: HistoryPageView::from(&snapshot.page),
                                        continuity,
                                    },
                                );
                            }
                            SessionEventPayload::HistoryUnavailable { code } => {
                                events.push_watch(
                                    &producer_scope,
                                    ConversationEvent::HistoryUnavailable {
                                        code: from_core_code(&code).code().into(),
                                    },
                                );
                            }
                        }
                    }
                    let error = observation.take_terminal_error();
                    observation.close().await;
                    error.map_or(Ok(()), Err)
                }
                Err(error) => Err(error),
            };
            if generations.load(Ordering::SeqCst) != generation {
                return;
            }
            if let Err(error) = result {
                let error = MobileError::from(error);
                events.push_watch(
                    &producer_scope,
                    ConversationEvent::Error {
                        code: error.code().to_owned(),
                        message: error.message().to_owned(),
                    },
                );
            }
            events.end_watch(&producer_scope);
            let mut state = watch_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation == generation {
                state.active = false;
            }
        });

        state.watch = Some(task.abort_handle());
        state.watch_stopped = Some(stopped_rx);
        Ok(generation)
    }

    /// Stop observing and emit `watchEnded`.
    pub fn stop_watch(&self) {
        let (scope, abort) = {
            let mut state = self.lock_watch();
            if !state.active {
                return;
            }
            self.next_watch_generation();
            state.active = false;
            let scope = WatchEventScope::pending(
                state.generation,
                state.host_id.clone(),
                state.session_id.clone(),
            );
            (scope, state.watch.take())
        };
        if let Some(abort) = abort {
            abort.abort();
        }
        self.events.end_watch(&scope);
    }

    /// Drain queued events, waiting up to `timeoutMs` when the queue is empty.
    ///
    /// Returns an empty array on timeout. The timeout is capped at 30 seconds.
    pub fn poll_events(&self, timeout_ms: u64) -> Vec<ConversationEventEnvelope> {
        let timeout = Duration::from_millis(timeout_ms).min(MAX_POLL_TIMEOUT);
        self.events.poll(timeout)
    }
}
