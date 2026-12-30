//! Drafts, session list, conversation observation, history, send, queue, approvals and questions.

use super::*;
use crate::app_state::stores::conversation::command_status;
use crate::app_state::stores::op_fence::OpToken;

/// Extra bookkeeping a resend carries through the shared send pipeline.
struct ResendRequest {
    /// The failed optimistic row the user retried, when the shell knew it.
    item_id: Option<String>,
    /// Whether the Agent was running when the resend started. A queued resend
    /// discards the stale row only while the original turn still runs.
    was_running: bool,
}

/// Outcome of applying one send proof while the user may have switched
/// conversations.
enum SendProofOutcome {
    /// The receipt settled the currently open conversation.
    Applied {
        status: AppCommandStatus,
        claimed: bool,
        generation: u64,
    },
    /// The submitting conversation is not the open one; only a carried
    /// deferred stop was claimed for its captured session.
    Carried { generation: u64 },
}

/// Outcome of applying one recovered-send proof while the user may have
/// switched conversations.
enum FollowProofOutcome {
    /// The recovered receipt settled the currently open conversation.
    Applied {
        status: AppCommandStatus,
        command_id: Option<String>,
        message_id: Option<String>,
        claimed: bool,
        generation: u64,
    },
    /// The submitting conversation is not the open one; only a carried
    /// deferred stop was claimed for its captured session.
    Carried { generation: u64 },
}

pub(super) fn command_handle_failure(handle: &CommandHandle) -> Option<AppError> {
    crate::app_state::stores::conversation::command_handle_failure(handle)
}

