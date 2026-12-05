use super::*;

#[uniffi::export]
impl MobileCore {
    /// Start pairing with an invitation URI.
    ///
    /// Spawns Core pairing and returns the Host prompt once Core has verified
    /// the Noise handshake. The same prompt is queued as `pairingPrompt`.
    /// Pairing completes asynchronously; `pollEvents` reports
    /// `pairingFinished`.
    pub fn pairing_start(&self, invitation: String) -> Result<PairingPromptView, MobileError> {
        if invitation.is_empty() || invitation.len() > MAX_INVITATION_BYTES {
            return Err(MobileError::invalid_input());
        }
        let (generation, prompt_rx, result_rx) = {
            let mut state = self.lock_pairing();
            if state.running {
                return Err(MobileError::conflict());
            }
            let generation = self.next_pairing_generation();
            state.generation = generation;
            state.outcome = None;
            state.running = true;
            state.decision = None;
            state.abort = None;

            let (prompt_tx, prompt_rx) = std::sync::mpsc::channel();
            let (decision_tx, decision_rx) = std::sync::mpsc::channel();
            state.decision = Some(decision_tx);
            let (result_tx, result_rx) = std::sync::mpsc::channel();

            let core = self.core.clone();
            let events = self.events.clone();
            let generations = self.pairing_generation.clone();
            let pairing = self.pairing.clone();
            let handle = self.runtime.handle.spawn(async move {
                let decide_events = events.clone();
                let decide_generations = generations.clone();
                let decide = move |prompt: &PairingPrompt| {
                    let view = PairingPromptView::from(prompt.clone());
                    if decide_generations.load(Ordering::SeqCst) == generation {
                        decide_events.push(ConversationEvent::PairingPrompt {
                            prompt: view.clone(),
                        });
                    }
                    let _ = prompt_tx.send(view);
                    // Pairing runs on our multi-thread runtime; block_in_place
                    // keeps the worker pool available while the user decides.
                    tokio::task::block_in_place(|| {
                        decision_rx
                            .recv_timeout(PAIRING_DECISION_TIMEOUT)
                            .unwrap_or_else(|_| PairingDecision::reject())
                    })
                };
                let result = core
                    .connect_standalone(&invitation, decide)
                    .await
                    .map_err(MobileError::from);
                let outcome = match &result {
                    Ok(outcome) => crate::StandalonePairingOutcomeView {
                        host_id: Some(outcome.host_id.clone()),
                        code: None,
                    },
                    Err(error) => crate::StandalonePairingOutcomeView {
                        host_id: None,
                        code: Some(error.code().to_owned()),
                    },
                };
                {
                    let mut state = pairing
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if generations.load(Ordering::SeqCst) == generation
                        && state.generation == generation
                    {
                        state.running = false;
                        state.decision = None;
                        state.outcome = Some(outcome.clone());
                        events.push(ConversationEvent::PairingFinished {
                            host_id: outcome.host_id,
                            code: outcome.code,
                        });
                    }
                }
                let _ = result_tx.send(result);
            });
            state.abort = Some(handle.abort_handle());
            (generation, prompt_rx, result_rx)
        };

        match prompt_rx.recv_timeout(PAIRING_PROMPT_TIMEOUT) {
            Ok(prompt) => Ok(prompt),
            // The task ended before any prompt: report its typed failure.
            Err(RecvTimeoutError::Disconnected) => {
                let result = match result_rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(Ok(_)) => Err(MobileError::internal()),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(MobileError::internal()),
                };
                if result.is_err() {
                    self.clear_pairing(generation);
                }
                result
            }
            // No prompt reached the caller, so this attempt must not keep
            // blocking a retry: fence its generation and abort the Core task.
            // A prompt that races this timeout is rejected, never delivered,
            // and the abandoned attempt reports no pairing event.
            Err(RecvTimeoutError::Timeout) => {
                let abort = {
                    let mut state = self.lock_pairing();
                    if state.generation == generation {
                        self.next_pairing_generation();
                        state.running = false;
                        state.decision = None;
                        state.abort.take()
                    } else {
                        None
                    }
                };
                if let Some(abort) = abort {
                    abort.abort();
                }
                Err(MobileError::timeout())
            }
        }
    }

    /// Answer the outstanding pairing prompt.
    ///
    /// `expectedFingerprint` is checked by Core against the confirmed Host
    /// fingerprint; a mismatch aborts pairing without sending the final step.
    pub fn pairing_decide(
        &self,
        approved: bool,
        expected_fingerprint: Option<String>,
    ) -> Result<(), MobileError> {
        if let Some(expected) = &expected_fingerprint {
            validate_fingerprint(expected)?;
        }
        let sender = {
            let mut state = self.lock_pairing();
            state.decision.take()
        };
        let Some(sender) = sender else {
            return Err(MobileError::conflict());
        };
        let decision = if approved {
            match expected_fingerprint {
                Some(expected) => PairingDecision::expect(expected),
                None => PairingDecision::approve(),
            }
        } else {
            PairingDecision::reject()
        };
        sender.send(decision).map_err(|_| MobileError::conflict())
    }

    /// Read the latest attempt's result. An active owner approval is pending.
    pub fn pairing_outcome(&self) -> Option<crate::StandalonePairingOutcomeView> {
        self.lock_pairing().outcome.clone()
    }

    /// Reject a pending prompt and abort the pairing task.
    pub fn pairing_cancel(&self) {
        let abort = {
            let mut state = self.lock_pairing();
            if !state.running {
                return;
            }
            self.next_pairing_generation();
            state.running = false;
            state.decision = None;
            state.outcome = Some(crate::StandalonePairingOutcomeView {
                host_id: None,
                code: Some(CODE_CANCELLED.into()),
            });
            state.abort.take()
        };
        if let Some(abort) = abort {
            abort.abort();
        }
        self.events.push(ConversationEvent::PairingFinished {
            host_id: None,
            code: Some(CODE_CANCELLED.to_owned()),
        });
    }
}
