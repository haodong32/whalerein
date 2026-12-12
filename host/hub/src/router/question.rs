//! Resolve public batches against the current, scoped native question inventory.

use super::*;
use crate::question::{
    wire_question_items, BatchAnswer, NativeQuestionBatch, NativeQuestionInventory,
    NativeQuestionItem, NativeQuestionPhase, QuestionAnswerPhase, QuestionCommandReceipt,
    QUESTION_DETAIL_BYTES,
};

use tokio::sync::oneshot;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OpenAnswerKey {
    authority: String,
    pub grant: String,
    session: String,
    command: String,
}

#[derive(Default)]
pub(super) struct OpenAnswers(Mutex<BTreeMap<OpenAnswerKey, oneshot::Sender<()>>>);

impl OpenAnswers {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<OpenAnswerKey, oneshot::Sender<()>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn cancel_where(&self, matches: impl Fn(&OpenAnswerKey) -> bool) {
        self.entries().retain(|key, _| !matches(key));
    }

    /// Snapshot claims submitted before interrupt dispatch so a later answer
    /// for the same session cannot be cancelled by the earlier interrupt.
    pub(super) fn in_session(
        &self,
        authority: &str,
        session: &PublicSessionId,
    ) -> Vec<OpenAnswerKey> {
        self.entries()
            .keys()
            .filter(|key| key.authority == authority && key.session == session.as_str())
            .cloned()
            .collect()
    }

    pub(super) fn cancel_snapshot(&self, keys: Vec<OpenAnswerKey>) {
        let mut entries = self.entries();
        for key in keys {
            entries.remove(&key);
        }
    }

    fn track(&self, key: OpenAnswerKey) -> (OpenAnswer<'_>, oneshot::Receiver<()>) {
        let (send, receive) = oneshot::channel();
        self.entries().insert(key.clone(), send);
        (OpenAnswer { owner: self, key }, receive)
    }
}

struct OpenAnswer<'a> {
    owner: &'a OpenAnswers,
    key: OpenAnswerKey,
}

impl Drop for OpenAnswer<'_> {
    fn drop(&mut self) {
        self.owner.entries().remove(&self.key);
    }
}

pub(crate) struct RoutedQuestionInventory {
    binding: AuthorityBinding,
    authority: String,
    grant: String,
    scope: QuestionScope,
    pub inventory: NativeQuestionInventory,
}

struct QuestionScope {
    session: PublicSessionId,
    instance: String,
    incarnation: String,
    visibility_generation: u64,
}

impl QuestionScope {
    fn new(session: PublicSessionId, instance: &InstanceRow) -> Self {
        Self {
            session,
            instance: instance.public_id.clone(),
            incarnation: instance.incarnation.clone(),
            visibility_generation: instance.visibility_generation,
        }
    }

    fn batch_id(&self, authority: &str, batch: &NativeQuestionBatch) -> PublicQuestionId {
        // Domain separation and length framing keep identities distinct even
        // when a source reuses a native call ID after a restart or on a fork.
        let mut digest = Sha256::new();
        for part in [
            "whalerein/native-question/v1",
            authority,
            self.instance.as_str(),
            self.incarnation.as_str(),
            self.session.as_str(),
            batch.source_epoch.as_str(),
            batch.native_id.as_str(),
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        let hex = hex::encode(digest.finalize());
        PublicQuestionId::from_hex(&hex[..32]).expect("valid public question ID")
    }
}

impl RoutedQuestionInventory {
    pub fn public_session(&self) -> &PublicSessionId {
        &self.scope.session
    }

    pub fn batch_id(&self, batch: &NativeQuestionBatch) -> PublicQuestionId {
        self.scope.batch_id(&self.authority, batch)
    }

