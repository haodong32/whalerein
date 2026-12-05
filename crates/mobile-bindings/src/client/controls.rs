use super::*;

#[uniffi::export]
impl MobileCore {
    /// Interrupt the running turn for a session.
    pub fn stop(&self, host_id: String, session_id: String) -> Result<CommandView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let handle = self.run(COMMAND_TIMEOUT, self.core.interrupt(&key))?;
        Ok(self.publish_command(&key, handle))
    }

    // -----------------------------------------------------------------
    // Pending queue
    // -----------------------------------------------------------------

    /// Read the ordered pending queue from the Source.
    ///
    /// `available == false` is not an empty queue: the Source did not confirm a
    /// readable listing. Queue contents are never cached here.
    pub fn pending_queue(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<PendingQueueView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let queue = self.run(QUERY_TIMEOUT, self.core.pending_queue(&key))?;
        Ok(PendingQueueView::from(queue))
    }

    /// Apply one targeted source-owned queue action.
    ///
    /// When the fresh listing still contains the item, the action must be one
    /// the Source advertises for it. If the item disappeared in the same
    /// window, the mutation is still submitted so the Host's native receipt
    /// owns the consumed-before-mutation outcome.
    pub fn update_pending_queue(
        &self,
        host_id: String,
        session_id: String,
        item_id: String,
        action: QueueAction,
        text: String,
    ) -> Result<QueueMutationView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&item_id)?;
        match action {
            QueueAction::Edit => validate_text(&text)?,
            QueueAction::Remove | QueueAction::Promote if !text.is_empty() => {
                return Err(MobileError::invalid_input());
            }
            QueueAction::Remove | QueueAction::Promote => {}
        }
        let key = SessionKey {
            host_id: host_id.clone(),
            session_id: session_id.clone(),
        };
        if let Ok(queue) = self.run(QUERY_TIMEOUT, self.core.pending_queue(&key)) {
            if queue.available {
                if let Some(item) = queue.items.iter().find(|item| item.item_id == item_id) {
                    if !action_is_advertised(&PendingQueueItemView::from(item.clone()), action) {
                        return Err(MobileError::invalid_input());
                    }
                }
            }
        }
        let handle = self.run(
            COMMAND_TIMEOUT,
            self.core
                .update_pending_queue(&key, &item_id, action.to_core(), &text),
        )?;
        let receipt = self.publish_command(&key, handle);
        Ok(QueueMutationView {
            operation_id: receipt.command_id.clone(),
            host_id,
            session_id,
            item_id,
            action: action.as_str().to_owned(),
            receipt,
        })
    }

    // -----------------------------------------------------------------
    // Wait
    // -----------------------------------------------------------------

    /// Start one background state-only wait and return its attempt identity.
    ///
    /// The conversation watch is independent: cancelling this attempt aborts
    /// only the wait task.
    pub fn begin_wait(
        &self,
        host_id: String,
        session_id: String,
        timeout_ms: u64,
    ) -> Result<String, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        if timeout_ms == 0 || timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return Err(MobileError::invalid_input());
        }
        let key = SessionKey {
            host_id,
            session_id,
        };
        Ok(self
            .wait_attempts
            .begin(self.core.clone(), &self.runtime.handle, key, timeout_ms))
    }

    /// Wait up to `wait_ms` for one attempt to settle.
    ///
    /// `None` means the native attempt is still running; the same attempt
    /// identity remains valid for a later take.
    pub fn take_wait_result(
        &self,
        wait_id: String,
        wait_ms: u64,
    ) -> Result<Option<WaitResultView>, MobileError> {
        validate_id(&wait_id)?;
        self.wait_attempts.take(&wait_id, wait_ms)
    }

    /// Abort only this wait attempt. Returns whether an unsettled attempt was
    /// cancelled.
    pub fn cancel_wait(&self, wait_id: String) -> Result<bool, MobileError> {
        validate_id(&wait_id)?;
        Ok(self.wait_attempts.cancel(&wait_id))
    }

    /// List pending approvals for one session.
    pub fn approvals(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<Vec<ApprovalView>, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let approvals = self.run(
            QUERY_TIMEOUT,
            self.core.list_approvals(&host_id, &session_id),
        )?;
        Ok(approvals.into_iter().map(ApprovalView::from).collect())
    }

    /// Read one approval's exact scoped state by identity.
    ///
    /// The Host is never guessed: the caller's original scope is used and the
    /// returned state/version/digest/expiry is authoritative for the card.
    pub fn get_approval(
        &self,
        host_id: String,
        approval_id: String,
    ) -> Result<ApprovalView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&approval_id)?;
        let approval = self.run(
            QUERY_TIMEOUT,
            self.core.get_approval(&host_id, &approval_id),
        )?;
        Ok(ApprovalView::from(approval))
    }

    /// Resolve exactly the approval version and digest the user reviewed.
    ///
    /// `digestHex` must be the lowercase or uppercase hex returned in
    /// `ApprovalView.digestHex`.
    pub fn resolve_approval(
        &self,
        host_id: String,
        session_id: String,
        approval_id: String,
        version: i64,
        digest_hex: String,
        allow: bool,
    ) -> Result<CommandView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&approval_id)?;
        if version <= 0 {
            return Err(MobileError::invalid_input());
        }
        let digest = decode_digest(&digest_hex)?;
        let handle = if allow {
            self.run(
                COMMAND_TIMEOUT,
                self.core.approve(&host_id, &approval_id, &digest, version),
            )?
        } else {
            self.run(
                COMMAND_TIMEOUT,
                self.core.reject(&host_id, &approval_id, &digest, version),
            )?
        };
        Ok(CommandView::from(handle))
    }

    // -----------------------------------------------------------------
    // Questions
    // -----------------------------------------------------------------

    /// One authoritative question page through Core's shared reader.
    ///
    /// `cursor` is Core's opaque continuation cursor; pass an empty string for
    /// the first page. Reading never acquires a native answer claim.
    pub fn list_questions(
        &self,
        host_id: String,
        session_id: String,
        cursor: String,
    ) -> Result<QuestionPageView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        if cursor.len() > MAX_TEXT_BYTES {
            return Err(MobileError::invalid_input());
        }
        let key = SessionKey {
            host_id,
            session_id,
        };
        let page = self.run(QUERY_TIMEOUT, self.core.read_questions(&key, &cursor))?;
        Ok(question_page_view(&page))
    }

    /// One authoritative question batch through the shared reader.
    pub fn get_question(
        &self,
        host_id: String,
        session_id: String,
        batch_id: String,
    ) -> Result<QuestionBatchView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&batch_id)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let batch = self.run(QUERY_TIMEOUT, self.core.read_question(&key, &batch_id))?;
        Ok(question_batch_view(&batch))
    }

    /// Submit exactly the reviewed batch guard and answers.
    ///
    /// The binding never reconstructs or "repairs" a guard: Core revalidates
    /// the session, owner epoch, version, digest, phase and answerability. A
    /// failed validation returns a typed error without a native submission.
    pub fn answer_question(
        &self,
        host_id: String,
        session_id: String,
        batch: QuestionBatchView,
        answers: Vec<QuestionAnswerView>,
    ) -> Result<CommandView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&batch.batch_id)?;
        if batch.session_id != session_id || answers.is_empty() {
            return Err(MobileError::invalid_input());
        }
        let digest = decode_digest(&batch.digest_hex)?;
        if digest.len() != 32 || batch.source_epoch.is_empty() || batch.version == 0 {
            return Err(MobileError::invalid_input());
        }
        let key = SessionKey {
            host_id,
            session_id,
        };
        let guard = question_guard(&batch);
        let answers: Vec<QuestionAnswer> = answers.into_iter().map(Into::into).collect();
        let handle = self.run(
            COMMAND_TIMEOUT,
            self.core.answer_question(&key, &guard, answers),
        )?;
        Ok(self.publish_command(&key, handle))
    }

    /// Ask Core to cancel an in-flight open answer by its original command.
    /// `false` does not establish that no native answer occurred.
    pub fn cancel_question_answer(
        &self,
        host_id: String,
        session_id: String,
        command_id: String,
    ) -> Result<bool, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&command_id)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        self.run(
            QUERY_TIMEOUT,
            self.core.cancel_question_answer(&key, &command_id),
        )
    }

    /// Cancel an in-flight open answer and return the original command identity
    /// alongside the request outcome. A `false` request does not establish that
    /// no native answer occurred; the caller retains the identity for recovery.
    pub fn request_question_answer_cancel(
        &self,
        host_id: String,
        session_id: String,
        command_id: String,
    ) -> Result<QuestionCancelReceiptView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&command_id)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let cancellation_requested = self.run(
            QUERY_TIMEOUT,
            self.core.cancel_question_answer(&key, &command_id),
        )?;
        Ok(QuestionCancelReceiptView {
            command_id,
            cancellation_requested,
        })
    }
}
