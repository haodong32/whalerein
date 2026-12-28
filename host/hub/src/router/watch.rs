//! Admit one session watch and project fenced source events to public aliases.

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::adapter::WatchStream;
use crate::error::{HubError, HubResult};
use crate::registry::Registry;
use crate::store::Store;
use crate::types::{
    DeviceId, Interests, NativeSessionId, OperationKind, PublicApprovalId, PublicQuestionId,
    PublicSessionId, SourceEvent,
};

use super::{
    question_digest, routed_approval, watch_start_error, AuthorityBinding, Grant, Hub, InstanceRow,
    RoutedEvent, RoutedQuestion, SessionRow, WatchHandle,
};

struct WatchTarget {
    binding: AuthorityBinding,
    grant: Grant,
    instance: InstanceRow,
    session: SessionRow,
}

impl Hub {
    pub(crate) fn check_watch_access(
        &self,
        device: &DeviceId,
        session: &PublicSessionId,
    ) -> HubResult<()> {
        self.watch_target(device, session).map(|_| ())
    }

    /// Read the authoritative native running state for one watched session.
    /// Bounded to a short timeout so watch/check_versions never stalls.
    pub(crate) async fn session_run_phase(
        &self,
        device: &DeviceId,
        session: &PublicSessionId,
    ) -> HubResult<bool> {
        let target = self.watch_target(device, session)?;
        let attached = self.registry.fence(
            &target.binding.authority,
            &target.instance.public_id,
            &target.instance.incarnation,
            target.instance.visibility_generation,
        )?;
        let native = NativeSessionId(target.session.native_id);
        let state = tokio::time::timeout(
            std::time::Duration::from_millis(750),
            attached.connection.read_state(&native),
        )
        .await
        .map_err(|_| HubError::Offline)?
        .map_err(|_| HubError::Offline)?;
        // DSH reports "running" for a live turn; Codex reports "active".
        Ok(matches!(state.phase.as_str(), "running" | "active"))
    }