    pub fn cursor_scope(&self) -> [u8; 32] {
        let mut scope = Sha256::new();
        for field in [
            self.authority.as_str(),
            self.grant.as_str(),
            self.scope.instance.as_str(),
            self.scope.incarnation.as_str(),
            self.scope.session.as_str(),
        ] {
            scope.update((field.len() as u64).to_be_bytes());
            scope.update(field.as_bytes());
        }
        scope.finalize().into()
    }
}

pub(crate) fn question_guard(batch: &NativeQuestionBatch) -> Vec<u8> {
    Sha256::digest(batch.native_guard.as_bytes()).to_vec()
}

impl Hub {
    /// A passive read never claims a question. Adapters without native batches
    /// keep serving their existing per-item aliases.
    pub(crate) async fn read_question_inventory(
        &self,
        device: &DeviceId,
        id: &PublicSessionId,
    ) -> HubResult<Option<RoutedQuestionInventory>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read)
            && !grant.rights.allows(crate::types::Right::Approve)
        {
            return Err(HubError::RightDenied);
        }
        let authority = binding.authority.as_str().to_owned();
        let session = self
            .store
            .session_by_public(&authority, id.as_str())?
            .ok_or(HubError::SessionNotFound)?;
        let instance = self.instance_for_session(&binding.authority, &session)?;
        if !instance.checked {
            return Err(HubError::NotChecked);
        }
        if !session.active || session.incarnation != instance.incarnation {
            return Err(HubError::StaleTarget);
        }
        if !self.inventory.is_visible(&authority, &instance, &session)? {
            return Err(HubError::ScopeDenied);
        }
        let attached = self.registry.fence(
            &binding.authority,
            &instance.public_id,
            &instance.incarnation,
            instance.visibility_generation,
        )?;
        if !attached.connection.supports_question_inventory() {
            return Err(HubError::Unsupported);
        }
        if !attached.connection.supports_question_batches() {
            return Ok(None);
        }
        let _permit = self.isolation.try_begin_operation(&instance.public_id)?;
        let native = NativeSessionId(session.native_id);
        let inventory = tokio::time::timeout(
            self.isolation.deadline(0),
            attached.connection.question_batches(&native),
        )
        .await
        .map_err(|_| HubError::Offline)?
        .map_err(|error| match error {
            AdapterError::Unsupported => HubError::Unsupported,
            AdapterError::Unauthorized => HubError::ScopeDenied,
            _ => HubError::Offline,
        })?;
        if inventory
            .batches
            .iter()
            .any(|batch| batch.session != native)
        {
            return Err(HubError::Adapter(
                "question inventory scope mismatch".into(),
            ));
        }
        if self.authority.require()? != binding
            || self.grants.authenticate(&binding, device)?.grant_id != grant.grant_id
        {
            return Err(HubError::StaleTarget);
        }
        self.registry.fence(
            &binding.authority,
            &instance.public_id,
            &instance.incarnation,
            instance.visibility_generation,
        )?;
        Ok(Some(RoutedQuestionInventory {
            binding,
            authority,
            grant: grant.grant_id,
            scope: QuestionScope::new(id.clone(), &instance),
            inventory,
        }))
    }

    pub(crate) async fn read_question_content(
        &self,
        device: &DeviceId,
        view: &RoutedQuestionInventory,
        batch: &NativeQuestionBatch,
    ) -> HubResult<Option<Vec<whalerein_proto::QuestionItem>>> {
        if batch.deferred_content.is_none() {
            return Ok(wire_question_items(&batch.questions));
        }
        let fence = || {
            if self.authority.require()? != view.binding
                || self.grants.authenticate(&view.binding, device)?.grant_id != view.grant
            {
                return Err(HubError::StaleTarget);
            }
            self.registry.fence(
                &view.binding.authority,
                &view.scope.instance,
                &view.scope.incarnation,
                view.scope.visibility_generation,
            )
        };
        let attached = fence()?;
        let _permit = self.isolation.try_begin_operation(&view.scope.instance)?;
        let result = tokio::time::timeout(
            self.isolation.deadline(0),
            question_content(attached.connection.as_ref(), batch),
        )
        .await
        .map_err(|_| HubError::Offline)?;
        fence()?;
        match result {
            Ok(items) => Ok(wire_question_items(&items)),
            Err(AdapterError::ResponseTooLarge) => Ok(None),
            Err(AdapterError::Unauthorized) => Err(HubError::ScopeDenied),
            Err(_) => Err(HubError::Offline),
        }
    }
}

async fn question_content(
    connection: &dyn crate::adapter::AgentConnection,
    batch: &NativeQuestionBatch,
) -> Result<Vec<NativeQuestionItem>, AdapterError> {
    let Some(detail) = batch.deferred_content else {
        return Ok(batch.questions.clone());
    };
    if detail.minimum_wire_bytes > QUESTION_DETAIL_BYTES {
        return Err(AdapterError::ResponseTooLarge);
    }
    connection.question_content(batch, detail).await
}

