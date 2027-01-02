use super::*;

/// Canonical detail for a target fenced immediately before dispatch.
///
/// The canonical prefix selects the same `Conflict` wire class on immediate,
/// durable and duplicate replies. The suffix retains why the fence rejected
/// the target without exposing internal identifiers.
fn fence_failure_detail(error: &HubError) -> String {
    let reason = match error {
        HubError::NotChecked
        | HubError::AgentConflict
        | HubError::Offline
        | HubError::StaleTarget
        | HubError::InstanceNotFound => error.to_string(),
        _ => "target is unavailable".into(),
    };
    format!("{TARGET_CHANGED_BEFORE_DISPATCH}: {reason}")
}

/// Receipt for a native invocation whose terminal outcome could not be
/// durably recorded.
///
/// The adapter already ran, so reporting a definite failure would invite a
/// retry that applies the effect twice, while reporting the local outcome
/// would contradict the still-`admitted` journal row any duplicate consults.
/// Wire `unknown` is the one outcome Access may later upgrade and the client
/// treats as recoverable rather than failed; the admitted row still fences a
/// duplicate from invoking the adapter again. For a Fork the transport turns
/// this state into the `UNKNOWN` lifecycle receipt carrying the parent
/// reconcile key, matching what a recovered uncertain Fork reports.
fn unrecorded_outcome(
    operation: &RoutedOperation,
    instance: Option<String>,
    session: Option<PublicSessionId>,
) -> OperationReceipt {
    OperationReceipt {
        operation_id: operation.operation_id.clone(),
        state: ReceiptState::Unknown,
        instance,
        session,
        detail: Some("operation outcome is uncertain".into()),
        result: None,
    }
}