impl AppController {
    pub(super) async fn load_draft(&self, session: &SessionRef) -> AppResult<()> {
        let generation = self.result_generation_for(session);
        let text = self
            .shared
            .backend
            .load_draft(&session.key())
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                state.conversation.set_draft(text);
            }
        });
        Ok(())
    }

    pub(super) async fn save_draft(&self, session: &SessionRef, text: &str) -> AppResult<()> {
        if text.len() > crate::drafts::MAX_DRAFT_BYTES {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let generation = self.result_generation_for(session);
        self.shared
            .backend
            .save_draft(&session.key(), text)
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                state.conversation.set_draft(Some(text.to_owned()));
            }
        });
        Ok(())
    }

    pub(super) async fn clear_draft(&self, session: &SessionRef) -> AppResult<()> {
        let generation = self.result_generation_for(session);
        self.shared
            .backend
            .clear_draft(&session.key())
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                state.conversation.clear_draft();
            }
        });
        Ok(())
    }

    /// Read one persisted draft without projecting it into the open
    /// conversation. Used for auxiliary draft slots such as a pending send.
    pub async fn read_draft(&self, session: &SessionRef) -> AppResult<Option<String>> {
        self.shared
            .backend
            .load_draft(&session.key())
            .await
            .map_err(AppError::from)
    }

    pub(super) async fn load_sessions(&self, host_id: &str) -> AppResult<()> {
        let (scope, page_token, request) = self.shared.mutate_mut(|state| {
            let scope = state.identity_scope();
            let page_token = state.session_list.begin_load(host_id);
            let request = state.session_list.page_request(host_id);
            (scope, page_token, request)
        });
        self.finish_load_sessions(scope, page_token, request).await
    }

    /// Reload one Host's session inventory scoped to one workspace.
    ///
    /// The workspace filter and the page-one request are set in the SAME
    /// transition so exactly one page query is issued with `cwd` applied. The
    /// filter must be set after `begin_load`, which clears per-Host filters when
    /// the target Host changes.
    pub(super) async fn load_sessions_for(
        &self,
        host_id: &str,
        cwd: Option<&str>,
    ) -> AppResult<()> {
        let (scope, page_token, request) = self.shared.mutate_mut(|state| {
            let scope = state.identity_scope();
            let page_token = state.session_list.begin_load(host_id);
            state.session_list.set_cwd_filter(cwd);
            let request = state.session_list.page_request(host_id);
            (scope, page_token, request)
        });
        self.finish_load_sessions(scope, page_token, request).await
    }

    /// Apply one list filter and reload only when the list is still scoped to
    /// the expected Host. The Host check, filter mutation and load start share
    /// one lock so a queued Host switch cannot be reversed between them.
    pub(super) async fn reload_sessions_after_change(
        &self,
        expected_host: Option<&str>,
        change: impl FnOnce(&mut crate::app_state::stores::session_list::SessionListStore) -> bool,
    ) -> AppResult<()> {
        let Some((scope, page_token, request)) = self.shared.mutate_mut(|state| {
            let host_id = state.session_list.host_id().to_owned();
            if host_id.is_empty() {
                return None;
            }
            if expected_host.is_some_and(|expected| expected != host_id) {
                return None;
            }
            if !change(&mut state.session_list) {
                return None;
            }
            let scope = state.identity_scope();
            let page_token = state.session_list.begin_load(&host_id);
            let request = state.session_list.page_request(&host_id);
            Some((scope, page_token, request))
        }) else {
            return Ok(());
        };
        self.finish_load_sessions(scope, page_token, request).await
    }

    async fn finish_load_sessions(
        &self,
        scope: ScopeToken,
        page_token: OpToken,
        request: crate::api::SessionListRequest,
    ) -> AppResult<()> {
        finish_load_sessions_shared(&self.shared, scope, page_token, request).await
    }

    /// Load the next page of the currently filtered session list.
    pub(super) async fn load_more_sessions(&self, host_id: &str) -> AppResult<()> {
        let (scope, token, request) = self.shared.mutate_mut(|state| {
            let scope = state.identity_scope();
            let token = state.session_list.begin_load_more(host_id);
            let request = token.map(|_| state.session_list.page_request(host_id));
            (scope, token, request)
        });
        let (Some(token), Some(request)) = (token, request) else {
            return Ok(());
        };
        match self.shared.backend.load_session_page(&request).await {
            Ok(list) => {
                let seen_marks = self
                    .shared
                    .backend
                    .session_seen_marks(host_id)
                    .await
                    .unwrap_or_default();
                let agents = crate::app_state::stores::session_list::agent_summaries(
                    &self
                        .shared
                        .backend
                        .load_session_agents(host_id)
                        .await
                        .unwrap_or_default(),
                );
                self.shared.commit(&scope, |state| {
                    state.session_list.apply_page(
                        token,
                        host_id,
                        &list,
                        &seen_marks,
                        &agents,
                        true,
                    );
                });
                Ok(())
            }
            Err(error) => {
                if error.code() == "snapshot_required" {
                    // The Host changed the inventory or filter scope between
                    // pages. Reload page 1 transparently instead of showing a
                    // pagination failure to the user. Only the current
                    // load-more may do this: a response superseded by a newer
                    // load, filter change or Host switch must not reset the
                    // current window.
                    let current = {
                        let state = self.shared.state.lock().expect("app state");
                        state.session_list.load_more_is_current(token)
                    };
                    if !current {
                        return Ok(());
                    }
                    self.shared
                        .update(|state| state.session_list.reset_cursor());
                    return self.load_sessions(host_id).await;
                }
                let error = AppError::from(error);
                self.shared.commit(&scope, |state| {
                    state.session_list.fail_load_more(token, error.clone());
                });
                Err(error)
            }
        }
    }

    pub(super) async fn open_conversation(&self, session: &SessionRef) -> AppResult<()> {
        self.restore_cached_attachments();
        self.shared.stop_observation();
        self.cancel_wait();
        let generation = self.shared.mutate_mut(|state| {
            state.conversation.open(session);
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            state.conversation.generation()
        });
        // A carried stop already proved by a live commit (before the switch or
        // while another conversation was current) can dispatch as soon as its
        // submitting conversation reopens, without waiting for the baseline or
        // the command lane.
        self.claim_reopened_carried_stop(session, generation);
        let key = session.key();
        let (title, agent_name, agent_origin, seen_at, running) = {
            let state = self.shared.state.lock().expect("app state");
            let row = state
                .session_list
                .row(&session.host_id, &session.session_id);
            let seen_at = row.as_ref().map_or(0, |row| row.updated_at_unix_ms);
            let running = row.as_ref().is_some_and(|row| row.running);
            let title = row
                .as_ref()
                .map(|row| row.title.clone())
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| session.session_id.clone());
            let catalog_agent =
                state
                    .session_management
                    .snapshot()
                    .agents
                    .into_iter()
                    .find(|agent| {
                        row.as_ref().is_some_and(|row| {
                            !row.instance_id.is_empty() && row.instance_id == agent.agent_id
                        })
                    });
            let agent_name = row
                .as_ref()
                .and_then(|row| row.agent_name.clone())
                .or_else(|| catalog_agent.as_ref().map(|agent| agent.name.clone()));
            let agent_origin = row
                .as_ref()
                .and_then(|row| row.agent_origin.clone())
                .or_else(|| {
                    catalog_agent
                        .map(|agent| agent.product)
                        .filter(|product| !product.trim().is_empty())
                });
            (title, agent_name, agent_origin, seen_at, running)
        };
        if seen_at > 0 {
            self.shared.update(|state| {
                state
                    .session_list
                    .mark_seen(&session.host_id, &session.session_id, seen_at);
            });
            let _ = self.shared.backend.mark_session_seen(&key, seen_at).await;
        }
        self.shared
            .update_conversation_quiet(generation, session, |conv| {
                conv.set_agent_name(agent_name);
                conv.set_agent_origin(agent_origin);
            });
        // Cached history is local-only and must be visible before the network
        // observation starts. An offline Agent therefore opens instantly.
        if let Ok(Some(messages)) = self.shared.backend.load_cached_history(&key).await {
            if !messages.is_empty() {
                self.shared
                    .update_conversation_quiet(generation, session, |conv| {
                        conv.apply_cached_history(&messages);
                    });
                self.claim_reopened_carried_stop(session, generation);
            }
        }
        let capabilities = self
            .shared
            .backend
            .load_session_capabilities(&key)
            .await
            .ok()
            .flatten();
        let cached_model = self
            .shared
            .backend
            .cached_session_model(&session.host_id, &session.session_id)
            .await
            .ok()
            .flatten();
        let cached_agent_id = {
            let state = self.shared.state.lock().expect("app state");
            state
                .session_list
                .row(&session.host_id, &session.session_id)
                .map(|row| row.instance_id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| {
                    state
                        .session_management
                        .agent_id_for(&session.host_id, &session.session_id)
                })
        };
        let cached_agent_id = match cached_agent_id {
            Some(id) => Some(id),
            None => match self
                .shared
                .backend
                .cached_session_agent(&session.host_id, &session.session_id)
                .await
            {
                Ok(CachedAgentLookup::Found(id)) if !id.is_empty() => Some(id),
                _ => None,
            },
        };
        let cached_catalog = if let Some(agent_id) = cached_agent_id.as_deref() {
            self.shared
                .backend
                .cached_model_catalog(&session.host_id, agent_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let still_open = self.shared.mutate_mut(|state| {
            if !state.conversation.is_current(generation, session) {
                return false;
            }
            // The session list already knows whether this session is running.
            // Keep that guard until the live State event arrives so a running
            // session never briefly offers start-if-idle.
            state.conversation.apply_capabilities(capabilities, running);
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            if let Some(agent_id) = cached_agent_id.as_deref() {
                state.session_management.record_session_agent(
                    &session.host_id,
                    &session.session_id,
                    agent_id,
                );
                if let Some(catalog) = cached_catalog {
                    state.session_management.seed_agent_catalog(
                        &session.host_id,
                        agent_id,
                        catalog,
                    );
                }
            }
            if let Some(model) = cached_model {
                state.session_management.seed_cached_session_model(
                    &session.host_id,
                    &session.session_id,
                    model,
                );
            }
            true
        });
        if !still_open {
            return Ok(());
        }
        let last_session = crate::app_state::snapshot::LastSessionRef {
            host_id: session.host_id.clone(),
            session_id: session.session_id.clone(),
            title,
        };
        if self
            .shared
            .backend
            .set_last_session(last_session.clone())
            .await
            .is_ok()
        {
            self.shared.update(|state| {
                if state.conversation.is_current(generation, session) {
                    state.shell.set_last_session(Some(last_session.clone()));
                }
            });
        }
        // Always observe conversations through the bounded paged-history path.
        // Watch establishes the live cursor; history loads a lightweight first
        // page (30 messages) via one budgeted channel and always settles to
        // HistorySnapshot or HistoryUnavailable.
        self.start_observation(generation, session).await
    }

    pub(super) async fn reconnect_conversation(&self) -> AppResult<()> {
        self.shared.stop_observation();
        self.cancel_wait();
        let Some((session, generation)) = self
            .shared
            .mutate_mut(|state| state.conversation.begin_reconnect())
        else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        self.start_observation(generation, &session).await
    }

    async fn start_observation(&self, generation: u64, session: &SessionRef) -> AppResult<()> {
        start_observation_shared(&self.shared, generation, session).await
    }

    pub(super) async fn load_older_history(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let continuation = {
            let state = self.shared.state.lock().expect("app state");
            if state.conversation.history_window_capped() {
                // The window is at its memory budget; requesting another page
                // would either be refused or splice a gap across the trimmed
                // head. Reopening the conversation restores paging.
                return Ok(());
            }
            state.conversation.history_continuation()
        };
        self.shared
            .update_conversation_quiet(generation, &session, |conv| conv.begin_older_history());
        match self
            .shared
            .backend
            .load_history(&session.key(), continuation)
            .await
        {
            Ok(page) => {
                self.shared
                    .update_conversation_quiet(generation, &session, |conv| {
                        conv.apply_older_page(&page);
                    });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation_quiet(generation, &session, |conv| {
                        conv.fail_older_history(error.clone());
                    });
                Err(error)
            }
        }
    }

    pub(super) async fn load_cached_history(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let messages = self
            .shared
            .backend
            .load_cached_history(&session.key())
            .await
            .map_err(AppError::from)?;
        let Some(messages) = messages.filter(|messages| !messages.is_empty()) else {
            let error = AppError::new(ErrorCode::NotFound);
            self.shared
                .update_conversation_quiet(generation, &session, |conv| {
                    conv.fail_cached_history(error.clone());
                });
            return Err(error);
        };
        self.shared
            .update_conversation_quiet(generation, &session, |conv| {
                conv.apply_cached_history(&messages);
            });
        self.claim_reopened_carried_stop(&session, generation);
        Ok(())
    }

    /// Recover the ambiguous send by its original operation identity.
    pub(super) async fn recover_send(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let view = self
            .shared
            .mutate(|state| state.conversation.command_view().clone())
            .0;
        if view.status != AppCommandStatus::Uncertain {
            return Ok(());
        }
        let Some(operation_id) = view.request_id.or(view.command_id) else {
            return Ok(());
        };
        let Some(result) = self
            .shared
            .backend
            .recover_send(&session.key(), &operation_id)
            .await
            .map_err(AppError::from)?
        else {
            return Ok(());
        };
        self.apply_send_follow(&session, Some(generation), result)
            .await
    }

    /// Retry only the reply-content read for a settled send.
    pub(super) async fn retry_content_read(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let view = self
            .shared
            .mutate(|state| state.conversation.command_view().clone())
            .0;
        if view.reply_error.is_none() {
            return Ok(());
        }
        let Some(operation_id) = view.request_id.or(view.command_id) else {
            return Ok(());
        };
        let Some(result) = self
            .shared
            .backend
            .recover_send(&session.key(), &operation_id)
            .await
            .map_err(AppError::from)?
        else {
            return Ok(());
        };
        self.apply_send_follow(&session, Some(generation), result)
            .await
    }

    /// Recover one retained send under its original identity.
    ///
    /// This path never resubmits. It updates the shell journal so Settings can
    /// read the result and, when the send belongs to the open conversation,
    /// applies the receipt and exact reply there too.
    pub(super) async fn recover_retained_send(
        &self,
        operation_id: &str,
        follow: bool,
    ) -> AppResult<()> {
        if operation_id.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let target = self.current_open_scope();
        let result = self
            .shared
            .backend
            .recover_retained_send(operation_id, follow)
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        let session = SessionRef::new(
            result.session.host_id.clone(),
            result.session.session_id.clone(),
        );
        let view = AppRetainedOperation {
            operation_id: result.operation_id.clone(),
            kind: "send".to_owned(),
            operation_kind: RetainedOperationKind::Send,
            host_id: Some(session.host_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: result
                .receipt
                .as_ref()
                .map(|receipt| {
                    crate::app_state::policy::operation_status_name(receipt.status).to_owned()
                })
                .unwrap_or_else(|| "submitted".to_owned()),
            receipt: result
                .receipt
                .as_ref()
                .map(crate::app_state::stores::conversation::command_view),
            reply: result.reply.as_ref().map(send_reply_view),
            content: result
                .message
                .as_ref()
                .map(|message| item_from_message(message, None)),
            read_error: result.read_error.clone(),
        };
        let open_generation = target
            .as_ref()
            .filter(|(target_session, _)| target_session == &session)
            .map(|(_, generation)| *generation);
        self.shared
            .update(|state| state.shell.apply_operation(view));
        if open_generation.is_some() || follow {
            // A follow-up proof for a conversation that is not open may still
            // claim a stop carried for its submitting session; `None` forbids
            // settling whichever conversation happens to be open now.
            self.apply_send_follow(&session, open_generation, result)
                .await
        } else {
            Ok(())
        }
    }

    /// Read one exact committed message by its scoped reference.
    ///
    /// The result is retained in the shell and, when it belongs to the open
    /// conversation, inserted into that timeline. A read failure never falls
    /// back to a different message.
    pub(super) async fn read_history_message(
        &self,
        reference: AppMessageReference,
    ) -> AppResult<()> {
        let core_reference = reference
            .to_core()
            .ok_or_else(|| AppError::new(ErrorCode::InvalidInput))?;
        let generation = self.result_generation_for(&reference.session);
        let result = self
            .shared
            .backend
            .read_history_message(&core_reference)
            .await;
        match result {
            Ok(message) => {
                let item = item_from_message(&message, None);
                self.shared.update(|state| {
                    state.shell.apply_message_read(AppMessageRead {
                        reference: reference.clone(),
                        message: Some(item.clone()),
                        error: None,
                    });
                    if generation.is_some_and(|generation| {
                        state
                            .conversation
                            .is_current(generation, &reference.session)
                    }) {
                        state.conversation.apply_recovered_reply(&message);
                        super::sync_conversation_session_list(state, &reference.session);
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state.shell.apply_message_read(AppMessageRead {
                        reference,
                        message: None,
                        error: Some(error.clone()),
                    });
                });
                Err(error)
            }
        }
    }

    /// Apply one recovered receipt plus its exact reply content, if readable.
    ///
    /// Recovery can be the first proof that the Host accepted a send the user
    /// had already asked to stop. The deferred stop belongs to the accepted
    /// submission, so it is dispatched once the recovered receipt is applied.
    /// `generation` is `Some` only when the submitting conversation was open
    /// when recovery began; `None` means the proof may only claim a carried
    /// stop for its submitting session, never settle a conversation opened
    /// later.
    pub(super) async fn apply_send_follow(
        &self,
        session: &SessionRef,
        generation: Option<u64>,
        result: SendFollowResult,
    ) -> AppResult<()> {
        let accepted = result.receipt.as_ref().is_some_and(|receipt| {
            matches!(
                command_status(receipt.status),
                AppCommandStatus::Accepted | AppCommandStatus::Settled
            )
        });
        let rejected = result.receipt.as_ref().is_some_and(|receipt| {
            matches!(command_status(receipt.status), AppCommandStatus::Rejected)
        });
        let committed_reply = matches!(
            result.reply.as_ref(),
            Some(crate::api::SendReply::Committed { .. })
        ) || result.message.is_some();
        // A canonical committed reply is proof the send committed even when its
        // command receipt is still unknown. A rejected receipt is
        // contradictory evidence, so it keeps the failed-send discard rule.
        let proved = accepted || (committed_reply && !rejected);
        let (settled, snapshots) = self.shared.mutate(|state| {
            if !generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                // The user switched while the recovered receipt was in flight.
                // A stop carried for the submitting session still owns this
                // proof; use its current generation when it is open again.
                let (claimed, live_proved) = if proved {
                    (
                        state.conversation.take_carried_deferred_stop(
                            session,
                            None,
                            Some(&result.operation_id),
                        ),
                        false,
                    )
                } else {
                    match state.conversation.converge_live_committed_carried_stop(
                        session,
                        None,
                        Some(&result.operation_id),
                        false,
                    ) {
                        Some(dispatch) => (dispatch, true),
                        None => (false, false),
                    }
                };
                if claimed {
                    let generation = if state.conversation.session() == Some(session) {
                        state.conversation.generation()
                    } else {
                        generation.unwrap_or_default()
                    };
                    return Some(FollowProofOutcome::Carried { generation });
                }
                // A recovery that is not itself proof must not discard a stop
                // already dispatched from a live commit; its proof still owns
                // the submitting command lane's outcome.
                if !proved && !live_proved {
                    state.conversation.discard_carried_deferred_stop(
                        session,
                        None,
                        Some(&result.operation_id),
                    );
                }
                return None;
            }
            if let Some(receipt) = result.receipt.as_ref() {
                state
                    .conversation
                    .apply_recovered_receipt(&result.operation_id, receipt);
            }
            if let Some(message) = result.message.as_ref() {
                state.conversation.apply_recovered_reply(message);
            } else if let Some(error) = result.read_error.clone() {
                state.conversation.set_reply_error(error);
            }
            if committed_reply && !rejected {
                state
                    .conversation
                    .settle_send_from_committed_reply(&result.operation_id);
            }
            super::sync_conversation_session_list(state, session);
            let command = state.conversation.command_view().clone();
            // Capture the receipt settlement before the claim, because
            // `begin_interrupt` resets the command banner to `Submitted` while
            // the interrupt RPC is in flight.
            let status = state.conversation.command_status();
            // The recovered receipt can be the proof that arms the stop; claim
            // it in the same transition so no other proof path can also claim.
            // A conversation reopened while the receipt was in flight has no
            // transient send row left, so its carried stop is matched by the
            // durable operation identity.
            let claimed = state.conversation.claim_deferred_interrupt()
                || (proved
                    && state.conversation.take_carried_deferred_stop(
                        session,
                        None,
                        Some(&result.operation_id),
                    ));
            Some(FollowProofOutcome::Applied {
                status,
                command_id: command.command_id,
                message_id: command.message_id,
                claimed,
                generation: state.conversation.generation(),
            })
        });
        match settled {
            Some(FollowProofOutcome::Applied {
                status,
                command_id,
                message_id,
                claimed,
                generation: current_generation,
            }) => {
                self.shared.publish(
                    snapshots,
                    vec![LiveDelta::CommandSettled {
                        session: session.clone(),
                        status,
                        command_id,
                        message_id,
                    }],
                );
                if claimed {
                    let _ = self
                        .dispatch_deferred_interrupt(session, current_generation)
                        .await;
                }
            }
            Some(FollowProofOutcome::Carried {
                generation: current_generation,
            }) => {
                self.shared.publish(snapshots, Vec::new());
                let _ = self
                    .dispatch_deferred_interrupt(session, current_generation)
                    .await;
            }
            None => {}
        }
        Ok(())
    }

    pub(super) fn set_delivery(&self, delivery: AppDeliveryChoice) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let (capabilities, running) = self.capabilities();
        resolve_delivery(delivery, capabilities.as_ref(), running)?;
        self.shared
            .update_conversation(generation, &session, |conversation| {
                conversation.set_delivery(delivery);
            });
        Ok(())
    }

    pub(super) fn set_default_running_delivery(
        &self,
        delivery: AppDeliveryChoice,
    ) -> AppResult<()> {
        self.shared
            .update(|state| state.conversation.set_default_running_delivery(delivery));
        Ok(())
    }

    pub(super) async fn send_message(
        &self,
        text: &str,
        delivery: AppDeliveryChoice,
    ) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        if text.trim().is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let (capabilities, running) = self.capabilities();
        let delivery = resolve_delivery(delivery, capabilities.as_ref(), running)?;
        self.submit_message(&session, generation, text, delivery, None)
            .await
    }

    /// Resend one failed submission through the same pipeline as a composer
    /// send. Core owns the delivery rule: the running policy while the Agent is
    /// running, otherwise the idle policy.
    pub(super) async fn resend_message(&self, text: &str, item_id: Option<&str>) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        if text.trim().is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let (capabilities, running) = self.capabilities();
        let preference = self.default_running_delivery();
        let projection = CapabilityProjection::from_session(capabilities.as_ref());
        let choices = projection.delivery_choices(running);
        let delivery = if running {
            effective_running_delivery(preference, &choices)
        } else {
            effective_idle_delivery(&choices)
        };
        self.submit_message(
            &session,
            generation,
            text,
            delivery,
            Some(ResendRequest {
                item_id: item_id.map(str::to_owned),
                was_running: running,
            }),
        )
        .await
    }

    fn default_running_delivery(&self) -> AppDeliveryChoice {
        self.shared
            .state
            .lock()
            .expect("app state")
            .conversation
            .default_running_delivery()
    }

    /// One send implementation shared by the composer and a resend.
    ///
    /// `resend` carries the failed row the user retried and the running state
    /// observed before the submission; it only changes what happens after the
    /// receipt settles and how a failure recovers the text.
    async fn submit_message(
        &self,
        session: &SessionRef,
        generation: u64,
        text: &str,
        delivery: AppDeliveryChoice,
        resend: Option<ResendRequest>,
    ) -> AppResult<()> {
        let explicit_send = resend.is_none();
        let can_read_queue = self
            .capabilities()
            .0
            .as_ref()
            .is_none_or(|caps| caps.pending_queue_read);
        let now = self.shared.clock.now_unix_ms();
        let operation_id = crate::api::Core::new_command_id();
        let Some(client_id) = self.shared.mutate_mut(|state| {
            if !state.conversation.is_current(generation, session) {
                return None;
            }
            state.conversation.set_delivery(delivery);
            if explicit_send {
                // The text being sent is the composer draft. A resend's text
                // comes from a failed row instead and must never clear a draft
                // the user is still editing.
                state.conversation.clear_draft();
            }
            let client_id = state.conversation.begin_send(text, now, delivery);
            state
                .conversation
                .set_send_operation_id(&client_id, operation_id.clone());
            Some(client_id)
        }) else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        if explicit_send {
            let _ = self.shared.backend.clear_draft(&session.key()).await;
        }
        match self
            .shared
            .backend
            .send_message_with_operation_id(
                &operation_id,
                &session.key(),
                text,
                delivery.core_mode(),
            )
            .await
        {
            Ok(handle) => {
                // A queued resend never reuses the failed bubble, so the stale
                // row is dropped only once the replacement is accepted, and only
                // while the Agent is still running (a queued row behind an
                // active turn is the case the old shell-side orchestration
                // handled).
                let discard_after_accept = resend.as_ref().and_then(|resend| {
                    if delivery == AppDeliveryChoice::Queue && resend.was_running {
                        resend.item_id.as_deref()
                    } else {
                        None
                    }
                });
                let accepted = matches!(
                    command_status(handle.status),
                    AppCommandStatus::Accepted | AppCommandStatus::Settled
                );
                let (result, snapshots) = self.shared.mutate(|state| {
                    if state.conversation.session() == Some(session)
                        && state.conversation.accepts_send_receipt(&client_id)
                    {
                        state.conversation.apply_send_receipt(&client_id, &handle);
                        if let Some(item_id) = discard_after_accept {
                            let status = state.conversation.command_status();
                            if matches!(
                                status,
                                AppCommandStatus::Accepted | AppCommandStatus::Settled
                            ) && state.conversation.is_local_failed_item(item_id)
                            {
                                state.conversation.discard_local_item(item_id);
                            }
                        }
                        // Capture the receipt settlement before the claim, because
                        // `begin_interrupt` resets the command banner to
                        // `Submitted` while the interrupt RPC is in flight.
                        let status = state.conversation.command_status();
                        // The accepted receipt is the proof; claim the deferred
                        // stop in the same transition as the receipt application.
                        let claimed = state.conversation.claim_deferred_interrupt();
                        let conv = state.conversation.snapshot();
                        super::sync_session_list_from_conversation(state, session, &conv);
                        return Some(SendProofOutcome::Applied {
                            status,
                            claimed,
                            generation: state.conversation.generation(),
                        });
                    }
                    // The user switched conversations while this send was in
                    // flight. The receipt cannot settle the newly open
                    // conversation, but a stop armed for the submitting one
                    // still owns this proof.
                    if accepted
                        && state.conversation.take_carried_deferred_stop(
                            session,
                            Some(&client_id),
                            None,
                        )
                    {
                        let generation = if state.conversation.session() == Some(session) {
                            state.conversation.generation()
                        } else {
                            generation
                        };
                        return Some(SendProofOutcome::Carried { generation });
                    }
                    if !accepted {
                        state.conversation.discard_carried_deferred_stop(
                            session,
                            Some(&client_id),
                            None,
                        );
                    }
                    None
                });
                match result {
                    Some(SendProofOutcome::Applied {
                        status,
                        claimed,
                        generation: current_generation,
                    }) => {
                        // The deferred dispatch keeps the captured target; clone
                        // the session before moving it into the settled delta.
                        self.shared.publish(
                            snapshots,
                            vec![LiveDelta::CommandSettled {
                                session: session.clone(),
                                status,
                                command_id: Some(handle.command_id.clone()),
                                message_id: handle.message_id.clone(),
                            }],
                        );
                        if claimed {
                            let _ = self
                                .dispatch_deferred_interrupt(session, current_generation)
                                .await;
                        } else if delivery == AppDeliveryChoice::Queue && can_read_queue {
                            let _ = self.refresh_queue().await;
                        }
                    }
                    Some(SendProofOutcome::Carried {
                        generation: current_generation,
                    }) => {
                        self.shared.publish(snapshots, Vec::new());
                        let _ = self
                            .dispatch_deferred_interrupt(session, current_generation)
                            .await;
                    }
                    None => {
                        if delivery == AppDeliveryChoice::Queue && can_read_queue {
                            let _ = self.refresh_queue().await;
                        }
                    }
                }
                Ok(())
            }
            Err(error) => {
                // The live event lane may already have reconciled this
                // submission as committed. A command-lane error or timeout
                // after that proof is not a send failure: converge to settled
                // (and run the deferred interrupt) instead of stranding the
                // command banner in Submitted forever.
                let (converged, snapshots) = self.shared.mutate(|state| {
                    if state.conversation.session() != Some(session) {
                        // The user switched while the command lane was in
                        // flight. A live commit already proved this submission,
                        // so a command-lane failure after that proof is not a
                        // send failure: claim the carried stop and dispatch it
                        // to the submitting conversation, not the newly open
                        // one. A live commit seen on the reopened conversation
                        // may already have dispatched the stop; converge that
                        // proof too so the failure is not surfaced. Without a
                        // live proof the failed send cannot consume the arming.
                        if let Some(dispatch) =
                            state.conversation.converge_live_committed_carried_stop(
                                session,
                                Some(&client_id),
                                None,
                                true,
                            )
                        {
                            return Some((dispatch, generation));
                        }
                        state.conversation.discard_carried_deferred_stop(
                            session,
                            Some(&client_id),
                            None,
                        );
                        return None;
                    }
                    if !state
                        .conversation
                        .converge_send_after_live_commit(&client_id)
                    {
                        return None;
                    }
                    // The live commit proves the send; claim any deferred stop
                    // it carries in the same transition.
                    // A conversation reopened while the send was in flight has
                    // no transient send row left, so its carried stop is
                    // matched by the client identity.
                    let claimed = state.conversation.claim_deferred_interrupt()
                        || state.conversation.take_carried_deferred_stop(
                            session,
                            Some(&client_id),
                            None,
                        );
                    let conv = state.conversation.snapshot();
                    super::sync_session_list_from_conversation(state, session, &conv);
                    let generation = state.conversation.generation();
                    Some((claimed, generation))
                });
                if let Some((claimed, current_generation)) = converged {
                    self.shared.publish(snapshots, Vec::new());
                    if claimed {
                        let _ = self
                            .dispatch_deferred_interrupt(session, current_generation)
                            .await;
                    }
                    return Ok(());
                }
                // A quota block is the one submission failure that carries a
                // retry time and keeps the composer text: Core never retries
                // it by itself, and the user loses nothing they typed.
                let quota_retry_at = match &error {
                    crate::api::CoreError::QuotaExhausted { retry_after_ms, .. } => {
                        Some(retry_after_ms.map(|ms| {
                            u64::try_from(now.max(0))
                                .unwrap_or(0)
                                .saturating_add(u64::from(ms))
                        }))
                    }
                    _ => None,
                };
                let error = AppError::from(error);
                let restore = self.shared.mutate_mut(|state| {
                    // A non-converged failure cannot consume a stop; drop any
                    // carried stop for this submission so a later proof cannot
                    // claim it.
                    state.conversation.discard_carried_deferred_stop(
                        session,
                        Some(&client_id),
                        None,
                    );
                    // A pause bumps the open generation while keeping the same
                    // conversation and its optimistic send; settle that send
                    // against the same open session. A close/reopen resets
                    // `sends`, so a stale receipt cannot settle the new opening.
                    let same_session = state.conversation.session() == Some(session);
                    let in_flight =
                        same_session && state.conversation.has_in_flight_send(&client_id);
                    if in_flight {
                        match quota_retry_at {
                            Some(retry_at) => state.conversation.fail_send_quota(
                                &client_id,
                                &error,
                                retry_at,
                                explicit_send.then_some(text),
                            ),
                            None => state.conversation.fail_send(&client_id, &error),
                        }
                        super::sync_conversation_session_list(state, session);
                    }
                    // Decide whether the submission's text must also survive in
                    // the composer draft. Both explicit sends and resends keep
                    // the quota path's restore and otherwise restore the text
                    // whenever no local bubble owns it on the current session
                    // (for example a rejected Queue send or a failure after
                    // navigating away), without overwriting an existing draft.
                    let wants_draft = (explicit_send && quota_retry_at.is_some())
                        || !same_session
                        || !state.conversation.has_local_bubble_owning_text(text);
                    if !wants_draft {
                        return None;
                    }
                    if same_session && state.conversation.draft_is_empty() {
                        state.conversation.set_draft(Some(text.to_owned()));
                    }
                    let draft = if in_flight {
                        // A user draft typed while the submission was in flight
                        // wins over the submitted text, as before.
                        state
                            .conversation
                            .draft()
                            .filter(|draft| !draft.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| text.to_owned())
                    } else {
                        text.to_owned()
                    };
                    Some((draft, explicit_send && same_session && in_flight))
                });
                if let Some((draft, unconditional)) = restore {
                    if unconditional {
                        let _ = self.shared.backend.save_draft(&session.key(), &draft).await;
                    } else {
                        let existing = self
                            .shared
                            .backend
                            .load_draft(&session.key())
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        if existing.is_empty() {
                            let _ = self.shared.backend.save_draft(&session.key(), &draft).await;
                        }
                    }
                }
                Err(error)
            }
        }
    }

    pub(super) async fn refresh_command(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let view = self
            .shared
            .mutate(|state| state.conversation.command_view().clone())
            .0;
        let command_id = view.command_id;
        if view.status != AppCommandStatus::Uncertain {
            return Ok(());
        }
        let Some(command_id) = command_id else {
            return Ok(());
        };
        let handle = self
            .shared
            .backend
            .refresh_command(&session.key(), &command_id)
            .await
            .map_err(AppError::from)?;
        let Some(handle) = handle else {
            return Ok(());
        };
        let (status, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, &session) {
                return None;
            }
            state.conversation.apply_command_receipt(&handle);
            super::sync_conversation_session_list(state, &session);
            Some(state.conversation.command_status())
        });
        if let Some(status) = status {
            self.shared.publish(
                snapshots,
                vec![LiveDelta::CommandSettled {
                    session,
                    status,
                    command_id: Some(handle.command_id),
                    message_id: handle.message_id,
                }],
            );
        }
        Ok(())
    }

    pub(super) async fn interrupt(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        self.interrupt_at(&session, generation).await
    }

    /// A user stop tap: dispatch now, or defer while a turn-starting send is
    /// still in flight so its completion path can carry the stop.
    pub(super) async fn interrupt_at(
        &self,
        session: &SessionRef,
        generation: u64,
    ) -> AppResult<()> {
        let dispatch_now = self.shared.mutate_mut(|state| {
            if !state.conversation.is_current(generation, session) {
                return false;
            }
            state.conversation.request_interrupt()
        });
        if !dispatch_now {
            return Ok(());
        }
        self.run_interrupt_rpc(session, generation).await
    }

    /// Send the stop RPC for a deferred stop that was already claimed.
    ///
    /// The caller must have claimed the stop with
    /// `claim_deferred_interrupt()` in the same transition that applied its
    /// proof. The captured `session`/`generation` target the conversation the
    /// stop was requested for, never whichever conversation happens to be open
    /// when the deferred work runs.
    pub(super) async fn dispatch_deferred_interrupt(
        &self,
        session: &SessionRef,
        generation: u64,
    ) -> AppResult<()> {
        self.run_interrupt_rpc(session, generation).await
    }

    /// Spawn the interrupt RPC for a carried stop whose proof is already
    /// claimed. The generation only gates applying the finish to the open
    /// conversation; the RPC still targets the submitting session.
    fn spawn_deferred_interrupt(&self, session: &SessionRef, generation: u64) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let controller = AppController {
            shared: Arc::clone(&self.shared),
        };
        let session = session.clone();
        handle.spawn(async move {
            let _ = controller
                .dispatch_deferred_interrupt(&session, generation)
                .await;
        });
    }

    /// Claim a carried stop proved by a reopened conversation's baseline and
    /// dispatch its interrupt. Returns true when an interrupt RPC was spawned.
    fn claim_reopened_carried_stop(&self, session: &SessionRef, generation: u64) -> bool {
        let (claimed, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, session) {
                return false;
            }
            state
                .conversation
                .claim_live_committed_carried_stop_for_current()
        });
        if !claimed {
            return false;
        }
        self.shared.publish(snapshots, Vec::new());
        self.spawn_deferred_interrupt(session, generation);
        true
    }

    /// Shared RPC/finish half of both the user tap and the deferred dispatch.
    async fn run_interrupt_rpc(&self, session: &SessionRef, generation: u64) -> AppResult<()> {
        match self.shared.backend.interrupt(&session.key()).await {
            Ok(handle) => {
                let failure = command_handle_failure(&handle);
                let (status, snapshots) = self.shared.mutate(|state| {
                    if !state.conversation.is_current(generation, session) {
                        return None;
                    }
                    state.conversation.finish_interrupt(&handle);
                    let conv = state.conversation.snapshot();
                    super::sync_session_list_from_conversation(state, session, &conv);
                    Some(state.conversation.command_status())
                });
                if let Some(status) = status {
                    self.shared.publish(
                        snapshots,
                        vec![LiveDelta::CommandSettled {
                            session: session.clone(),
                            status,
                            command_id: Some(handle.command_id.clone()),
                            message_id: handle.message_id.clone(),
                        }],
                    );
                }
                if let Some(error) = failure {
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation(generation, session, |conv| conv.fail_command(&error));
                Err(error)
            }
        }
    }

    pub(super) fn apply_command_for(
        &self,
        generation: u64,
        session: &SessionRef,
        handle: &CommandHandle,
    ) {
        let (status, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, session) {
                return None;
            }
            state.conversation.apply_command_receipt(handle);
            super::sync_conversation_session_list(state, session);
            Some(state.conversation.command_status())
        });
        if let Some(status) = status {
            self.shared.publish(
                snapshots,
                vec![LiveDelta::CommandSettled {
                    session: session.clone(),
                    status,
                    command_id: Some(handle.command_id.clone()),
                    message_id: handle.message_id.clone(),
                }],
            );
        }
    }

    pub(super) async fn refresh_queue(&self) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        // Fence overlapping refreshes so a slower older response cannot apply
        // on top of a newer queue state.
        let Some(token) = self.shared.begin_queue(generation, &session) else {
            return Ok(());
        };
        match self.shared.backend.load_queue(&session.key()).await {
            Ok(queue) => {
                self.shared
                    .update_conversation(generation, &session, |conv| {
                        conv.apply_queue(token, &queue);
                    });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation(generation, &session, |conv| {
                        conv.fail_queue(token, error.clone());
                    });
                Err(error)
            }
        }
    }

    pub(super) async fn queue_action(
        &self,
        item_id: &str,
        action: crate::app_state::snapshot::QueueItemAction,
        text: Option<&str>,
    ) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        if !self
            .shared
            .state
            .lock()
            .expect("app state")
            .conversation
            .queue_available()
        {
            return Err(AppError::new(ErrorCode::Unsupported));
        }
        let action = core_queue_action(action);
        if matches!(action, PendingQueueAction::Edit) && text.is_none() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        match self
            .shared
            .backend
            .mutate_queue(&session.key(), item_id, action, text.unwrap_or_default())
            .await
        {
            Ok(handle) => {
                let failure = command_handle_failure(&handle);
                self.apply_command_for(generation, &session, &handle);
                let still_open = {
                    let state = self.shared.state.lock().expect("app state");
                    state.conversation.is_current(generation, &session)
                };
                let refresh = if still_open {
                    self.refresh_queue().await
                } else {
                    Ok(())
                };
                if let Some(error) = failure {
                    return Err(error);
                }
                refresh
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation(generation, &session, |conv| {
                        // A failed mutation is newer information than any
                        // in-flight refresh, so supersede it before failing.
                        let token = conv.begin_queue();
                        conv.fail_queue(token, error.clone());
                    });
                Err(error)
            }
        }
    }

    pub(super) async fn resolve_approval(&self, approval_id: &str, approve: bool) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let approval = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.approval(approval_id).cloned()
        };
        let approval = approval.ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        if !approval
            .state
            .eq_ignore_ascii_case("APPROVAL_STATE_PENDING")
        {
            return Err(AppError::new(ErrorCode::Conflict));
        }
        match self
            .shared
            .backend
            .resolve_approval(
                &session.host_id,
                approval_id,
                approve,
                &approval.digest,
                approval.version,
            )
            .await
        {
            Ok(handle) => {
                let failure = command_handle_failure(&handle);
                let resolved = failure.is_none();
                let (status, snapshots) = self.shared.mutate(|state| {
                    if !state.conversation.is_current(generation, &session) {
                        return None;
                    }
                    if resolved {
                        state.conversation.remove_approval(approval_id);
                    }
                    state.conversation.apply_command_receipt(&handle);
                    let conv = state.conversation.snapshot();
                    super::sync_session_list_from_conversation(state, &session, &conv);
                    Some(state.conversation.command_status())
                });
                if let Some(status) = status {
                    self.shared.publish(
                        snapshots,
                        vec![LiveDelta::CommandSettled {
                            session,
                            status,
                            command_id: Some(handle.command_id.clone()),
                            message_id: None,
                        }],
                    );
                }
                if let Some(error) = failure {
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if matches!(
                    error.code,
                    ErrorCode::Conflict | ErrorCode::ApprovalDigestMismatch | ErrorCode::NotFound
                ) {
                    if let Ok(approvals) =
                        self.shared.backend.refresh_approvals(&session.key()).await
                    {
                        self.shared
                            .update_conversation(generation, &session, |conv| {
                                conv.replace_approvals(approvals);
                            });
                    }
                }
                Err(error)
            }
        }
    }

    pub(super) async fn answer_questions(
        &self,
        batch_id: &str,
        answers: Vec<QuestionAnswerInput>,
    ) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let batch = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.question_batch(batch_id)
        };
        let batch = batch.ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        if !batch
            .phase_value()
            .is_some_and(|phase| phase.is_answerable())
        {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let answers: Vec<QuestionAnswer> = answers
            .into_iter()
            .map(|answer| QuestionAnswer {
                id: answer.id,
                selected: answer.selected,
                custom: answer.custom,
            })
            .collect();
        let result = self
            .shared
            .backend
            .answer_questions(&session.key(), &batch, answers)
            .await;
        self.finish_question_mutation(generation, session, batch_id, result)
            .await
    }

    pub(super) async fn cancel_question(&self, batch_id: &str) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let batch = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.question_batch(batch_id)
        };
        let batch = batch.ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        if batch.phase_value() != Some(crate::api::QuestionPhase::Open) {
            return Err(AppError::new(ErrorCode::Unsupported));
        }
        let result = self
            .shared
            .backend
            .cancel_question(&session.key(), &batch)
            .await;
        self.finish_question_mutation(generation, session, batch_id, result)
            .await
    }

    async fn finish_question_mutation(
        &self,
        generation: u64,
        session: SessionRef,
        batch_id: &str,
        result: Result<crate::api::CommandHandle, crate::CoreError>,
    ) -> AppResult<()> {
        match result {
            Ok(handle) => {
                let failure = command_handle_failure(&handle);
                let resolved = failure.is_none();
                let (status, snapshots) = self.shared.mutate(|state| {
                    if !state.conversation.is_current(generation, &session) {
                        return None;
                    }
                    if resolved {
                        state.conversation.remove_question(batch_id);
                    }
                    state.conversation.apply_command_receipt(&handle);
                    let conv = state.conversation.snapshot();
                    super::sync_session_list_from_conversation(state, &session, &conv);
                    Some(state.conversation.command_status())
                });
                if let Some(status) = status {
                    self.shared.publish(
                        snapshots,
                        vec![LiveDelta::CommandSettled {
                            session,
                            status,
                            command_id: Some(handle.command_id.clone()),
                            message_id: None,
                        }],
                    );
                }
                if let Some(error) = failure {
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation(generation, &session, |conv| conv.fail_command(&error));
                if matches!(error.code, ErrorCode::Conflict | ErrorCode::NotFound) {
                    if let Ok(questions) =
                        self.shared.backend.refresh_questions(&session.key()).await
                    {
                        self.shared
                            .update_conversation(generation, &session, |conv| {
                                conv.replace_questions(questions);
                            });
                    }
                }
                Err(error)
            }
        }
    }
}

