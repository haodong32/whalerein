use super::*;

#[uniffi::export]
impl MobileCore {
    /// Send text to a session with an explicit delivery choice.
    pub fn send(
        &self,
        host_id: String,
        session_id: String,
        text: String,
        delivery: DeliveryChoice,
    ) -> Result<CommandView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_text(&text)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let operation_id = Core::new_command_id();
        let operation = self.run(
            COMMAND_TIMEOUT,
            self.core
                .submit_message_operation(&operation_id, &key, &text, delivery.to_core()),
        )?;
        let handle = operation
            .receipt
            .ok_or_else(|| MobileError::from(CoreError::UnknownResult))?;
        Ok(self.publish_command(&key, handle))
    }

    /// Send with a stable operation identity chosen before submission.
    ///
    /// Core's existing durable operation record is reused, so recovery and
    /// duplicate submission use exactly the same persistence as `send`. An
    /// unknown receipt is reported as `receipt: None` rather than fabricated.
    pub fn send_with_operation_id(
        &self,
        host_id: String,
        session_id: String,
        text: String,
        delivery: DeliveryChoice,
        operation_id: String,
    ) -> Result<SendOperationView, MobileError> {
        validate_operation_id(&operation_id)?;
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_text(&text)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let operation = self.run(
            COMMAND_TIMEOUT,
            self.core
                .submit_message_operation(&operation_id, &key, &text, delivery.to_core()),
        )?;
        Ok(SendOperationView {
            operation_id,
            host_id: operation.target.host_id,
            session_id: operation.target.session_id,
            receipt: operation.receipt.map(Into::into),
            reply: None,
        })
    }

    /// Recover a previously started send, with its original Host and Session.
    pub fn recover_send(
        &self,
        operation_id: String,
        follow: bool,
    ) -> Result<crate::types::SendOperationView, MobileError> {
        validate_id(&operation_id)?;
        let operation = self.run(
            COMMAND_TIMEOUT,
            self.core.recover_send_operation(&operation_id),
        )?;
        let reply = if follow {
            Some(
                self.run(
                    COMMAND_TIMEOUT,
                    self.core.follow_send_operation(
                        operation.clone(),
                        COMMAND_TIMEOUT - Duration::from_secs(1),
                    ),
                )?
                .into(),
            )
        } else {
            None
        };
        Ok(crate::types::SendOperationView {
            operation_id,
            host_id: operation.target.host_id,
            session_id: operation.target.session_id,
            receipt: operation.receipt.map(Into::into),
            reply,
        })
    }

    /// List locally retained send operations. Local state only: this never
    /// performs a status lookup and never sends or resumes pairing.
    pub fn list_send_operations(&self) -> Result<Vec<RetainedOperationView>, MobileError> {
        let operations = self.core.send_operations().map_err(MobileError::from)?;
        Ok(operations.iter().map(retained_send_view).collect())
    }

    /// Recover one retained send and optionally follow its exact reply.
    ///
    /// With `follow == false` this performs only the status lookup Core's send
    /// recovery path needs, which is the automatic foreground/reconnect path.
    /// With `follow == true` it reads the confirmed reply reference and its
    /// canonical content within `timeout_ms`. A failed content read keeps the
    /// confirmation and reports `read_error`; it never resubmits.
    pub fn recover_send_with_content(
        &self,
        operation_id: String,
        follow: bool,
        timeout_ms: u64,
    ) -> Result<RetainedOperationView, MobileError> {
        validate_id(&operation_id)?;
        if timeout_ms == 0 || timeout_ms > MAX_FOLLOW_TIMEOUT_MS {
            return Err(MobileError::invalid_input());
        }
        let operation = self.run(
            COMMAND_TIMEOUT,
            self.core.recover_send_operation(&operation_id),
        )?;
        let mut view = retained_send_view(&operation);
        if follow {
            let follow_up = self.run(
                COMMAND_TIMEOUT,
                self.core.follow_send_operation_with_content(
                    operation,
                    Duration::from_millis(timeout_ms),
                ),
            )?;
            view.read_error = follow_up.read_error_code().map(str::to_owned);
            view.reply = Some(follow_up.reply.into());
            view.content = follow_up.message.as_ref().map(message_view);
        }
        Ok(view)
    }

    /// List retained non-send operations: durable control identities and any
    /// retained Standalone pairing FINISH. Local state only.
    pub fn list_pending_commands(&self) -> Result<Vec<RetainedOperationView>, MobileError> {
        let mut views = Vec::new();
        if let Some((operation_id, host_id)) = self
            .core
            .pending_standalone_pairing()
            .map_err(MobileError::from)?
        {
            views.push(RetainedOperationView {
                operation_id,
                kind: "pairing".into(),
                host_id: Some(host_id),
                session_id: None,
                status: "submitted".into(),
                receipt: None,
                reply: None,
                content: None,
                read_error: None,
            });
        }
        for pending in self.core.pending_commands().map_err(MobileError::from)? {
            let receipt = CommandView {
                request_id: pending.request_id.clone(),
                command_id: pending.command_id.clone(),
                status: pending.status.as_str().to_owned(),
                message_id: None,
                delivery_id: None,
            };
            views.push(RetainedOperationView {
                operation_id: pending.request_id,
                kind: "control".into(),
                host_id: Some(pending.host_id),
                session_id: None,
                status: operation_status_name(pending.status).to_owned(),
                receipt: Some(receipt),
                reply: None,
                content: None,
                read_error: None,
            });
        }
        views.sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        Ok(views)
    }

    /// Manually recover one retained control command or Standalone pairing
    /// operation under its original identity. This is never called by the
    /// automatic refresh and never starts a new pairing attempt.
    pub fn recover_pending_command(
        &self,
        operation_id: String,
    ) -> Result<RetainedOperationView, MobileError> {
        validate_id(&operation_id)?;
        if self
            .core
            .has_standalone_pairing_operation(&operation_id)
            .map_err(MobileError::from)?
        {
            let outcome = self.run(
                COMMAND_TIMEOUT,
                self.core.recover_standalone_pairing(&operation_id),
            )?;
            return Ok(RetainedOperationView {
                operation_id,
                kind: "pairing".into(),
                host_id: Some(outcome.host_id),
                session_id: None,
                status: "confirmed".into(),
                receipt: None,
                reply: None,
                content: None,
                read_error: None,
            });
        }
        let pending = self
            .core
            .pending_commands()
            .map_err(MobileError::from)?
            .into_iter()
            .find(|command| command.request_id == operation_id);
        let handle = self.run(
            COMMAND_TIMEOUT,
            self.core.recover_pending_command(&operation_id),
        )?;
        Ok(RetainedOperationView {
            operation_id,
            kind: "control".into(),
            host_id: pending.map(|command| command.host_id),
            session_id: None,
            status: operation_status_name(handle.status).to_owned(),
            receipt: Some(handle.into()),
            reply: None,
            content: None,
            read_error: None,
        })
    }
}