impl Hub {
    pub(crate) fn cancel_question_answer(
        &self,
        device: &DeviceId,
        session: &PublicSessionId,
        command: &str,
    ) -> HubResult<bool> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve) {
            return Err(HubError::RightDenied);
        }
        let key = OpenAnswerKey {
            authority: binding.authority.as_str().into(),
            grant: grant.grant_id,
            session: session.as_str().into(),
            command: command.into(),
        };
        Ok(self.open_answers.entries().remove(&key).is_some())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn answer_batch(
        &self,
        binding: &AuthorityBinding,
        device: &DeviceId,
        grant: &Grant,
        instance: &InstanceRow,
        session: &SessionRow,
        attached: &AttachedInstance,
        command: &str,
        answer: &BatchAnswer,
    ) -> NativeCallOutcome {
        if !attached.connection.supports_question_batches() {
            return NativeCallOutcome::Rejected(RejectCode::Unsupported, "unsupported".into());
        }
        let Ok(public) = PublicSessionId::from_hex(&session.public_id) else {
            return NativeCallOutcome::Rejected(
                RejectCode::Internal,
                "invalid session identity".into(),
            );
        };
        let native = NativeSessionId(session.native_id.clone());
        let scope = QuestionScope::new(public, instance);
        let inventory = match attached.connection.question_batches(&native).await {
            Ok(inventory) => inventory,
            Err(error) => return NativeCallOutcome::from_error(error),
        };
        let Some(batch) = inventory.batches.iter().find(|batch| {
            batch.session == native
                && scope.batch_id(binding.authority.as_str(), batch) == answer.batch_id
        }) else {
            return NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into());
        };
        let phase = match batch.phase {
            NativeQuestionPhase::Open => QuestionAnswerPhase::Settled,
            NativeQuestionPhase::Continued => QuestionAnswerPhase::ReplyQueued,
            NativeQuestionPhase::ReplyQueued => {
                return NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into());
            }
        };
        if !batch.answerable
            || batch.source_epoch != answer.source_epoch
            || batch.version != answer.version
            || batch.phase != answer.phase
            || !bool::from(question_guard(batch).ct_eq(&answer.digest))
        {
            return NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into());
        }
        let questions = match question_content(attached.connection.as_ref(), batch).await {
            Ok(questions) if wire_question_items(&questions).is_some() => questions,
            Ok(_) | Err(AdapterError::ResponseTooLarge) => {
                return NativeCallOutcome::Rejected(
                    RejectCode::PayloadTooLarge,
                    "payload_too_large".into(),
                );
            }
            Err(error) => return NativeCallOutcome::from_error(error),
        };
        if answer.answers.len() != questions.len()
            || answer.answers.iter().enumerate().any(|(index, item)| {
                !questions.iter().any(|question| question.id == item.id)
                    || answer.answers[..index]
                        .iter()
                        .any(|earlier| earlier.id == item.id)
            })
        {
            return NativeCallOutcome::Rejected(
                RejectCode::InvalidRequest,
                "invalid_request".into(),
            );
        }
        let (_open, cancelled) = if batch.phase == NativeQuestionPhase::Open
            && attached.connection.supports_question_answer_cancellation()
        {
            let key = OpenAnswerKey {
                authority: binding.authority.as_str().into(),
                grant: grant.grant_id.clone(),
                session: session.public_id.clone(),
                command: command.into(),
            };
            let (entry, receiver) = self.open_answers.track(key);
            (Some(entry), Some(receiver))
        } else {
            (None, None)
        };
        // Reading the source may have overlapped a revocation or replacement.
        // Recheck both fences immediately before handing off the mutation.
        if self.authority.require().ok().as_ref() != Some(binding)
            || self
                .grants
                .authenticate(binding, device)
                .ok()
                .as_ref()
                .map(|current| &current.grant_id)
                != Some(&grant.grant_id)
            || self
                .registry
                .fence(
                    &binding.authority,
                    &instance.public_id,
                    &instance.incarnation,
                    instance.visibility_generation,
                )
                .is_err()
        {
            return NativeCallOutcome::Rejected(RejectCode::StaleTarget, "stale_target".into());
        }
        match attached
            .connection
            .answer_question_batch(batch, &answer.answers, cancelled)
            .await
        {
            Ok(crate::ExecutionOutcome::Confirmed(_)) => question_outcome(&answer.batch_id, phase),
            Ok(crate::ExecutionOutcome::Rejected { code, .. }) => {
                NativeCallOutcome::Rejected(code, code.wire_code().into())
            }
            Ok(outcome) => NativeCallOutcome::from(outcome),
            Err(error) => NativeCallOutcome::from_error(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn cancel_batch(
        &self,
        binding: &AuthorityBinding,
        device: &DeviceId,
        grant: &Grant,
        instance: &InstanceRow,
        session: &SessionRow,
        attached: &crate::AttachedInstance,
        cancel: &crate::question::BatchCancel,
    ) -> NativeCallOutcome {
        if !attached.connection.supports_question_batches() {
            return NativeCallOutcome::Rejected(
                RejectCode::Unsupported,
                "unsupported_capability".into(),
            );
        }
        let Ok(public) = PublicSessionId::from_hex(&session.public_id) else {
            return NativeCallOutcome::Rejected(
                RejectCode::InvalidRequest,
                "invalid_request".into(),
            );
        };
        let native = NativeSessionId(session.native_id.clone());
        let scope = QuestionScope::new(public, instance);
        let inventory = match attached.connection.question_batches(&native).await {
            Ok(inventory) => inventory,
            Err(error) => return NativeCallOutcome::from_error(error),
        };
        let Some(batch) = inventory.batches.iter().find(|batch| {
            batch.session == native
                && scope.batch_id(binding.authority.as_str(), batch) == cancel.batch_id
        }) else {
            return NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into());
        };
        if batch.phase != NativeQuestionPhase::Open {
            return NativeCallOutcome::Rejected(
                RejectCode::Unsupported,
                "unsupported_capability".into(),
            );
        }
        if !batch.answerable
            || batch.source_epoch != cancel.source_epoch
            || batch.version != cancel.version
            || !bool::from(question_guard(batch).ct_eq(&cancel.digest))
        {
            return NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into());
        }
        if self.authority.require().ok().as_ref() != Some(binding)
            || self
                .grants
                .authenticate(binding, device)
                .ok()
                .as_ref()
                .map(|current| &current.grant_id)
                != Some(&grant.grant_id)
            || self
                .registry
                .fence(
                    &binding.authority,
                    &instance.public_id,
                    &instance.incarnation,
                    instance.visibility_generation,
                )
                .is_err()
        {
            return NativeCallOutcome::Rejected(RejectCode::StaleTarget, "stale_target".into());
        }
        match attached.connection.cancel_question_batch(batch).await {
            Ok(crate::ExecutionOutcome::Confirmed(_)) => {
                question_outcome(&cancel.batch_id, QuestionAnswerPhase::Settled)
            }
            Ok(crate::ExecutionOutcome::Rejected { code, .. }) => {
                NativeCallOutcome::Rejected(code, code.wire_code().into())
            }
            Ok(outcome) => NativeCallOutcome::from(outcome),
            Err(error) => NativeCallOutcome::from_error(error),
        }
    }
}