/// Schedule a single-flight session list reconcile for `host_id`.
///
/// Repeated connectivity or catalog-invalidation signals while a load is
/// already in flight coalesce into one follow-up pass instead of spawning
/// overlapping RPCs.
pub(super) fn schedule_session_list_reconcile(shared: Arc<Shared>, host_id: String) {
    if host_id.is_empty() {
        return;
    }
    let mut guard = shared
        .session_list_reconcile
        .lock()
        .expect("session list reconcile");
    if guard.in_flight_host.as_deref() == Some(host_id.as_str()) {
        guard.dirty_host = Some(host_id);
        return;
    }
    if let Some(previous) = guard.task.take() {
        previous.abort();
    }
    guard.in_flight_host = Some(host_id.clone());
    guard.dirty_host = None;
    let cancel = shared.identity_child_token();
    let shared_for_task = Arc::clone(&shared);
    let task = tokio::spawn(async move {
        let mut next_host = Some(host_id);
        while let Some(target_host) = next_host {
            if cancel.is_cancelled() {
                break;
            }
            let started = shared_for_task.mutate_mut(|state| {
                if state.session_list.host_id() != target_host {
                    return None;
                }
                let scope = state.identity_scope();
                let page_token = state.session_list.begin_load(&target_host);
                let request = state.session_list.page_request(&target_host);
                Some((scope, page_token, request))
            });
            if let Some((scope, page_token, request)) = started {
                let _ =
                    finish_load_sessions_shared(&shared_for_task, scope, page_token, request).await;
            }
            let mut guard = shared_for_task
                .session_list_reconcile
                .lock()
                .expect("session list reconcile");
            if let Some(dirty) = guard.dirty_host.take() {
                guard.in_flight_host = Some(dirty.clone());
                next_host = Some(dirty);
            } else {
                guard.in_flight_host = None;
                next_host = None;
            }
        }
    });
    guard.task = Some(task);
}