impl Hub {
    /// Check whether a control operation id is already recorded in the journal
    /// for this device before running side-effectful pre-dispatch resolution
    /// (such as downloading uploaded relay objects or resolving workspace file
    /// references).
    ///
    /// Returns [`JournalLookup::Absent`] when no journal row exists yet,
    /// [`JournalLookup::Exact`] with the committed receipt when the stored
    /// digest matches the request digest, and [`JournalLookup::DigestMismatch`]
    /// when a row exists under a different digest. A mismatch is deliberately
    /// not reported as a conflict here: the caller may still prove the stored
    /// digest is the legacy N-1 `operation_digest` of this same resolved
    /// operation (attachment sends journaled before the pre-resolution request
    /// digest existed), and only a row matching neither digest conflicts.
    pub fn lookup_journal_duplicate(
        &self,
        device: &DeviceId,
        operation_id: &str,
        expected_digest: &str,
    ) -> HubResult<JournalLookup> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let authority = binding.authority.as_str().to_string();
        if operation_id.trim().is_empty() {
            return Err(HubError::InvalidRequest("operation id is empty".into()));
        }
        let Some(grant) = self.grants.find(&binding, device)? else {
            return Err(HubError::Unauthorized);
        };
        let Some(existing) = self
            .store
            .journal_entry(&authority, &grant.grant_id, operation_id)?
        else {
            return Ok(JournalLookup::Absent);
        };
        if existing.digest != expected_digest {
            return Ok(JournalLookup::DigestMismatch {
                receipt: receipt_from_journal(&existing),
                digest: existing.digest,
            });
        }
        Ok(JournalLookup::Exact(receipt_from_journal(&existing)))
    }

    /// Route one operation through the full admission pipeline.
    pub async fn dispatch(
        &self,
        device: &DeviceId,
        operation: RoutedOperation,
    ) -> HubResult<OperationReceipt> {
        self.dispatch_with_digest(device, operation, None).await
    }

    /// Route one operation through the full admission pipeline, optionally
    /// pinning the journal idempotency digest to a pre-resolution request
    /// digest so retries can short-circuit before re-resolving attachments.
    pub async fn dispatch_with_digest(
        &self,
        device: &DeviceId,
        operation: RoutedOperation,
        digest_override: Option<String>,
    ) -> HubResult<OperationReceipt> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let authority = binding.authority.as_str().to_string();
        if operation.operation_id.trim().is_empty() {
            return Err(HubError::InvalidRequest("operation id is empty".into()));
        }
        if operation.protocol_version != self.config.protocol_version {
            return Ok(OperationReceipt {
                operation_id: operation.operation_id,
                state: ReceiptState::Denied,
                instance: None,
                session: None,
                detail: Some("protocol_mismatch".into()),
                result: None,
            });
        }
        let Some(grant) = self.grants.find(&binding, device)? else {
            return Err(HubError::Unauthorized);
        };
        let digest = match digest_override {
            Some(digest) => digest,
            None => operation_digest(&operation)?,
        };
        // Only control operations keep a durable result. Query/read
        // operations are safe reads: a retry (same request/operation id after
        // channel loss) re-executes against the source instead of replaying a
        // content-bearing or absent stored result.
        if operation.kind.persists_result() {
            if let Some(existing) =
                self.store
                    .journal_entry(&authority, &grant.grant_id, &operation.operation_id)?
            {
                return duplicate_receipt(&operation, &existing, &digest);
            }
        }
        if grant.revoked {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Denied,
                Some(RejectCode::ScopeDenied),
                "grant_revoked",
                None,
                None,
                None,
            );
        }
        let Some(right) = operation.kind.required_right() else {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Denied,
                None,
                "unclassified_operation",
                None,
                None,
                None,
            );
        };
        if !grant.rights.allows(right) {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Denied,
                Some(RejectCode::ScopeDenied),
                "right_denied",
                None,
                None,
                None,
            );
        }
        if !payload_matches(&operation.kind, &operation.payload) {
            return Err(HubError::InvalidRequest(
                "payload does not match the operation kind".into(),
            ));
        }

        let resolved = match self.resolve_target(&authority, &grant, &operation) {
            Ok(resolved) => resolved,
            Err(error) => {
                return self.deny_error(
                    &authority, &grant, &operation, &digest, &error, None, None, None,
                )
            }
        };
        let instance = &resolved.instance;
        if operation.kind != OperationKind::ListInstances
            && operation.kind != OperationKind::ReadMessageReply
            && !instance.capabilities.contains(&operation.kind)
        {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Rejected,
                Some(RejectCode::Unsupported),
                "capability_missing",
                Some(&instance.public_id),
                resolved
                    .session
                    .as_ref()
                    .map(|session| session.public_id.as_str()),
                Some(&instance.incarnation),
            );
        }
        if let Err(error) = self.check_session(&binding, &resolved, &operation.kind) {
            return self.deny_error(
                &authority,
                &grant,
                &operation,
                &digest,
                &error,
                Some(&instance.public_id),
                resolved
                    .session
                    .as_ref()
                    .map(|session| session.public_id.as_str()),
                Some(&instance.incarnation),
            );
        }
        if let Some(attachment) = &resolved.attachment {
            if attachment.grant_id != grant.grant_id {
                return self.deny_error(
                    &authority,
                    &grant,
                    &operation,
                    &digest,
                    &HubError::ScopeDenied,
                    Some(&instance.public_id),
                    resolved
                        .session
                        .as_ref()
                        .map(|session| session.public_id.as_str()),
                    Some(&instance.incarnation),
                );
            }
            if matches!(operation.kind, OperationKind::AttachmentPull)
                && (!attachment.open
                    || attachment.generation != instance.visibility_generation
                    || attachment.incarnation != instance.incarnation)
            {
                return self.deny_error(
                    &authority,
                    &grant,
                    &operation,
                    &digest,
                    &HubError::StaleTarget,
                    Some(&instance.public_id),
                    resolved
                        .session
                        .as_ref()
                        .map(|session| session.public_id.as_str()),
                    Some(&instance.incarnation),
                );
            }
        }
        let uses_question_alias = match &operation.payload {
            OperationPayload::Question { .. } => true,
            OperationPayload::BatchQuestion(answer) => self
                .store
                .question_by_public(&authority, answer.batch_id.as_str())?
                .is_some(),
            _ => false,
        };
        match operation.kind {
            OperationKind::Approve => {
                return self
                    .dispatch_approval(&binding, &grant, &operation, &digest, &resolved)
                    .await
            }
            OperationKind::AnswerQuestion if uses_question_alias => {
                return self
                    .dispatch_answer(&binding, &grant, &operation, &digest, &resolved)
                    .await
            }
            OperationKind::Watch => {
                return self.record_terminal(
                    &authority,
                    &grant,
                    &operation,
                    &digest,
                    JournalState::Rejected,
                    Some(RejectCode::Unsupported),
                    "use_watch_endpoint",
                    Some(&instance.public_id),
                    resolved
                        .session
                        .as_ref()
                        .map(|session| session.public_id.as_str()),
                    Some(&instance.incarnation),
                )
            }
            _ => {}
        }

        // Durable admission, then the exact incarnation fence immediately
        // before the native call.
        let permit = self.isolation.try_begin_operation(&instance.public_id)?;
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest: &digest,
            kind: operation.kind.wire_code(),
            instance_public: Some(&instance.public_id),
            public_session: resolved
                .session
                .as_ref()
                .map(|session| session.public_id.as_str()),
            incarnation: Some(&instance.incarnation),
        };
        let admission = if operation.kind.persists_result() {
            self.store.admit_journal(&authority, &entry)?
        } else {
            Admission::Inserted
        };
        let row = match admission {
            Admission::Inserted => None,
            Admission::Existing(row) => Some(row),
            Admission::DecisionTaken => None,
        };
        if let Some(row) = row {
            return duplicate_receipt(&operation, &row, &digest);
        }
        let session_public = resolved
            .session
            .as_ref()
            .and_then(|session| PublicSessionId::from_hex(&session.public_id).ok());
        let instance_public = instance.public_id.clone();
        let generation = instance.visibility_generation;
        let incarnation = instance.incarnation.clone();
        let attached = match self.registry.fence(
            &binding.authority,
            &instance_public,
            &incarnation,
            generation,
        ) {
            Ok(attached) => attached,
            Err(error) => {
                let detail = fence_failure_detail(&error);
                self.finish(
                    &authority,
                    &grant,
                    &operation,
                    JournalState::FailedBeforeDispatch,
                    Some(RejectCode::StaleTarget),
                    Some(&detail),
                    None,
                )?;
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id,
                    state: ReceiptState::FailedBeforeDispatch,
                    instance: Some(instance_public),
                    session: session_public,
                    detail: Some(detail),
                    result: None,
                });
            }
        };
        let pending_interrupt_answers = match (&operation.kind, &session_public) {
            (OperationKind::Interrupt, Some(session)) => {
                self.open_answers.in_session(&authority, session)
            }
            _ => Vec::new(),
        };
        let deadline = self.isolation.deadline(operation.deadline_ms);
        let outcome = match (&operation.payload, resolved.session.as_ref()) {
            (OperationPayload::BatchQuestion(answer), Some(session)) => {
                let call = self.answer_batch(
                    &binding,
                    device,
                    &grant,
                    &resolved.instance,
                    session,
                    &attached,
                    &operation.operation_id,
                    answer,
                );
                tokio::time::timeout(deadline, call)
                    .await
                    .unwrap_or_else(|_| NativeCallOutcome::Unknown("deadline exceeded".into()))
            }
            (OperationPayload::CancelBatchQuestion(cancel), Some(session)) => {
                let call = self.cancel_batch(
                    &binding,
                    device,
                    &grant,
                    &resolved.instance,
                    session,
                    &attached,
                    cancel,
                );
                tokio::time::timeout(deadline, call)
                    .await
                    .unwrap_or_else(|_| NativeCallOutcome::Unknown("deadline exceeded".into()))
            }
            _ => {
                let invoke = self.invoke(&authority, &operation, &resolved, &attached, deadline);
                if matches!(
                    &operation.kind,
                    OperationKind::QueueEdit
                        | OperationKind::QueueRemove
                        | OperationKind::QueuePromote
                ) {
                    self.with_queue_grant(&authority, &grant, invoke).await
                } else {
                    invoke.await
                }
            }
        };
        if !pending_interrupt_answers.is_empty() && outcome.state() == JournalState::Confirmed {
            self.open_answers.cancel_snapshot(pending_interrupt_answers);
        }
        drop(permit);
        let receipt = self.finish_native(
            &authority,
            &grant,
            &operation,
            outcome,
            Some(instance_public),
            session_public,
        )?;
        if receipt.state == ReceiptState::Confirmed && operation.kind.persists_result() {
            self.notify_catalog_changed();
        }
        Ok(receipt)
    }

    pub(crate) fn notify_grant_revocation(&self) {
        self.grant_revocations.send_replace(());
    }

    pub(crate) async fn with_queue_grant(
        &self,
        authority: &str,
        grant: &Grant,
        operation: impl std::future::Future<Output = NativeCallOutcome>,
    ) -> NativeCallOutcome {
        let active = || {
            self.store
                .grant_by_id(authority, &grant.grant_id)
                .is_ok_and(|row| row.is_some_and(|row| row.revoked_at.is_none()))
        };
        // Subscribe before reading the grant so a revocation between setup
        // and the first poll still takes priority over the adapter future.
        let mut changes = self.grant_revocations.subscribe();
        let revoked = async { while active() && changes.changed().await.is_ok() {} };
        let outcome = tokio::select! {
            biased;
            _ = revoked => None,
            outcome = operation => Some(outcome),
        };
        match outcome {
            Some(outcome) if active() => outcome,
            // Dropping the adapter future stops a pending preflight. If the
            // mutation already crossed the source boundary it cannot be undone.
            _ => NativeCallOutcome::Unknown("grant revoked during queue mutation".into()),
        }
    }

    /// Test-only: drop live adapter handles without touching stored instance
    /// availability or session staleness, so a test can simulate an agent
    /// process that vanished between heartbeats.
    #[cfg(test)]
    pub(crate) fn forget_live_instances_for_test(&self) {
        self.registry.clear_live();
    }

    /// Close the Hub: stop publication, mark instances offline and release the
    /// single-writer lock. Already committed journal rows remain recoverable.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.open_answers.cancel_where(|_| true);
        self.registry.clear_live();
        if let Some(binding) = self.authority.current() {
            let _ = self.registry.mark_all_offline(&binding.authority);
        }
        let guard = self
            .state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.release();
    }

    /// Deterministically shut down all live adapter connections and close the Hub.
    pub async fn shutdown(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.open_answers.cancel_where(|_| true);
        self.registry.clear_live_and_shutdown().await;
        if let Some(binding) = self.authority.current() {
            let _ = self.registry.mark_all_offline(&binding.authority);
        }
        let guard = self
            .state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.release();
    }

    /// Whether [`Hub::close`] already ran. Readiness uses this as its local
    /// store/state probe without opening a second SQLite connection.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn ensure_open(&self) -> HubResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(HubError::Closed);
        }
        Ok(())
    }

    pub(crate) fn resolve_target(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
    ) -> HubResult<ResolvedTarget> {
        let attachment = match &operation.payload {
            OperationPayload::AttachmentPull { handle, .. }
            | OperationPayload::AttachmentClose { handle, .. } => {
                Some(self.store.attachment(authority, handle)?.ok_or_else(|| {
                    HubError::InvalidRequest("attachment handle is not known".into())
                })?)
            }
            _ => None,
        };
        if let Some(attachment) = &attachment {
            if attachment.grant_id != grant.grant_id {
                return Err(HubError::ScopeDenied);
            }
            if let OperationTarget::Session(requested) = &operation.target {
                if requested.as_str() != attachment.public_session {
                    return Err(HubError::ScopeDenied);
                }
            }
            let session = self
                .store
                .session_by_public(authority, &attachment.public_session)?
                .ok_or(HubError::SessionNotFound)?;
            let instance = self
                .store
                .instance_by_public(authority, &session.agent_id)?
                .ok_or(HubError::InstanceNotFound)?;
            if !instance.checked {
                return Err(HubError::NotChecked);
            }
            return Ok(ResolvedTarget {
                instance,
                session: Some(session),
                attachment: Some(attachment.clone()),
            });
        }

        let approval_alias = match &operation.payload {
            OperationPayload::Approval { public_id, .. } => Some(
                self.store
                    .approval_by_public(authority, public_id.as_str())?
                    .ok_or(HubError::ApprovalNotFound)?,
            ),
            _ => None,
        };
        if let Some(alias) = approval_alias {
            let session = self
                .store
                .session_by_public(authority, &alias.public_session)?
                .ok_or(HubError::SessionNotFound)?;
            let instance = self
                .store
                .instances(authority)?
                .into_iter()
                .find(|row| row.registration == alias.registration)
                .ok_or(HubError::InstanceNotFound)?;
            if !instance.checked {
                return Err(HubError::NotChecked);
            }
            return Ok(ResolvedTarget {
                instance,
                session: Some(session),
                attachment: None,
            });
        }
        let question_alias = match &operation.payload {
            OperationPayload::Question { public_id, .. } => Some(
                self.store
                    .question_by_public(authority, public_id.as_str())?
                    .ok_or(HubError::QuestionNotFound)?,
            ),
            _ => None,
        };
        if let Some(alias) = question_alias {
            let session = self
                .store
                .session_by_public(authority, &alias.public_session)?
                .ok_or(HubError::SessionNotFound)?;
            let instance = self
                .store
                .instances(authority)?
                .into_iter()
                .find(|row| row.registration == alias.registration)
                .ok_or(HubError::InstanceNotFound)?;
            if !instance.checked {
                return Err(HubError::NotChecked);
            }
            return Ok(ResolvedTarget {
                instance,
                session: Some(session),
                attachment: None,
            });
        }
        let (instance, session) = match &operation.target {
            OperationTarget::Instance(public_id) => {
                if public_id.is_empty() {
                    return Err(HubError::InvalidRequest("agent_id is required".into()));
                }
                let instance = self
                    .store
                    .instance_by_public(authority, public_id)?
                    .ok_or(HubError::InstanceNotFound)?;
                // The wire prefers a public ID. Resolve it before dispatch so
                // an adapter never receives an arbitrary native ID from a client.
                let session = match &operation.payload {
                    OperationPayload::Create {
                        preferred_session: Some(preferred),
                        ..
                    } => Some(
                        self.store
                            .session_by_public(authority, preferred.as_str())?
                            .ok_or(HubError::SessionNotFound)?,
                    ),
                    // A composer catalog may be scoped to one session of the
                    // named Agent. The alias is resolved before dispatch so an
                    // adapter never receives an arbitrary native id.
                    OperationPayload::ListComposerCommands {
                        session: Some(public),
                    } => Some(
                        self.store
                            .session_by_public(authority, public.as_str())?
                            .ok_or(HubError::SessionNotFound)?,
                    ),
                    _ => None,
                };
                (instance, session)
            }
            OperationTarget::Auto => {
                return Err(HubError::InvalidRequest(
                    "agent_id is required for this operation".into(),
                ))
            }
            OperationTarget::Session(public_session) => {
                let session = self
                    .store
                    .session_by_public(authority, public_session.as_str())?
                    .ok_or(HubError::SessionNotFound)?;
                let instance = self
                    .store
                    .instance_by_public(authority, &session.agent_id)?
                    .ok_or(HubError::InstanceNotFound)?;
                (instance, Some(session))
            }
        };
        if !instance.checked {
            return Err(HubError::NotChecked);
        }
        if instance.availability == Availability::Conflict {
            return Err(HubError::AgentConflict);
        }
        // `SelectSessionModel.instance_id` names the logical Agent the caller
        // believes owns the session. Fence a present selector against the
        // resolved owner: an unknown or unchecked Agent is unavailable, while a
        // checked but different Agent is a cross-Agent scope mismatch (matching
        // the preferred-session create policy). A matching or absent selector
        // keeps the existing session-target behavior.
        if let OperationPayload::SetModel {
            instance_id: Some(expected),
            ..
        } = &operation.payload
        {
            if expected != &instance.public_id {
                let named = self.store.instance_by_public(authority, expected)?;
                return Err(if named.is_some_and(|row| row.checked) {
                    HubError::ScopeDenied
                } else {
                    HubError::InstanceUnavailable
                });
            }
        }
        // A session-scoped composer catalog must name a session owned by the
        // exact Agent the caller selected.
        if matches!(
            &operation.payload,
            OperationPayload::ListComposerCommands { .. }
        ) {
            if let Some(session) = &session {
                if session.agent_id != instance.public_id {
                    return Err(HubError::ScopeDenied);
                }
            }
        }
        if matches!(
            operation.kind,
            OperationKind::CreateSession
                | OperationKind::ListModels
                | OperationKind::ListComposerCommands
        ) && matches!(
            instance.availability,
            Availability::Offline | Availability::IdentityUnstable
        ) {
            return Err(HubError::Offline);
        }
        Ok(ResolvedTarget {
            instance,
            session,
            attachment: None,
        })
    }

    pub(crate) fn check_session(
        &self,
        _binding: &AuthorityBinding,
        resolved: &ResolvedTarget,
        kind: &OperationKind,
    ) -> HubResult<()> {
        if matches!(
            kind,
            OperationKind::ListInstances | OperationKind::ListSessions | OperationKind::ListModels
        ) || (*kind == OperationKind::CreateSession && resolved.session.is_none())
            // The composer catalog is instance-wide unless the caller scoped it
            // to a session; a scoped request still runs the checks below.
            || (*kind == OperationKind::ListComposerCommands && resolved.session.is_none())
        {
            return Ok(());
        }
        let session = resolved.session.as_ref().ok_or_else(|| {
            HubError::InvalidRequest("operation requires a session target".into())
        })?;
        if !session.active || session.incarnation != resolved.instance.incarnation {
            return Err(HubError::StaleTarget);
        }
        let authority = _binding.authority.as_str();
        if !self
            .inventory
            .is_visible(authority, &resolved.instance, session)?
        {
            return Err(HubError::ScopeDenied);
        }
        if (is_mutating(kind) || *kind == OperationKind::CreateSession) && !session.verified_target
        {
            return Err(HubError::ScopeDenied);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn deny_error(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        error: &HubError,
        instance: Option<&str>,
        session: Option<&str>,
        incarnation: Option<&str>,
    ) -> HubResult<OperationReceipt> {
        let (state, code, detail) = denial_for(error);
        // Approval refusals have four dedicated wire codes. The generic
        // journal detail names the mechanism; map the kind-specific ones here
        // so a client can refresh instead of treating them as internal faults.
        let detail = match (&operation.kind, error) {
            (crate::types::OperationKind::Approve, HubError::Expired) => "approval_expired",
            (crate::types::OperationKind::Approve, HubError::AlreadyDecided) => {
                "approval_already_resolved"
            }
            _ => detail,
        };
        self.record_terminal(
            authority,
            grant,
            operation,
            digest,
            state,
            code,
            detail,
            instance,
            session,
            incarnation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_terminal(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        state: JournalState,
        code: Option<RejectCode>,
        detail: &str,
        instance: Option<&str>,
        session: Option<&str>,
        incarnation: Option<&str>,
    ) -> HubResult<OperationReceipt> {
        // Query/read results are operational traffic, not journal state. A
        // rejected or fenced query still returns its canonical receipt, but
        // no row is written; safe reads are evaluated live on every retry.
        if !operation.kind.persists_result() {
            return Ok(OperationReceipt {
                operation_id: operation.operation_id.clone(),
                state: receipt_state(state),
                instance: instance.map(str::to_string),
                session: session.and_then(|value| PublicSessionId::from_hex(value).ok()),
                detail: Some(detail.to_string()),
                result: None,
            });
        }
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest,
            kind: operation.kind.wire_code(),
            instance_public: instance,
            public_session: session,
            incarnation,
        };
        let code = code.map(RejectCode::wire_code);
        match self
            .store
            .record_journal(authority, &entry, state, code, Some(detail))?
        {
            Admission::Inserted | Admission::DecisionTaken => Ok(OperationReceipt {
                operation_id: operation.operation_id.clone(),
                state: receipt_state(state),
                instance: instance.map(str::to_string),
                session: session.and_then(|value| PublicSessionId::from_hex(value).ok()),
                detail: Some(detail.to_string()),
                result: None,
            }),
            Admission::Existing(row) => duplicate_receipt(operation, &row, digest),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        state: JournalState,
        code: Option<RejectCode>,
        detail: Option<&str>,
        result: Option<&serde_json::Value>,
    ) -> HubResult<()> {
        // Defense in depth: only the explicit control allowlist may write a
        // durable result, even if a future call site reaches this helper for a
        // query/read kind.
        if !operation.kind.persists_result() {
            return Ok(());
        }
        let result = match result {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|error| HubError::InvalidRequest(error.to_string()))?,
            ),
            None => None,
        };
        self.store.finish_journal(
            authority,
            &grant.grant_id,
            &operation.operation_id,
            state,
            code.map(RejectCode::wire_code),
            detail,
            result.as_deref(),
        )?;
        Ok(())
    }

    pub(crate) async fn dispatch_approval(
        &self,
        binding: &AuthorityBinding,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        resolved: &ResolvedTarget,
    ) -> HubResult<OperationReceipt> {
        let authority = binding.authority.as_str();
        let (public_id, decision, supplied_digest, supplied_version) = match &operation.payload {
            OperationPayload::Approval {
                public_id,
                decision,
                digest_hex,
                version,
            } => (public_id, decision, digest_hex, *version),
            _ => {
                return Err(HubError::InvalidRequest(
                    "approval payload is missing".into(),
                ))
            }
        };
        let session = resolved.session.as_ref().ok_or(HubError::SessionNotFound)?;
        let alias = match self
            .store
            .approval_by_public(authority, public_id.as_str())?
        {
            Some(alias) => alias,
            None => {
                return self.deny_error(
                    authority,
                    grant,
                    operation,
                    digest,
                    &HubError::ApprovalNotFound,
                    Some(&resolved.instance.public_id),
                    Some(&session.public_id),
                    Some(&resolved.instance.incarnation),
                )
            }
        };
        if alias.registration != resolved.instance.registration
            || alias.incarnation != resolved.instance.incarnation
            || alias.public_session != session.public_id
            || alias.retired
            || !alias.active
        {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::ApprovalNotFound,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        // A device decision or a native/terminal outcome closes the alias. A
        // native resolution records only `outcome` (no decision), so checking
        // the decision alone would let a stale card decide it again.
        if alias.decision.is_some() || alias.outcome.is_some() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::AlreadyDecided,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let expires_at = alias.expires_at_unix_ms;
        if expires_at <= now_unix_ms() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::Expired,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let expected = approval_row_digest(&alias);
        if supplied_version != alias.version
            || !bool::from(expected.as_bytes().ct_eq(supplied_digest.as_bytes()))
        {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::ApprovalGuardMismatch,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let permit = self
            .isolation
            .try_begin_operation(&resolved.instance.public_id)?;
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest,
            kind: operation.kind.wire_code(),
            instance_public: Some(&resolved.instance.public_id),
            public_session: Some(&session.public_id),
            incarnation: Some(&resolved.instance.incarnation),
        };
        let decision_key = match decision {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
        };
        let admission = self.store.admit_approval(
            authority,
            &entry,
            public_id.as_str(),
            decision_key,
            now_unix_ms(),
        )?;
        let refusal = match admission {
            ApprovalAdmission::Inserted => None,
            ApprovalAdmission::Existing(row) => return duplicate_receipt(operation, &row, digest),
            ApprovalAdmission::AlreadyResolved => Some("approval_already_resolved"),
            ApprovalAdmission::Expired => Some("approval_expired"),
            ApprovalAdmission::Unavailable => Some("approval_unavailable"),
        };
        if let Some(detail) = refusal {
            return Ok(OperationReceipt {
                operation_id: operation.operation_id.clone(),
                state: ReceiptState::Denied,
                instance: Some(resolved.instance.public_id.clone()),
                session: Some(PublicSessionId::from_hex(&session.public_id)?),
                detail: Some(detail.into()),
                result: None,
            });
        }
        let attached = match self.registry.fence(
            &binding.authority,
            &resolved.instance.public_id,
            &resolved.instance.incarnation,
            resolved.instance.visibility_generation,
        ) {
            Ok(attached) => attached,
            Err(error) => {
                let detail = fence_failure_detail(&error);
                self.store.release_approval(authority, public_id.as_str())?;
                self.finish(
                    authority,
                    grant,
                    operation,
                    JournalState::FailedBeforeDispatch,
                    Some(RejectCode::StaleTarget),
                    Some(&detail),
                    None,
                )?;
                drop(permit);
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id.clone(),
                    state: ReceiptState::FailedBeforeDispatch,
                    instance: Some(resolved.instance.public_id.clone()),
                    session: Some(PublicSessionId::from_hex(&session.public_id)?),
                    detail: Some(detail),
                    result: None,
                });
            }
        };
        let request = ApprovalRequest {
            native_id: alias.native_id.clone(),
            session: NativeSessionId(alias.native_session.clone()),
            turn: alias.native_turn.clone().map(NativeTurnId),
            tool_name: alias.tool_name.clone(),
            call_id: alias.call_id.clone(),
            reason: alias.reason.clone(),
            version: alias.version,
            expires_at_unix_ms: alias.expires_at_unix_ms,
            native_guard: alias.native_guard.clone(),
        };
        let deadline = self.isolation.deadline(operation.deadline_ms);
        let call = attached
            .connection
            .resolve_approval(&request, decision.clone());
        let outcome = match tokio::time::timeout(deadline, call).await {
            Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
            Ok(Ok(outcome)) => NativeCallOutcome::from(outcome),
            Ok(Err(error)) => NativeCallOutcome::from_error(error),
        };
        let state = outcome.state();
        let code = outcome.code();
        let detail = outcome.detail();
        let result = outcome.result();
        drop(permit);
        let session_id = PublicSessionId::from_hex(&session.public_id)?;
        // The native decision was applied. If its alias outcome or the journal
        // row cannot be recorded, report the outcome as uncertain rather than
        // a definite failure that would make the device retry a decision the
        // source may already have honoured.
        let recorded = self
            .store
            .complete_approval(authority, public_id.as_str(), state_label(state))
            .map_err(HubError::from)
            .and_then(|()| {
                self.finish(
                    authority,
                    grant,
                    operation,
                    state,
                    code,
                    Some(&detail),
                    result.as_ref(),
                )
            });
        if recorded.is_err() {
            return Ok(unrecorded_outcome(
                operation,
                Some(resolved.instance.public_id.clone()),
                Some(session_id),
            ));
        }
        Ok(OperationReceipt {
            operation_id: operation.operation_id.clone(),
            state: receipt_state(state),
            instance: Some(resolved.instance.public_id.clone()),
            session: Some(session_id),
            detail: Some(detail),
            result,
        })
    }

    pub(crate) async fn dispatch_answer(
        &self,
        binding: &AuthorityBinding,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        resolved: &ResolvedTarget,
    ) -> HubResult<OperationReceipt> {
        let authority = binding.authority.as_str();
        let (public_id, answer) = match &operation.payload {
            OperationPayload::Question { public_id, answer } => (public_id, answer.clone()),
            OperationPayload::BatchQuestion(batch) => {
                let [item] = batch.answers.as_slice() else {
                    return Err(HubError::InvalidRequest(
                        "a single-item source requires one answer".into(),
                    ));
                };
                if item.id != batch.batch_id.as_str() {
                    return Err(HubError::InvalidRequest(
                        "answer belongs to another question".into(),
                    ));
                }
                (
                    &batch.batch_id,
                    QuestionAnswer {
                        selected: item.selected.clone(),
                        free_text: item.custom.clone(),
                    },
                )
            }
            _ => {
                return Err(HubError::InvalidRequest(
                    "question payload is missing".into(),
                ))
            }
        };
        let session = resolved.session.as_ref().ok_or(HubError::SessionNotFound)?;
        let alias = match self
            .store
            .question_by_public(authority, public_id.as_str())?
        {
            Some(alias) => alias,
            None => {
                return self.deny_error(
                    authority,
                    grant,
                    operation,
                    digest,
                    &HubError::QuestionNotFound,
                    Some(&resolved.instance.public_id),
                    Some(&session.public_id),
                    Some(&resolved.instance.incarnation),
                )
            }
        };
        if alias.registration != resolved.instance.registration
            || alias.incarnation != resolved.instance.incarnation
            || alias.public_session != session.public_id
            || alias.retired
            || !alias.active
        {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::QuestionNotFound,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        if let OperationPayload::BatchQuestion(batch) = &operation.payload {
            let expected = question_digest(&alias.public_id, alias.version);
            if batch.source_epoch != format!("questions:{}", session.public_id)
                || batch.version != alias.version as u64
                || batch.phase != crate::question::NativeQuestionPhase::Open
                || !bool::from(
                    expected
                        .as_bytes()
                        .ct_eq(hex::encode(&batch.digest).as_bytes()),
                )
            {
                return self.record_terminal(
                    authority,
                    grant,
                    operation,
                    digest,
                    JournalState::Rejected,
                    Some(RejectCode::Conflict),
                    "conflict",
                    Some(&resolved.instance.public_id),
                    Some(&session.public_id),
                    Some(&resolved.instance.incarnation),
                );
            }
        }
        // `answered_at` is set by a device answer; a native resolution records
        // only `outcome`. Either way the alias is decided and a stale answer
        // from a cached card must not be admitted or dispatched again.
        if alias.answered || alias.outcome.is_some() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::AlreadyDecided,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        if alias.expires_at_unix_ms <= now_unix_ms() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::Expired,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let answer = normalize_answer(&alias.options, &answer);
        if !valid_answer(
            &alias.options,
            alias.allows_free_text,
            alias.answers,
            &answer,
        ) {
            return Err(HubError::InvalidRequest(
                "answer does not fit the question options".into(),
            ));
        }
        let permit = self
            .isolation
            .try_begin_operation(&resolved.instance.public_id)?;
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest,
            kind: operation.kind.wire_code(),
            instance_public: Some(&resolved.instance.public_id),
            public_session: Some(&session.public_id),
            incarnation: Some(&resolved.instance.incarnation),
        };
        let admission =
            self.store
                .admit_answer(authority, &entry, public_id.as_str(), now_unix_ms())?;
        match admission {
            Admission::Inserted => {}
            Admission::Existing(row) => return duplicate_receipt(operation, &row, digest),
            Admission::DecisionTaken => {
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id.clone(),
                    state: ReceiptState::Denied,
                    instance: Some(resolved.instance.public_id.clone()),
                    session: Some(PublicSessionId::from_hex(&session.public_id)?),
                    detail: Some("already_answered".into()),
                    result: None,
                });
            }
        }
        let attached = match self.registry.fence(
            &binding.authority,
            &resolved.instance.public_id,
            &resolved.instance.incarnation,
            resolved.instance.visibility_generation,
        ) {
            Ok(attached) => attached,
            Err(error) => {
                let detail = fence_failure_detail(&error);
                self.store.release_question(authority, public_id.as_str())?;
                self.finish(
                    authority,
                    grant,
                    operation,
                    JournalState::FailedBeforeDispatch,
                    Some(RejectCode::StaleTarget),
                    Some(&detail),
                    None,
                )?;
                drop(permit);
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id.clone(),
                    state: ReceiptState::FailedBeforeDispatch,
                    instance: Some(resolved.instance.public_id.clone()),
                    session: Some(PublicSessionId::from_hex(&session.public_id)?),
                    detail: Some(detail),
                    result: None,
                });
            }
        };
        let request = QuestionRequest {
            native_id: alias.native_id.clone(),
            session: NativeSessionId(alias.native_session.clone()),
            turn: alias.native_turn.clone().map(NativeTurnId),
            prompt: alias.prompt.clone(),
            options: alias.options.clone(),
            allows_free_text: alias.allows_free_text,
            answers: alias.answers,
            version: alias.version,
            expires_at_unix_ms: alias.expires_at_unix_ms,
            native_guard: alias.native_guard.clone(),
        };
        let deadline = self.isolation.deadline(operation.deadline_ms);
        let call = attached.connection.answer_question(&request, answer);
        let outcome = match tokio::time::timeout(deadline, call).await {
            Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
            Ok(Ok(crate::ExecutionOutcome::Confirmed(_))) => {
                question::question_outcome(public_id, crate::question::QuestionAnswerPhase::Settled)
            }
            Ok(Ok(outcome)) => NativeCallOutcome::from(outcome),
            Ok(Err(error)) => NativeCallOutcome::from_error(error),
        };
        let state = outcome.state();
        let code = outcome.code();
        let detail = outcome.detail();
        let result = outcome.result();
        drop(permit);
        let session_id = PublicSessionId::from_hex(&session.public_id)?;
        // The native answer was applied. If its alias outcome or the journal
        // row cannot be recorded, report the outcome as uncertain rather than
        // a definite failure that would make the device answer a question the
        // source may already have accepted.
        let recorded = self
            .store
            .complete_question(authority, public_id.as_str(), state_label(state))
            .map_err(HubError::from)
            .and_then(|()| {
                self.finish(
                    authority,
                    grant,
                    operation,
                    state,
                    code,
                    Some(&detail),
                    result.as_ref(),
                )
            });
        if recorded.is_err() {
            return Ok(unrecorded_outcome(
                operation,
                Some(resolved.instance.public_id.clone()),
                Some(session_id),
            ));
        }
        Ok(OperationReceipt {
            operation_id: operation.operation_id.clone(),
            state: receipt_state(state),
            instance: Some(resolved.instance.public_id.clone()),
            session: Some(session_id),
            detail: Some(detail),
            result,
        })
    }

    pub(crate) async fn invoke(
        &self,
        authority: &str,
        operation: &RoutedOperation,
        resolved: &ResolvedTarget,
        attached: &AttachedInstance,
        deadline: Duration,
    ) -> NativeCallOutcome {
        if matches!(&operation.kind, OperationKind::ListInstances) {
            return match self.store.instances(authority) {
                Ok(rows) => {
                    let instances: Vec<serde_json::Value> = rows
                        .into_iter()
                        .filter(|row| row.checked)
                        .map(|row| {
                            serde_json::json!({
                                "instance_id": row.public_id,
                                "product_key": row.product_key,
                                "label": row.label,
                                "availability": row.availability,
                            })
                        })
                        .collect();
                    NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::json!({ "instances": instances }),
                    )
                }
                Err(error) => NativeCallOutcome::from_hub_error(&HubError::from(error)),
            };
        }
        if matches!(&operation.kind, OperationKind::ListSessions) {
            return match self
                .inventory
                .visible_sessions(authority, &resolved.instance)
            {
                Ok(rows) => {
                    let sessions: Vec<serde_json::Value> = rows
                        .into_iter()
                        .map(|row| {
                            serde_json::json!({
                                "session_id": row.public_id,
                                "title": row.title,
                                "updated_at_unix_ms": row.updated_at_unix_ms,
                                "stale": row.stale,
                                "verified_target": row.verified_target,
                            })
                        })
                        .collect();
                    NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::json!({ "sessions": sessions }),
                    )
                }
                Err(error) => NativeCallOutcome::from_hub_error(&error),
            };
        }
        if matches!(&operation.kind, OperationKind::CreateSession) {
            let (cwd, workspace, preset) = match &operation.payload {
                OperationPayload::Create {
                    cwd,
                    workspace,
                    preset,
                    ..
                } => (cwd.clone(), workspace.clone(), preset.clone()),
                _ => (None, None, None),
            };
            let request = crate::CreateRequest {
                request_id: operation.operation_id.clone(),
                preferred_session: resolved
                    .session
                    .as_ref()
                    .map(|session| NativeSessionId(session.native_id.clone())),
                cwd: cwd.clone(),
                workspace,
                preset,
            };
            let call = attached.connection.create_session(request);
            let created = match tokio::time::timeout(deadline, call).await {
                Err(_) => return NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Err(error)) => return NativeCallOutcome::from_error(error),
                Ok(Ok(created)) => created,
            };
            let store_scope = match &resolved.instance.store {
                StoreKind::Isolated => None,
                StoreKind::Shared { store_id, .. } => Some(store_id.clone()),
            };
            // A preferred ID may be ineligible in the source. Only preserve
            // its metadata when the adapter confirms that exact native ID.
            let reused = resolved
                .session
                .as_ref()
                .filter(|session| session.native_id == created.native_id.0);
            let summary = SessionSummary {
                native_id: created.native_id.clone(),
                title: if created.title.is_empty() {
                    reused.map_or_else(|| "New session".into(), |session| session.title.clone())
                } else {
                    created.title
                },
                cwd: reused.map_or(cwd, |session| session.cwd.clone()),
                updated_at_unix_ms: now_unix_ms(),
                scope: ScopeProof {
                    store_id: store_scope.clone(),
                    proved_membership: true,
                    evidence: "created on the selected instance".into(),
                },
                verified_target: true,
                running: false,
                queued_prompts: 0,
                archived: false,
                needs_confirmation: false,
            };
            let generation = resolved.instance.visibility_generation;
            match self.store.upsert_created_session(
                authority,
                &resolved.instance.registration,
                generation,
                &resolved.instance.incarnation,
                &summary,
                None,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    // The adapter already confirmed the native session. A Host
                    // race that prevents persisting its alias cannot prove the
                    // source effect was undone, so report an uncertain outcome
                    // and never replay the creation.
                    return NativeCallOutcome::Unknown(
                        "the instance changed after the session was created".into(),
                    );
                }
                Err(error) => return NativeCallOutcome::from_hub_error(&error.into()),
            }
            let public = match self.store.session_by_native(
                authority,
                &resolved.instance.registration,
                &created.native_id.0,
            ) {
                Ok(Some(row)) => row.public_id,
                _ => {
                    return NativeCallOutcome::Unknown(
                        "the created session could not be confirmed".into(),
                    )
                }
            };
            return NativeCallOutcome::Value(
                ReceiptState::Confirmed,
                serde_json::json!({
                    "session_id": public,
                    "agent_id": resolved.instance.public_id,
                    "warning": created.warning,
                }),
            );
        }
        if matches!(&operation.kind, OperationKind::Fork) {
            let parent = match &resolved.session {
                Some(session) => session,
                None => {
                    return NativeCallOutcome::rejected(
                        RejectCode::InvalidRequest,
                        "fork requires a parent session",
                    )
                }
            };
            let command = match native_command(operation, parent) {
                Ok(command) => command,
                Err(error) => return NativeCallOutcome::from_hub_error(&error),
            };
            let call = attached.connection.execute(command);
            let outcome = match tokio::time::timeout(deadline, call).await {
                Err(_) => return NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Err(error)) => return NativeCallOutcome::from_error(error),
                Ok(Ok(outcome)) => outcome,
            };
            let (child, warning) = match outcome {
                crate::types::ExecutionOutcome::Confirmed(receipt) => {
                    (receipt.native_receipt, receipt.lifecycle_warning)
                }
                crate::types::ExecutionOutcome::Rejected { code, detail } => {
                    return NativeCallOutcome::rejected(code, detail)
                }
                crate::types::ExecutionOutcome::Unknown { detail } => {
                    return NativeCallOutcome::Unknown(detail)
                }
            };
            if child == parent.native_id || child.is_empty() {
                return NativeCallOutcome::Unknown("source did not confirm a distinct fork".into());
            }
            let summary = SessionSummary {
                native_id: NativeSessionId(child),
                title: format!("{} (fork)", parent.title),
                cwd: parent.cwd.clone(),
                updated_at_unix_ms: now_unix_ms(),
                scope: ScopeProof {
                    store_id: parent.scope_store_id.clone(),
                    proved_membership: true,
                    evidence: "forked from the selected instance".into(),
                },
                verified_target: true,
                running: false,
                queued_prompts: 0,
                archived: false,
                needs_confirmation: false,
            };
            let generation = resolved.instance.visibility_generation;
            match self.store.upsert_created_session(
                authority,
                &resolved.instance.registration,
                generation,
                &resolved.instance.incarnation,
                &summary,
                Some(&parent.public_id),
            ) {
                Ok(true) => {}
                Ok(false) => {
                    // The native child exists; losing the Host alias after that
                    // confirmation is uncertain, not a definite rejection.
                    return NativeCallOutcome::Unknown(
                        "the instance changed after the session was forked".into(),
                    );
                }
                Err(error) => return NativeCallOutcome::from_hub_error(&error.into()),
            }
            let public = match self.store.session_by_native(
                authority,
                &resolved.instance.registration,
                &summary.native_id.0,
            ) {
                Ok(Some(row)) => row.public_id,
                _ => {
                    return NativeCallOutcome::Unknown(
                        "the forked session could not be confirmed".into(),
                    )
                }
            };
            return NativeCallOutcome::Value(
                ReceiptState::Confirmed,
                serde_json::json!({
                    "session_id": public,
                    "parent_session_id": parent.public_id,
                    "instance_id": resolved.instance.public_id,
                    "warning": warning,
                }),
            );
        }
        if matches!(&operation.kind, OperationKind::ListModels) {
            let native = resolved
                .session
                .as_ref()
                .map(|session| NativeSessionId(session.native_id.clone()))
                .unwrap_or_else(|| NativeSessionId(String::new()));
            let call = attached.connection.models(&native);
            return match tokio::time::timeout(deadline, call).await {
                Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Ok(catalog)) => NativeCallOutcome::Value(
                    ReceiptState::Confirmed,
                    serde_json::to_value(catalog).unwrap_or(serde_json::Value::Null),
                ),
                Ok(Err(error)) => NativeCallOutcome::from_error(error),
            };
        }
        if matches!(&operation.kind, OperationKind::ListComposerCommands) {
            // A source that cannot prove a catalog answers `Unsupported`; that
            // maps to a typed `unsupported_capability` reply instead of an
            // empty (fabricated) catalog.
            let native = resolved
                .session
                .as_ref()
                .map(|session| NativeSessionId(session.native_id.clone()));
            let call = attached.connection.composer_commands(native.as_ref());
            return match tokio::time::timeout(deadline, call).await {
                Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Ok(commands)) => NativeCallOutcome::Value(
                    ReceiptState::Confirmed,
                    serde_json::to_value(commands).unwrap_or(serde_json::Value::Null),
                ),
                Ok(Err(error)) => NativeCallOutcome::from_error(error),
            };
        }
        let session = match &resolved.session {
            Some(session) => session,
            None => {
                return NativeCallOutcome::rejected(
                    RejectCode::InvalidRequest,
                    "operation requires a session",
                )
            }
        };
        match &operation.kind {
            OperationKind::ReadHistory => {
                let (cursor, cut, limit, max_bytes, exact) = match &operation.payload {
                    OperationPayload::ReadHistory {
                        cursor,
                        cut,
                        limit,
                        max_bytes,
                        exact,
                    } => (
                        cursor.clone(),
                        cut.clone(),
                        *limit,
                        *max_bytes,
                        exact.clone(),
                    ),
                    _ => (None, None, 50, 0, None),
                };
                let limit = limit.clamp(1, 200);
                let native = NativeSessionId(session.native_id.clone());
                if let Some(exact) = exact {
                    let call = attached.connection.read_history_exact(&native, &exact);
                    match tokio::time::timeout(deadline, call).await {
                        Err(_) => return NativeCallOutcome::Unknown("deadline exceeded".into()),
                        Ok(Ok(message)) => {
                            let page = crate::HistoryPage {
                                head_cursor: None,
                                messages: message.into_iter().collect(),
                                next_cursor: None,
                                complete: true,
                            };
                            return NativeCallOutcome::Value(
                                ReceiptState::Confirmed,
                                serde_json::to_value(page).unwrap_or(serde_json::Value::Null),
                            );
                        }
                        Ok(Err(AdapterError::Unsupported)) => {}
                        Ok(Err(error)) => return NativeCallOutcome::from_read_error(error),
                    }
                }
                let call = attached
                    .connection
                    .read_history_budgeted(&native, cursor, cut, limit, max_bytes);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(page)) => {
                        // `HistoryRead.max_messages` is a Core security bound:
                        // Core rejects a page with more messages than it asked
                        // for ("history page exceeded its bound"). The Host
                        // must never forward an adapter page above the bound
                        // it requested, and it must not silently drop rows
                        // either (that would rewrite committed history and
                        // break cursor continuity), so it fails the read
                        // explicitly with the documented `payload_too_large`.
                        // The bound also covers the paged fallback an exact
                        // read takes when the adapter cannot answer exactly;
                        // the exact page is requested wide but still must not
                        // exceed the bound the Host asked for.
                        if page.messages.len() > limit {
                            return NativeCallOutcome::from_read_error(AdapterError::Rejected(
                                RejectCode::PayloadTooLarge,
                            ));
                        }
                        NativeCallOutcome::Value(
                            ReceiptState::Confirmed,
                            serde_json::to_value(page).unwrap_or(serde_json::Value::Null),
                        )
                    }
                    Ok(Err(error)) => NativeCallOutcome::from_read_error(error),
                }
            }
            OperationKind::ReadMessageReply => {
                let submitted = match &operation.payload {
                    OperationPayload::MessageReply { submitted } => submitted.as_str(),
                    _ => {
                        return NativeCallOutcome::rejected(
                            RejectCode::InvalidRequest,
                            "message reply requires a submitted id",
                        )
                    }
                };
                // The send journal is the authoritative submission index. A
                // confirmed send records its native identity; a row that never
                // reached that point stays pending or uncertain.
                if let Ok(Some(row)) =
                    self.store
                        .journal_for_session(authority, submitted, &session.public_id)
                {
                    match row.state {
                        JournalState::Admitted => {
                            return NativeCallOutcome::Value(
                                ReceiptState::Confirmed,
                                serde_json::json!({"state": "pending"}),
                            )
                        }
                        JournalState::Confirmed => {
                            if let Some(raw) = row.result.as_deref() {
                                if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                                    let message_id =
                                        value.get("message_id").and_then(|value| value.as_str());
                                    let source_locator = value
                                        .get("source_locator")
                                        .and_then(|value| value.as_str());
                                    let projection_id =
                                        value.get("projection_id").and_then(|value| value.as_str());
                                    if let (
                                        Some(message_id),
                                        Some(source_locator),
                                        Some(projection_id),
                                    ) = (message_id, source_locator, projection_id)
                                    {
                                        return NativeCallOutcome::Value(
                                            ReceiptState::Confirmed,
                                            serde_json::json!({
                                                "state": "committed",
                                                "message_id": message_id,
                                                "source_locator": source_locator,
                                                "projection_id": projection_id,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                        _ => {
                            // Rejected, denied and pre-dispatch-failed sends are
                            // definitive, but the wire reply vocabulary has no
                            // "not sent" state and Core reports a terminal send
                            // without a message id as Uncertain. Folding them
                            // into UNCERTAIN preserves that contract; the
                            // definitive rejection stays on the send result.
                            return NativeCallOutcome::Value(
                                ReceiptState::Confirmed,
                                serde_json::json!({"state": "uncertain"}),
                            );
                        }
                    }
                }
                let native = NativeSessionId(session.native_id.clone());
                let call = attached.connection.read_message_reply(&native, submitted);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(evidence)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(evidence).unwrap_or(serde_json::Value::Null),
                    ),
                    // The Hub may still answer from its journal; a source that
                    // cannot correlate the submission is honestly uncertain.
                    Ok(Err(AdapterError::Unsupported)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::json!({"state": "uncertain"}),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            OperationKind::ReadState | OperationKind::ReadModel => {
                let native = NativeSessionId(session.native_id.clone());
                let call = attached.connection.read_state(&native);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(state)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(state).unwrap_or(serde_json::Value::Null),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            OperationKind::QueueList => {
                let native = NativeSessionId(session.native_id.clone());
                let call = attached.connection.queue(&native);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(entries)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(entries).unwrap_or(serde_json::Value::Null),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            _ => {
                let command = match native_command(operation, session) {
                    Ok(command) => command,
                    Err(error) => return NativeCallOutcome::from_hub_error(&error),
                };
                let call = attached.connection.execute(command);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(crate::types::ExecutionOutcome::Rejected {
                        code: RejectCode::InvalidRequest,
                        ..
                    })) if operation.kind == OperationKind::SetModel => {
                        NativeCallOutcome::Rejected(
                            RejectCode::InvalidRequest,
                            "invalid_request".into(),
                        )
                    }
                    Ok(Ok(crate::types::ExecutionOutcome::Rejected {
                        code: RejectCode::Conflict,
                        ..
                    })) if operation.kind == OperationKind::QueuePromote => {
                        NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into())
                    }
                    Ok(Ok(outcome)) => NativeCallOutcome::from(outcome),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
        }
    }

    pub(crate) fn finish_native(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        outcome: NativeCallOutcome,
        instance: Option<String>,
        session: Option<PublicSessionId>,
    ) -> HubResult<OperationReceipt> {
        let state = outcome.state();
        let code = outcome.code();
        let detail = outcome.detail();
        let mut result = outcome.result();
        // An attachment open mints a public handle bound to this grant,
        // session and incarnation; the native handle never leaves the Host, and
        // the durable receipt stores only the public handle so recovery returns
        // the same usable value.
        if state == JournalState::Confirmed && operation.kind == OperationKind::AttachmentOpen {
            if let Some(native_handle) = result
                .as_ref()
                .and_then(|value| value.get("native_receipt"))
                .and_then(|value| value.as_str())
            {
                if let (Some(instance), Some(session)) = (instance.as_deref(), session.as_ref()) {
                    if let Ok(Some(row)) = self.store.instance_by_public(authority, instance) {
                        let handle = random_hex(16);
                        self.store.insert_attachment(
                            authority,
                            &handle,
                            &grant.grant_id,
                            &row.registration,
                            &row.incarnation,
                            session.as_str(),
                            native_handle,
                            row.visibility_generation,
                        )?;
                        result = Some(serde_json::json!({ "handle": handle }));
                    }
                }
            }
        }
        if state == JournalState::Confirmed && operation.kind == OperationKind::AttachmentClose {
            if let OperationPayload::AttachmentClose { handle, .. } = &operation.payload {
                self.store.close_attachment(authority, handle)?;
            }
        }
        let persisted = self.finish(
            authority,
            grant,
            operation,
            state,
            code,
            Some(&detail),
            result.as_ref(),
        );
        if persisted.is_err() {
            // The adapter already ran (or was invoked and may have run); an
            // unrecorded terminal outcome must never surface as a definite
            // failure or as a settled success the journal cannot back.
            return Ok(unrecorded_outcome(operation, instance, session));
        }
        Ok(OperationReceipt {
            operation_id: operation.operation_id.clone(),
            state: receipt_state(state),
            instance,
            session,
            detail: Some(detail),
            result,
        })
    }
}