    fn watch_target(
        &self,
        device: &DeviceId,
        public_session: &PublicSessionId,
    ) -> HubResult<WatchTarget> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Watch) {
            return Err(HubError::RightDenied);
        }
        let authority = binding.authority.as_str();
        let session = self
            .store
            .session_by_public(authority, public_session.as_str())?
            .ok_or(HubError::SessionNotFound)?;
        if !session.active {
            return Err(HubError::StaleTarget);
        }
        let instance = self
            .store
            .instance_by_public(authority, &session.agent_id)?
            .ok_or(HubError::InstanceNotFound)?;
        if !instance.checked {
            return Err(HubError::NotChecked);
        }
        if session.incarnation != instance.incarnation {
            return Err(HubError::StaleTarget);
        }
        if !self.inventory.is_visible(authority, &instance, &session)? {
            return Err(HubError::ScopeDenied);
        }
        if !instance.capabilities.contains(&OperationKind::Watch) {
            return Err(HubError::Unsupported);
        }
        Ok(WatchTarget {
            binding,
            grant,
            instance,
            session,
        })
    }

    /// Open a scoped watch for one visible session.
    ///
    /// The caller owns the watch through its receiver. Drop the receiver to
    /// stop forwarding events and release the source's watch permit, even
    /// when the source has gone idle.
    pub async fn watch(
        &self,
        device: &DeviceId,
        public_session: &PublicSessionId,
    ) -> HubResult<WatchHandle> {
        self.watch_inner(device, public_session, false).await
    }

    /// Open a scoped watch for the transport router, waiting briefly for a
    /// local watch permit if a superseded watch is still winding down, without
    /// ever retrying a remote adapter `Busy` or `Conflict` rejection.
    pub(crate) async fn watch_with_permit_wait(
        &self,
        device: &DeviceId,
        public_session: &PublicSessionId,
    ) -> HubResult<WatchHandle> {
        self.watch_inner(device, public_session, true).await
    }

    async fn watch_inner(
        &self,
        device: &DeviceId,
        public_session: &PublicSessionId,
        wait_for_permit: bool,
    ) -> HubResult<WatchHandle> {
        let (target, attached, watch_permit) = if wait_for_permit {
            let mut attempts = 0u8;
            loop {
                let target = self.watch_target(device, public_session)?;
                let _ = self.registry.fence(
                    &target.binding.authority,
                    &target.instance.public_id,
                    &target.instance.incarnation,
                    target.instance.visibility_generation,
                )?;
                match self.isolation.begin_watch(&target.instance.public_id) {
                    Ok(permit) => {
                        // Revalidate target, grant, and fence after acquiring the
                        // permit so any revocation, uncheck, or incarnation/generation
                        // change during the wait is rejected before starting a native
                        // watch on the adapter.
                        let refreshed = self.watch_target(device, public_session)?;
                        if refreshed.instance.public_id != target.instance.public_id {
                            return Err(HubError::StaleTarget);
                        }
                        let attached = self.registry.fence(
                            &refreshed.binding.authority,
                            &refreshed.instance.public_id,
                            &refreshed.instance.incarnation,
                            refreshed.instance.visibility_generation,
                        )?;
                        break (refreshed, attached, permit);
                    }
                    Err(HubError::Busy) if attempts < 100 => {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        } else {
            let target = self.watch_target(device, public_session)?;
            let attached = self.registry.fence(
                &target.binding.authority,
                &target.instance.public_id,
                &target.instance.incarnation,
                target.instance.visibility_generation,
            )?;
            let permit = self.isolation.begin_watch(&target.instance.public_id)?;
            (target, attached, permit)
        };
        let WatchTarget {
            binding,
            grant,
            instance,
            session,
        } = target;
        let authority = binding.authority.as_str().to_owned();
        let native = NativeSessionId(session.native_id.clone());
        let stream = attached
            .connection
            .watch(
                &native,
                Interests {
                    conversation: true,
                    questions: true,
                    approvals: true,
                },
            )
            .await
            .map_err(|error| {
                let detail = error.to_string();
                let mapped = watch_start_error(error);
                if matches!(mapped, HubError::Adapter(_)) {
                    let bounded = crate::observe::logging::sanitize_detail(&detail);
                    crate::observe::logging::warn(
                        crate::observe::logging::LogFields::new("router", "watch_start_failed")
                            .with_error_code("internal"),
                        &format!("adapter watch start failed: {bounded}"),
                    );
                }
                mapped
            })?;
        let (sender, receiver) = mpsc::channel(self.isolation.config().event_buffer.max(1));
        let authority_changes = self.authority_changes.subscribe();
        let agent_changes = self.agent_changes.subscribe();
        if !self.registry.is_publishable(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            instance.visibility_generation,
        ) {
            return Err(HubError::StaleTarget);
        }
        let context = WatchContext {
            store: self.store.clone(),
            registry: self.registry.clone(),
            catalog_changes: self.catalog_changes.clone(),
            authority,
            grant_id: grant.grant_id.clone(),
            instance: instance.public_id.clone(),
            session: PublicSessionId::from_hex(&session.public_id)?,
            native: session.native_id.clone(),
            incarnation: instance.incarnation.clone(),
            generation: instance.visibility_generation,
        };
        let baseline = stream.baseline.clone();
        tokio::spawn(async move {
            let _watch_permit = watch_permit;
            forward_watch(stream, context, authority_changes, agent_changes, sender).await;
        });
        Ok(WatchHandle {
            baseline,
            events: receiver,
        })
    }
}

struct WatchContext {
    store: Arc<Store>,
    registry: Arc<Registry>,
    catalog_changes: tokio::sync::broadcast::Sender<()>,
    authority: String,
    grant_id: String,
    instance: String,
    session: PublicSessionId,
    native: String,
    incarnation: String,
    generation: u64,
}

async fn forward_watch(
    mut stream: WatchStream,
    context: WatchContext,
    mut authority_changes: tokio::sync::broadcast::Receiver<()>,
    mut agent_changes: tokio::sync::broadcast::Receiver<String>,
    sender: mpsc::Sender<RoutedEvent>,
) {
    loop {
        // The receiver belongs to the transport watch. When it is dropped (a
        // channel close, an explicit unwatch, a replacement watch, or a
        // revocation) this task must stop even while the adapter stream is
        // idle, otherwise the Isolation permit would outlive the watch.
        let event = tokio::select! {
            _ = sender.closed() => return,
            // A switch invalidates every grant and alias captured by this
            // watch. Report one explicit gap and stop before the adapter can
            // deliver an event that belongs to the replaced authority.
            _ = authority_changes.recv() => {
                let _ = sender
                    .send(RoutedEvent::Gap {
                        instance: context.instance.clone(),
                        reason: "authority_changed".into(),
                    })
                    .await;
                return;
            }
            change = agent_changes.recv() => {
                if matches!(change, Ok(ref agent_id) if agent_id != &context.instance)
                    || context.registry.is_publishable(
                        &context.authority, &context.instance, &context.incarnation, context.generation,
                    )
                {
                    continue;
                }
                let _ = sender.send(RoutedEvent::Gap {
                    instance: context.instance.clone(),
                    reason: "agent_conflict".into(),
                }).await;
                return;
            }
            event = stream.events.recv() => event,
        };
        let Some(event) = event else {
            return;
        };
        let grant_active = matches!(
            context.store.grant_by_id(&context.authority, &context.grant_id),
            Ok(Some(grant)) if grant.revoked_at.is_none()
        );
        if !grant_active
            || !context.registry.is_publishable(
                &context.authority,
                &context.instance,
                &context.incarnation,
                context.generation,
            )
        {
            let reason = if grant_active { "unshared" } else { "revoked" };
            let _ = sender
                .send(RoutedEvent::Gap {
                    instance: context.instance.clone(),
                    reason: reason.into(),
                })
                .await;
            return;
        }
        let Some(routed) = map_event(&context, event) else {
            continue;
        };
        match sender.try_send(routed) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Bounded buffer: report one scoped gap instead of growing or
                // replaying. Other instances have independent buffers.
                if sender
                    .send(RoutedEvent::Gap {
                        instance: context.instance.clone(),
                        reason: "overflow".into(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}

fn map_event(context: &WatchContext, event: SourceEvent) -> Option<RoutedEvent> {
    match event {
        SourceEvent::SessionUpserted(summary) => {
            if summary.native_id.0 != context.native {
                return None;
            }
            Some(RoutedEvent::SessionUpserted {
                instance: context.instance.clone(),
                session: context.session.clone(),
                title: summary.title,
                stale: false,
            })
        }
        SourceEvent::SessionWithdrawn { native_id } => {
            if native_id.0 != context.native {
                return None;
            }
            Some(RoutedEvent::SessionWithdrawn {
                instance: context.instance.clone(),
                session: context.session.clone(),
            })
        }
        SourceEvent::HistoryBatch {
            session,
            from,
            messages,
            cursor,
        } => {
            if session.0 != context.native {
                return None;
            }
            Some(RoutedEvent::HistoryBatch {
                session: context.session.clone(),
                from,
                messages,
                cursor,
            })
        }
        SourceEvent::HistoryReset { session, .. } => {
            if session.0 != context.native {
                return None;
            }
            // A native reason can contain product-specific data. The public
            // reset tells clients to resynchronize without disclosing it.
            Some(RoutedEvent::HistoryReset {
                session: context.session.clone(),
                reason: "source reset".into(),
            })
        }
        SourceEvent::RunPhaseChanged { session, running } => {
            if session.0 != context.native {
                return None;
            }
            if context
                .store
                .set_session_running(&context.authority, context.session.as_str(), running)
                .unwrap_or(false)
            {
                let _ = context.catalog_changes.send(());
            }
            Some(RoutedEvent::RunPhaseChanged {
                session: context.session.clone(),
                running,
            })
        }
        SourceEvent::Live {
            session,
            attempt,
            update,
        } => {
            if session.0 != context.native {
                return None;
            }
            Some(RoutedEvent::Live {
                session: context.session.clone(),
                attempt,
                update,
            })
        }
        SourceEvent::ApprovalRequested(request) => {
            if request.session.0 != context.native {
                return None;
            }
            let alias = context
                .store
                .alias_approval(
                    &context.authority,
                    &registration_of(context)?,
                    &context.incarnation,
                    context.session.as_str(),
                    &request,
                )
                .ok()?;
            if alias.retired || !alias.active {
                return None;
            }
            let _ = context.catalog_changes.send(());
            Some(RoutedEvent::ApprovalRequested {
                instance: context.instance.clone(),
                approval: routed_approval(alias, context.instance.clone()).ok()?,
            })
        }
        SourceEvent::ApprovalResolved { native_id } => {
            let alias = context
                .store
                .approval_by_native(
                    &context.authority,
                    &registration_of(context)?,
                    &context.incarnation,
                    &native_id,
                )
                .ok()??;
            if alias.retired
                || !alias.active
                || alias.public_session != context.session.as_str()
                || alias.native_session != context.native
            {
                return None;
            }
            if alias.outcome.is_none() {
                let _ = context.store.complete_approval(
                    &context.authority,
                    &alias.public_id,
                    "resolved",
                );
                let _ = context.catalog_changes.send(());
            }
            Some(RoutedEvent::ApprovalResolved {
                approval: PublicApprovalId::from_hex(alias.public_id).ok()?,
            })
        }
        SourceEvent::QuestionRequested(request) => {
            if request.session.0 != context.native {
                return None;
            }
            let alias = context
                .store
                .alias_question(
                    &context.authority,
                    &registration_of(context)?,
                    &context.incarnation,
                    context.session.as_str(),
                    &request,
                )
                .ok()?;
            if alias.retired || !alias.active {
                return None;
            }
            // A new pending question flips the session's `needs_confirmation`
            // catalog state, exactly like a pending approval. Connected clients
            // only learn about that through the catalog hint, so announce it
            // here instead of waiting for a reconcile that cannot see the
            // delta (the alias already exists before its next pass).
            let _ = context.catalog_changes.send(());
            let digest = question_digest(&alias.public_id, alias.version);
            Some(RoutedEvent::QuestionRequested {
                instance: context.instance.clone(),
                question: RoutedQuestion {
                    question_id: PublicQuestionId::from_hex(alias.public_id).ok()?,
                    session: context.session.clone(),
                    prompt: alias.prompt,
                    options: alias.options,
                    allows_free_text: alias.allows_free_text,
                    answers: alias.answers,
                    version: alias.version,
                    expires_at_unix_ms: alias.expires_at_unix_ms,
                    instance: context.instance.clone(),
                    answered: alias.answered,
                    digest_hex: digest,
                },
            })
        }
        SourceEvent::QuestionResolved { native_id } => {
            let row = context
                .store
                .question_by_native(
                    &context.authority,
                    &registration_of(context)?,
                    &context.incarnation,
                    &native_id,
                )
                .ok()??;
            if row.retired
                || !row.active
                || row.public_session != context.session.as_str()
                || row.native_session != context.native
            {
                return None;
            }
            if row.outcome.is_none() {
                let _ =
                    context
                        .store
                        .complete_question(&context.authority, &row.public_id, "resolved");
                // Clearing the pending question clears `needs_confirmation` in
                // the device-visible catalog; notify like `ApprovalResolved`.
                let _ = context.catalog_changes.send(());
            }
            Some(RoutedEvent::QuestionResolved {
                question: PublicQuestionId::from_hex(row.public_id).ok()?,
            })
        }
        SourceEvent::QuestionsChanged { session } => {
            if session.0 != context.native {
                return None;
            }
            Some(RoutedEvent::QuestionsChanged {
                session: context.session.clone(),
            })
        }
        SourceEvent::QueueChanged { session, entries } => {
            if session.0 != context.native {
                return None;
            }
            Some(RoutedEvent::QueueChanged {
                session: context.session.clone(),
                entries,
            })
        }
        SourceEvent::Gap { .. } => Some(RoutedEvent::Gap {
            instance: context.instance.clone(),
            reason: "source_gap".into(),
        }),
    }
}

fn registration_of(context: &WatchContext) -> Option<String> {
    Some(
        context
            .store
            .session_by_public(&context.authority, context.session.as_str())
            .ok()??
            .registration,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        ApprovalRequest, InstanceIdentity, NativeSessionId, QuestionOption, QuestionRequest,
        ScopeProof, SessionSummary, StoreKind,
    };
    use crate::util::now_unix_ms;
    use crate::Availability;

    #[test]
    fn resolved_approvals_and_questions_filter_by_session_and_clear_confirmation_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).expect("store"));
        let registry = Arc::new(Registry::new(Arc::clone(&store)));
        let authority = "authority-a";
        let reg = "reg-1";
        let inc = "inc-1";
        let agent_id = "agent-1";

        store
            .insert_instance(
                authority,
                &InstanceIdentity {
                    product_key: "synthetic".into(),
                    registration: reg.into(),
                    incarnation: inc.into(),
                    label: "Agent".into(),
                    store: StoreKind::Isolated,
                },
                agent_id,
                "fp-1",
                &std::collections::BTreeSet::new(),
                Availability::Online,
            )
            .expect("insert instance");
        store
            .set_instance_checked(authority, agent_id, true, 1)
            .expect("check");
        let gen = store
            .instance_by_public(authority, agent_id)
            .expect("get instance")
            .expect("instance row")
            .visibility_generation;

        for (native_id, title) in [("native-a", "A"), ("native-b", "B")] {
            assert!(store
                .upsert_created_session(
                    authority,
                    reg,
                    gen,
                    inc,
                    &SessionSummary {
                        native_id: NativeSessionId(native_id.into()),
                        title: title.into(),
                        cwd: None,
                        updated_at_unix_ms: 1,
                        verified_target: true,
                        scope: ScopeProof {
                            store_id: Some("store-1".into()),
                            proved_membership: true,
                            evidence: "test".into(),
                        },
                        running: false,
                        queued_prompts: 0,
                        archived: false,
                        needs_confirmation: false,
                    },
                    None,
                )
                .expect("upsert session"));
        }
        let session_a = store
            .session_by_native(authority, reg, "native-a")
            .expect("get a")
            .expect("session a");
        let session_b = store
            .session_by_native(authority, reg, "native-b")
            .expect("get b")
            .expect("session b");

        let pub_a = PublicSessionId::from_hex(session_a.public_id.clone()).expect("pub a");
        let pub_b = PublicSessionId::from_hex(session_b.public_id.clone()).expect("pub b");

        let (catalog_changes, _) = tokio::sync::broadcast::channel(16);
        let ctx_a = WatchContext {
            store: Arc::clone(&store),
            registry: Arc::clone(&registry),
            catalog_changes: catalog_changes.clone(),
            authority: authority.into(),
            grant_id: "grant-1".into(),
            instance: agent_id.into(),
            session: pub_a.clone(),
            native: "native-a".into(),
            incarnation: inc.into(),
            generation: gen,
        };
        let ctx_b = WatchContext {
            store: Arc::clone(&store),
            registry: Arc::clone(&registry),
            catalog_changes,
            authority: authority.into(),
            grant_id: "grant-1".into(),
            instance: agent_id.into(),
            session: pub_b,
            native: "native-b".into(),
            incarnation: inc.into(),
            generation: gen,
        };

        let approval_req = ApprovalRequest {
            native_id: "native-appr-a".into(),
            session: NativeSessionId("native-a".into()),
            turn: None,
            tool_name: "bash".into(),
            call_id: "c1".into(),
            reason: "check".into(),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "g1".into(),
        };
        assert!(map_event(&ctx_a, SourceEvent::ApprovalRequested(approval_req)).is_some());

        let question_req = QuestionRequest {
            native_id: "native-q-a".into(),
            session: NativeSessionId("native-a".into()),
            turn: None,
            prompt: "pick".into(),
            options: vec![QuestionOption {
                id: "1".into(),
                label: "One".into(),
            }],
            allows_free_text: false,
            answers: Some(1),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "g2".into(),
        };
        assert!(map_event(&ctx_a, SourceEvent::QuestionRequested(question_req)).is_some());

        assert!(store
            .sessions_needing_confirmation(authority)
            .expect("pending")
            .contains(pub_a.as_str()));

        // Session B's watch must NOT receive Session A's resolution events.
        assert!(
            map_event(
                &ctx_b,
                SourceEvent::ApprovalResolved {
                    native_id: "native-appr-a".into(),
                }
            )
            .is_none(),
            "session B watch must drop session A's ApprovalResolved"
        );
        assert!(
            map_event(
                &ctx_b,
                SourceEvent::QuestionResolved {
                    native_id: "native-q-a".into(),
                }
            )
            .is_none(),
            "session B watch must drop session A's QuestionResolved"
        );

        // Session A's watch forwards both and clears needs_confirmation in SQLite.
        assert!(map_event(
            &ctx_a,
            SourceEvent::ApprovalResolved {
                native_id: "native-appr-a".into(),
            }
        )
        .is_some());
        assert!(map_event(
            &ctx_a,
            SourceEvent::QuestionResolved {
                native_id: "native-q-a".into(),
            }
        )
        .is_some());
        assert!(
            store
                .sessions_needing_confirmation(authority)
                .expect("after resolve")
                .is_empty(),
            "natively resolved approvals/questions must clear needs_confirmation"
        );
    }

    /// A pending approval or question changes the session's confirmation
    /// state, which is part of the device-visible catalog (`needs_confirmation`
    /// in `SessionList`). Connected clients only learn about it through the
    /// best-effort catalog invalidation, so every event that flips that state
    /// must announce the change for the session list to refresh.
    #[test]
    fn watch_approval_and_question_lifecycle_announces_catalog_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).expect("store"));
        let registry = Arc::new(Registry::new(Arc::clone(&store)));
        let authority = "authority-catalog";
        let reg = "reg-catalog";
        let inc = "inc-catalog";
        let agent_id = "agent-catalog";

        store
            .insert_instance(
                authority,
                &InstanceIdentity {
                    product_key: "synthetic".into(),
                    registration: reg.into(),
                    incarnation: inc.into(),
                    label: "Agent".into(),
                    store: StoreKind::Isolated,
                },
                agent_id,
                "fp-catalog",
                &std::collections::BTreeSet::new(),
                Availability::Online,
            )
            .expect("insert instance");
        store
            .set_instance_checked(authority, agent_id, true, 1)
            .expect("check");
        let generation = store
            .instance_by_public(authority, agent_id)
            .expect("get instance")
            .expect("instance row")
            .visibility_generation;
        store
            .upsert_created_session(
                authority,
                reg,
                generation,
                inc,
                &SessionSummary {
                    native_id: NativeSessionId("native-catalog".into()),
                    title: "Catalog".into(),
                    cwd: None,
                    updated_at_unix_ms: 1,
                    verified_target: true,
                    scope: ScopeProof {
                        store_id: Some("store-1".into()),
                        proved_membership: true,
                        evidence: "test".into(),
                    },
                    running: false,
                    queued_prompts: 0,
                    archived: false,
                    needs_confirmation: false,
                },
                None,
            )
            .expect("upsert session");
        let session = store
            .session_by_native(authority, reg, "native-catalog")
            .expect("get session")
            .expect("session row");
        let public = PublicSessionId::from_hex(session.public_id.clone()).expect("public id");
        let (catalog_changes, mut catalog_rx) = tokio::sync::broadcast::channel(16);
        let context = WatchContext {
            store: Arc::clone(&store),
            registry: Arc::clone(&registry),
            catalog_changes,
            authority: authority.into(),
            grant_id: "grant-catalog".into(),
            instance: agent_id.into(),
            session: public.clone(),
            native: "native-catalog".into(),
            incarnation: inc.into(),
            generation,
        };

        let approval = ApprovalRequest {
            native_id: "native-approval-catalog".into(),
            session: NativeSessionId("native-catalog".into()),
            turn: None,
            tool_name: "bash".into(),
            call_id: "c1".into(),
            reason: "check".into(),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "g1".into(),
        };
        assert!(map_event(&context, SourceEvent::ApprovalRequested(approval)).is_some());
        assert!(store
            .sessions_needing_confirmation(authority)
            .expect("pending approval")
            .contains(public.as_str()));
        assert!(
            catalog_rx.try_recv().is_ok(),
            "a new pending approval must invalidate the session catalog"
        );
        while catalog_rx.try_recv().is_ok() {}
        assert!(map_event(
            &context,
            SourceEvent::ApprovalResolved {
                native_id: "native-approval-catalog".into(),
            }
        )
        .is_some());
        assert!(store
            .sessions_needing_confirmation(authority)
            .expect("resolved approval")
            .is_empty());
        assert!(
            catalog_rx.try_recv().is_ok(),
            "a natively resolved approval must invalidate the session catalog"
        );
        while catalog_rx.try_recv().is_ok() {}

        let question = QuestionRequest {
            native_id: "native-question-catalog".into(),
            session: NativeSessionId("native-catalog".into()),
            turn: None,
            prompt: "pick".into(),
            options: vec![QuestionOption {
                id: "1".into(),
                label: "One".into(),
            }],
            allows_free_text: false,
            answers: Some(1),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "g2".into(),
        };
        assert!(map_event(&context, SourceEvent::QuestionRequested(question)).is_some());
        assert!(store
            .sessions_needing_confirmation(authority)
            .expect("pending question")
            .contains(public.as_str()));
        assert!(
            catalog_rx.try_recv().is_ok(),
            "a new pending question must invalidate the session catalog like an approval does"
        );
        while catalog_rx.try_recv().is_ok() {}
        assert!(map_event(
            &context,
            SourceEvent::QuestionResolved {
                native_id: "native-question-catalog".into(),
            }
        )
        .is_some());
        assert!(store
            .sessions_needing_confirmation(authority)
            .expect("resolved question")
            .is_empty());
        assert!(
            catalog_rx.try_recv().is_ok(),
            "a natively resolved question must invalidate the session catalog like an approval does"
        );
    }
}