async fn finish_load_sessions_shared(
    shared: &Arc<Shared>,
    scope: ScopeToken,
    page_token: OpToken,
    request: crate::api::SessionListRequest,
) -> AppResult<()> {
    let host_id = request.host_id.as_str();
    // Cache-first paint: project cached SQLite rows before the network so
    // the list has content immediately. The page then replaces them.
    let cached = shared
        .backend
        .cached_sessions(host_id)
        .await
        .unwrap_or_default();
    let seen_marks = shared
        .backend
        .session_seen_marks(host_id)
        .await
        .unwrap_or_default();
    // `Some(None)` is an authoritative cache miss; a failed read stays `None`
    // so it cannot erase a preference another transition just recorded.
    let create_preference = shared.backend.create_preference(host_id).await.ok();
    if !cached.is_empty() {
        shared.commit(&scope, |state| {
            if let Some(preference) = create_preference.as_ref() {
                state.session_list.apply_create_preference(
                    host_id,
                    preference
                        .as_ref()
                        .map(|(agent_id, cwd)| (agent_id.as_str(), cwd.as_str())),
                );
            }
            // Cached rows are the only Agent provenance available on an
            // offline start; seed the memo before any catalog hydration runs.
            for summary in &cached {
                if !summary.instance_id.is_empty() {
                    state.session_management.record_session_agent(
                        host_id,
                        &summary.session_id,
                        &summary.instance_id,
                    );
                }
            }
            state
                .session_list
                .apply_cached(page_token, host_id, &cached, &seen_marks, &[]);
        });
    }
    let (page, agents) = tokio::join!(
        shared.backend.load_session_page(&request),
        shared.backend.load_session_agents(host_id)
    );
    let agents_result = agents
        .ok()
        .map(|raw| crate::app_state::stores::session_list::agent_summaries(&raw));
    let agents = agents_result.as_deref().unwrap_or(&[]);
    match page {
        Ok(list) => {
            let mut seen_marks = seen_marks;
            absorb_open_session_seen_shared(shared, host_id, &list, &mut seen_marks).await;
            shared.commit(&scope, |state| {
                if let Some(preference) = create_preference.as_ref() {
                    state.session_list.apply_create_preference(
                        host_id,
                        preference
                            .as_ref()
                            .map(|(agent_id, cwd)| (agent_id.as_str(), cwd.as_str())),
                    );
                }
                for summary in &list.sessions {
                    if !summary.instance_id.is_empty() {
                        state.session_management.record_session_agent(
                            host_id,
                            &summary.session_id,
                            &summary.instance_id,
                        );
                    }
                }
                state.session_list.apply_page(
                    page_token,
                    host_id,
                    &list,
                    &seen_marks,
                    agents,
                    false,
                );
            });
            Ok(())
        }
        Err(error) => {
            let error = AppError::from(error);
            let no_enabled_agents = error.code == crate::app_state::ErrorCode::InstanceUnavailable
                && request.instance_id.is_none()
                && agents_result.as_ref().is_some_and(|list| {
                    list.iter().all(|agent| {
                        agent.availability
                            == crate::app_state::snapshot::AgentAvailability::Disabled
                    })
                });
            if no_enabled_agents {
                shared.commit(&scope, |state| {
                    if let Some(preference) = create_preference.as_ref() {
                        state.session_list.apply_create_preference(
                            host_id,
                            preference
                                .as_ref()
                                .map(|(agent_id, cwd)| (agent_id.as_str(), cwd.as_str())),
                        );
                    }
                    state
                        .session_list
                        .apply_no_enabled_agents(page_token, host_id, agents);
                });
                return Ok(());
            }
            shared.commit(&scope, |state| {
                if let Some(preference) = create_preference.as_ref() {
                    state.session_list.apply_create_preference(
                        host_id,
                        preference
                            .as_ref()
                            .map(|(agent_id, cwd)| (agent_id.as_str(), cwd.as_str())),
                    );
                }
                if let Some(agents) = agents_result.as_deref() {
                    state.session_list.apply_agents(page_token, host_id, agents);
                }
                state.session_list.fail(page_token, error.clone());
            });
            Err(error)
        }
    }
}