pub(super) fn question_outcome(
    id: &PublicQuestionId,
    phase: QuestionAnswerPhase,
) -> NativeCallOutcome {
    NativeCallOutcome::Value(
        ReceiptState::Confirmed,
        serde_json::to_value(QuestionCommandReceipt {
            batch_id: id.clone(),
            phase,
        })
        .expect("serializable question receipt"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot::error::TryRecvError;

    #[test]
    fn interrupt_snapshot_only_cancels_the_existing_answers_in_its_session() {
        let answers = OpenAnswers::default();
        let target = PublicSessionId::generate();
        let other = PublicSessionId::generate();
        let key = |authority: &str, session: &PublicSessionId, command: &str| OpenAnswerKey {
            authority: authority.into(),
            grant: "grant".into(),
            session: session.as_str().into(),
            command: command.into(),
        };

        let (_open, mut first) = answers.track(key("current", &target, "in-flight"));
        let (_other, mut other_session) = answers.track(key("current", &other, "outside-session"));
        let (_external, mut other_authority) =
            answers.track(key("external", &target, "outside-authority"));
        let interrupted = answers.in_session("current", &target);
        let (_late, mut late) = answers.track(key("current", &target, "later"));

        answers.cancel_snapshot(interrupted);
        assert_eq!(first.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(late.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(other_session.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(other_authority.try_recv(), Err(TryRecvError::Empty));
    }
}