async fn absorb_open_session_seen_shared(
    shared: &Arc<Shared>,
    host_id: &str,
    list: &crate::api::SessionList,
    seen_marks: &mut std::collections::HashMap<String, i64>,
) {
    let open_session_id = {
        let state = shared.state.lock().expect("app state");
        state
            .conversation
            .session()
            .filter(|open| open.host_id == host_id)
            .map(|open| open.session_id.clone())
    };
    let Some(open_id) = open_session_id else {
        return;
    };
    let Some(summary) = list
        .sessions
        .iter()
        .find(|summary| summary.session_id == open_id)
    else {
        return;
    };
    if summary.updated_at_unix_ms <= 0 {
        return;
    }
    let entry = seen_marks.entry(open_id.clone()).or_insert(0);
    *entry = (*entry).max(summary.updated_at_unix_ms);
    let key = crate::api::SessionKey {
        host_id: host_id.to_owned(),
        session_id: open_id,
    };
    let _ = shared
        .backend
        .mark_session_seen(&key, summary.updated_at_unix_ms)
        .await;
}

/// Reconnect an open conversation for `host_id` when it is stuck in a
/// recoverable offline/failure state with no running observation task.
pub(super) fn schedule_conversation_auto_reconnect(shared: Arc<Shared>, host_id: String) {
    if host_id.is_empty() {
        return;
    }
    let has_running_observation = shared
        .observation
        .lock()
        .expect("observation lock")
        .as_ref()
        .is_some_and(|obs| !obs.task.is_finished());
    if has_running_observation {
        return;
    }
    let target = shared.mutate_mut(|state| {
        if !state.conversation.needs_auto_reconnect(&host_id) {
            return None;
        }
        state.conversation.begin_reconnect()
    });
    let Some((session, generation)) = target else {
        return;
    };
    tokio::spawn(async move {
        let _ = start_observation_shared(&shared, generation, &session).await;
    });
}

/// Reattach the paused open conversation for `host_id` on a foreground resume or
/// a restored network path.
///
/// This is the Core-owned replacement for the shell's manual reconnect: it
/// reopens the same session observation under the normal generation fence and
/// keeps the timeline, draft and queue projection. It is a no-op when no
/// conversation is open, the conversation belongs to another Host, the
/// conversation is not paused or recoverably offline, or an observation is
/// already running (which also makes repeated dispatches idempotent). No network
/// I/O happens before the caller returns: the observation starts on a background
/// task.
pub(super) fn schedule_resume_conversation_reconnect(shared: Arc<Shared>, host_id: String) {
    if host_id.is_empty() {
        return;
    }
    let has_running_observation = shared
        .observation
        .lock()
        .expect("observation lock")
        .as_ref()
        .is_some_and(|obs| !obs.task.is_finished());
    if has_running_observation {
        return;
    }
    let target = shared.mutate_mut(|state| {
        if !state.conversation.needs_resume_reconnect(&host_id) {
            return None;
        }
        let transport_connected = state.shell.host(&host_id).is_some_and(|host| {
            host.connection == crate::app_state::snapshot::HostConnectionState::Connected
        });
        state
            .conversation
            .begin_reconnect_with_transport(transport_connected)
    });
    let Some((session, generation)) = target else {
        return;
    };
    tokio::spawn(async move {
        let _ = start_observation_shared(&shared, generation, &session).await;
    });
}

async fn start_observation_shared(
    shared: &Arc<Shared>,
    generation: u64,
    session: &SessionRef,
) -> AppResult<()> {
    let _observation_start = shared.observation_start.lock().await;
    let still_open = {
        let state = shared.state.lock().expect("app state");
        state.conversation.is_current(generation, session)
    };
    if !still_open {
        return Ok(());
    }
    let key = session.key();
    let packet_bytes = whalerein_proto::default_transport_profile_values().packet_bytes;
    let interests = ObservationInterests::paged_conversation(30, packet_bytes);
    match shared.backend.observe(&key, interests).await {
        Ok(subscription) => {
            let still_open = {
                let state = shared.state.lock().expect("app state");
                state.conversation.is_current(generation, session)
            };
            if !still_open {
                return Ok(());
            }
            let shared_for_task = Arc::clone(shared);
            let watched = session.clone();
            let mut events = subscription.events;
            let task = tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    shared_for_task.apply_event(generation, event);
                }
                shared_for_task.end_watch(generation, &watched);
            });
            let mut observation = shared.observation.lock().expect("observation lock");
            *observation = Some(Observation { task });
            Ok(())
        }
        Err(error) => {
            let error = AppError::from(error);
            shared.update_conversation_quiet(generation, session, |conv| {
                let has_cache = !conv.snapshot().timeline.is_empty();
                if has_cache {
                    conv.mark_unavailable(
                        crate::app_state::stores::conversation::availability_for_error(&error),
                        error.clone(),
                    );
                } else {
                    conv.open_failed(error.clone());
                }
            });
            Err(error)
        }
    }
}
