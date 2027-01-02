//! Drafts, session list, conversation observation, history, send, queue, approvals and questions.

use super::*;
use crate::app_state::backend::{DraftDocument, RemoteDirEntry, SendAttachments};
use crate::app_state::snapshot::{
    AppCompletionItem, AppCompletionItemKind, AppCompletionStatus, AppCompletionTrigger,
    AppDraftLocalUploadKind, AppDraftUploadState,
};
use crate::app_state::stores::completion::{
    completion_status, detect_trigger, is_confirmed_offline, CompletionCommit,
};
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
        /// Staged uploads whose composer rows an accepted send cleared.
        cleared_uploads: Vec<crate::app_state::snapshot::AppDraftLocalUpload>,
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

/// Whether a failed queue mutation may still have been applied by the Host.
///
/// `UnknownResult` (an `Uncertain`/`Idle`/`Submitted` receipt) and `Timeout`
/// prove neither acceptance nor refusal; every other error is a definite
/// refusal that is newer information than the optimistic projection.
fn queue_mutation_outcome_is_ambiguous(error: &AppError) -> bool {
    matches!(error.code, ErrorCode::UnknownResult | ErrorCode::Timeout)
}

impl AppController {
    pub(super) async fn load_draft(&self, session: &SessionRef) -> AppResult<()> {
        let generation = self.result_generation_for(session);
        let document = self
            .shared
            .backend
            .load_draft_document(&session.key())
            .await
            .map_err(AppError::from)?;
        let document = document.map(reconcile_staged_uploads).unwrap_or_default();
        self.shared.update(|state| {
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                // Restoring a persisted draft (which also closes any popup) is
                // a newer composer intent than an in-flight `@` probe.
                self.shared
                    .composer_input_seq
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                state.conversation.apply_draft_document(document);
            }
        });
        Ok(())
    }

    pub(super) async fn save_draft(&self, session: &SessionRef, text: &str) -> AppResult<()> {
        if text.len() > crate::drafts::MAX_DRAFT_BYTES {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let generation = self.result_generation_for(session);
        // Snapshot the desired document and record its revision under the same
        // state lock as the in-memory draft projection. Persistence must not
        // depend on `session` still being the open target afterwards: a
        // `SaveDraft` that lands after a switch or close is still that session's
        // newest text (iOS flushes fire-and-forget on switch and recovers a
        // failed send on the old route).
        let (revision, target) = self.shared.mutate_mut(|state| {
            let current = generation
                .is_some_and(|generation| state.conversation.is_current(generation, session));
            if current {
                state.conversation.set_draft(Some(text.to_owned()));
                let target = DraftPersistTarget::Document(state.conversation.draft_document());
                let revision = self
                    .shared
                    .record_draft_change_locked(session, target.clone());
                return (revision, target);
            }
            let target = match self.shared.latest_draft_write(session) {
                // The newest recorded intent already carries this session's
                // attachment metadata (staged or saved while it was open):
                // replace only the text. Building on that intent avoids reading
                // a disk row that an older in-flight write has not refreshed.
                Some((_, DraftPersistTarget::Document(document))) => {
                    DraftPersistTarget::Document(crate::app_state::backend::DraftDocument {
                        text: text.to_owned(),
                        ..document
                    })
                }
                // The whole draft was explicitly cleared or moved into a send:
                // its attachments were cleared with it, so new text must not
                // resurrect them from a stale persisted row.
                Some((_, DraftPersistTarget::Clear)) => {
                    DraftPersistTarget::Document(crate::app_state::backend::DraftDocument {
                        text: text.to_owned(),
                        ..Default::default()
                    })
                }
                // No intent recorded yet in this controller (for example a
                // failed send recovering an old route from a previous process),
                // or the newest intent is a post-close clear that preserved
                // attachments: the writer reads the persisted document so its
                // attachment metadata survives.
                _ => DraftPersistTarget::TextPreservingAttachments(text.to_owned()),
            };
            let revision = self
                .shared
                .record_draft_change_locked(session, target.clone());
            (revision, target)
        });
        // The document carries the draft text plus the attachment metadata, so
        // one write keeps the persisted composer consistent. The write carries
        // a monotone revision and repairs itself if a newer revision lands
        // while it is in flight (see `persist_draft_target`).
        let _ = self
            .persist_draft_target(session, revision, target, false)
            .await;
        Ok(())
    }

    pub(super) async fn clear_draft(&self, session: &SessionRef) -> AppResult<()> {
        enum ClearWrite {
            Current {
                revision: u64,
                target: DraftPersistTarget,
                propagate_error: bool,
            },
            NotCurrent {
                revision: u64,
            },
        }
        let generation = self.result_generation_for(session);
        let write = self.shared.mutate_mut(|state| {
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                // Clearing the draft is a newer composer intent than any
                // in-flight completion probe.
                self.shared
                    .composer_input_seq
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                state.conversation.clear_draft();
                let document = state.conversation.draft_document();
                if document.local_uploads.is_empty() && document.remote_refs.is_empty() {
                    let revision = self
                        .shared
                        .record_draft_change_locked(session, DraftPersistTarget::Clear);
                    ClearWrite::Current {
                        revision,
                        target: DraftPersistTarget::Clear,
                        propagate_error: true,
                    }
                } else {
                    let target = DraftPersistTarget::Document(document);
                    let revision = self
                        .shared
                        .record_draft_change_locked(session, target.clone());
                    ClearWrite::Current {
                        revision,
                        target,
                        propagate_error: false,
                    }
                }
            } else {
                // If `ClearDraft` raced behind `CloseConversation`, never wipe
                // persisted attachments — only clear the text field.
                let revision = self.shared.record_draft_change_locked(
                    session,
                    DraftPersistTarget::ClearTextPreservingAttachments,
                );
                ClearWrite::NotCurrent { revision }
            }
        });
        match write {
            ClearWrite::Current {
                revision,
                target,
                propagate_error,
            } => {
                self.persist_draft_target(session, revision, target, propagate_error)
                    .await
                    .map_err(AppError::from)?;
            }
            ClearWrite::NotCurrent { revision } => {
                self.persist_draft_target(
                    session,
                    revision,
                    DraftPersistTarget::ClearTextPreservingAttachments,
                    true,
                )
                .await
                .map_err(AppError::from)?;
            }
        }
        Ok(())
    }

    /// Persist one desired draft target through the backend.
    ///
    /// `ClearTextPreservingAttachments` mirrors the post-close `ClearDraft`
    /// rule: only the text is cleared, attachments already on disk survive.
    async fn write_draft_target(
        &self,
        session: &SessionRef,
        target: &DraftPersistTarget,
    ) -> CoreResult<()> {
        match target {
            DraftPersistTarget::Document(document) => {
                self.shared
                    .backend
                    .save_draft_document(&session.key(), document)
                    .await
            }
            DraftPersistTarget::Clear => self.shared.backend.clear_draft(&session.key()).await,
            DraftPersistTarget::TextPreservingAttachments(text) => {
                // A non-current save whose base document is only on disk: keep
                // whatever attachment metadata is persisted and replace just
                // the text. An empty result clears the draft rows entirely.
                let existing = self
                    .shared
                    .backend
                    .load_draft_document(&session.key())
                    .await
                    .ok()
                    .flatten();
                let mut document = existing.unwrap_or_default();
                document.text = text.clone();
                if document.is_empty() {
                    self.shared.backend.clear_draft(&session.key()).await
                } else {
                    self.shared
                        .backend
                        .save_draft_document(&session.key(), &document)
                        .await
                }
            }
            DraftPersistTarget::ClearTextPreservingAttachments => {
                let existing = self
                    .shared
                    .backend
                    .load_draft_document(&session.key())
                    .await
                    .ok()
                    .flatten();
                if let Some(mut document) = existing {
                    if !document.local_uploads.is_empty() || !document.remote_refs.is_empty() {
                        document.text.clear();
                        let _ = self
                            .shared
                            .backend
                            .save_draft_document(&session.key(), &document)
                            .await;
                        return Ok(());
                    }
                }
                self.shared.backend.clear_draft(&session.key()).await
            }
        }
    }

    /// Latest-wins draft writer.
    ///
    /// Writes the newest recorded target. If a newer revision is recorded
    /// while this write is in flight (the backend call completed last with an
    /// older captured document), loop and write the new latest target instead
    /// of returning with stale text/metadata on disk. Plain backend write
    /// failures keep the existing best-effort semantics: a failed initial
    /// `SaveDraft` write is swallowed, while an explicit `ClearDraft` clear
    /// still surfaces its own clear error.
    async fn persist_draft_target(
        &self,
        session: &SessionRef,
        revision: u64,
        target: DraftPersistTarget,
        propagate_initial_error: bool,
    ) -> CoreResult<()> {
        let Some((latest_revision, latest_target)) = self.shared.latest_draft_write(session) else {
            return Ok(());
        };
        let (mut write_revision, mut write_target, mut initial_attempt) =
            if latest_revision == revision {
                (revision, target, true)
            } else {
                // A newer intent was already recorded before this write began:
                // writing the stale target would be pure last-writer damage.
                (latest_revision, latest_target, false)
            };
        loop {
            if let Err(error) = self.write_draft_target(session, &write_target).await {
                if initial_attempt && propagate_initial_error {
                    return Err(error);
                }
                return Ok(());
            }
            initial_attempt = false;
            let Some((latest_revision, latest_target)) = self.shared.latest_draft_write(session)
            else {
                return Ok(());
            };
            if latest_revision == write_revision {
                return Ok(());
            }
            // A newer draft intent was accepted while this older write was in
            // flight. Write that latest target now so the last backend write
            // for this session is always the newest coherent document.
            write_revision = latest_revision;
            write_target = latest_target;
        }
    }

    /// Persist the current draft document for one session.
    ///
    /// Captures text + attachment metadata under the state lock together with a
    /// fresh monotone revision, so ordering matches the in-memory draft order.
    /// Best effort: a failed draft write never fails the user action that
    /// produced it, exactly like the text-only draft path.
    pub(super) async fn persist_draft_document(&self, session: &SessionRef) {
        let generation = self.result_generation_for(session);
        let record = {
            let state = self.shared.state.lock().expect("app state");
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                let document = state.conversation.draft_document();
                let target = DraftPersistTarget::Document(document);
                let revision = self
                    .shared
                    .record_draft_change_locked(session, target.clone());
                Some((revision, target))
            } else {
                None
            }
        };
        let Some((revision, target)) = record else {
            return;
        };
        let _ = self
            .persist_draft_target(session, revision, target, false)
            .await;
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

    // -----------------------------------------------------------------
    // Unified `/` and `@` completion
    // -----------------------------------------------------------------

    /// Project the composer text/caret and open or refresh `/`/`@` completion.
    ///
    /// A `@` trigger issues one bounded workspace search in the same dispatch so
    /// the popup is never left loading without an owner. Only a confirmed
    /// offline Host/Agent projects `HostOffline`; the transient `Syncing` window
    /// keeps the popup available.
    pub(super) async fn update_composer_cursor(
        &self,
        text: String,
        cursor_utf16: u32,
    ) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let host_id = session.host_id.clone();
        let detected = detect_trigger(&text, cursor_utf16);
        let is_at_trigger = detected
            .as_ref()
            .is_some_and(|trigger| trigger.kind == AppCompletionTrigger::At);
        // Project the local draft synchronously before any Host RPC so plain
        // typing and `/` triggers never wait on the network and a slow Host
        // response can never roll back newer composer text.
        let (applied, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, &session) {
                return None;
            }
            let input_seq = self
                .shared
                .composer_input_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            // Cheap O(1) projection: typing must not clone the transcript just
            // to read the connection presentation.
            let presentation = state.conversation.connection_presentation();
            let catalog = state.conversation.completion_catalog().to_vec();
            // The visible-row filter walk is only needed to scope an `@`
            // workspace search; plain text/cursor typing returns before using
            // it and must stay O(1) in the session inventory size.
            let workspace_root = if is_at_trigger {
                state
                    .session_list
                    .visible_row(&session.host_id, &session.session_id)
                    .map(|row| row.cwd.clone())
                    .filter(|cwd| !cwd.is_empty())
            } else {
                None
            };
            let known_can_browse = state.conversation.can_browse_host();
            let offline = is_confirmed_offline(&presentation);
            // Treat every live `@` trigger as loading until capability + search
            // settle, even before `known_can_browse` has been probed once, so
            // the popup never flashes "No matches" before results arrive.
            let initial_searching = !offline && is_at_trigger;
            let initial_status = completion_status(&presentation, initial_searching);
            let seed_at_items = if let Some(trigger) = detected
                .as_ref()
                .filter(|t| t.kind == AppCompletionTrigger::At)
            {
                let root_key = workspace_root.clone().unwrap_or_default();
                let cached = self
                    .shared
                    .at_completion_cache
                    .lock()
                    .expect("at completion cache")
                    .get(&(host_id.clone(), root_key))
                    .filter(|entry| entry.fetched_at.elapsed() <= Duration::from_secs(30))
                    .map(|entry| entry.items.clone());
                let source = cached.unwrap_or_else(|| state.conversation.current_at_items());
                crate::app_state::stores::completion::filter_at_items(&source, &trigger.query)
            } else {
                Vec::new()
            };
            state.conversation.update_composer(
                text.clone(),
                cursor_utf16,
                &catalog,
                known_can_browse,
                initial_status,
                seed_at_items.clone(),
            );
            Some((input_seq, presentation, workspace_root, seed_at_items))
        });
        self.shared.publish(snapshots, Vec::new());
        let Some((input_seq, presentation, workspace_root, seed_at_items)) = applied else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        if !is_at_trigger {
            return Ok(());
        }
        let Some(detected) = detected else {
            return Ok(());
        };
        // Debounce every non-empty `@` query (whether or not the local cache
        // has seeded candidates) so rapid typing does not trigger a Host BFS
        // RPC storm per keystroke; bare `@` still opens immediately.
        if !detected.query.is_empty() {
            tokio::time::sleep(Duration::from_millis(120)).await;
            if self
                .shared
                .composer_input_seq
                .load(std::sync::atomic::Ordering::SeqCst)
                != input_seq
            {
                return Ok(());
            }
        }
        // Only an `@` popup can browse the Host; probe capabilities and search
        // asynchronously, fencing every state write against `input_seq` inside
        // the state lock so a newer keystroke is never overwritten.
        let can_browse = self
            .shared
            .backend
            .remote_fs_capabilities(&host_id)
            .await
            .map(|capabilities| capabilities.browse)
            .unwrap_or(false);
        let offline = is_confirmed_offline(&presentation);
        let searching = !offline && can_browse;
        let status = completion_status(&presentation, searching);
        let mut still_current = false;
        let applied_caps = self
            .shared
            .update_conversation(generation, &session, |conv| {
                if self
                    .shared
                    .composer_input_seq
                    .load(std::sync::atomic::Ordering::SeqCst)
                    != input_seq
                {
                    return;
                }
                // The capability answer only refreshes status/browse support
                // for the exact `@` popup this keystroke opened. Commit/dismiss/
                // clear advance the input fence above; the draft/popup match in
                // the store is a second guard so a late answer can never rewrite
                // newer text or reopen a popup the user already dismissed.
                if !conv.refresh_completion_probe(
                    &text,
                    AppCompletionTrigger::At,
                    &detected.query,
                    can_browse,
                    seed_at_items.clone(),
                    status,
                ) {
                    return;
                }
                still_current = true;
            });
        if !applied_caps || !still_current || !searching {
            return Ok(());
        }
        let root = workspace_root.unwrap_or_default();
        let (status, items) = match self
            .shared
            .backend
            .search_workspace_files(&host_id, &root, &detected.query, 50)
            .await
        {
            Ok(page) => {
                let items: Vec<_> = page.entries.iter().map(completion_item).collect();
                if detected.query.is_empty() {
                    let mut cache = self
                        .shared
                        .at_completion_cache
                        .lock()
                        .expect("at completion cache");
                    if cache.len() >= 8 {
                        cache.clear();
                    }
                    cache.insert(
                        (host_id.clone(), root.clone()),
                        CachedAtCompletion {
                            items: items.clone(),
                            fetched_at: std::time::Instant::now(),
                        },
                    );
                }
                (AppCompletionStatus::Ready, items)
            }
            Err(error) => {
                let code = AppError::from(error).code;
                let status = if matches!(code, ErrorCode::HostOffline | ErrorCode::Unavailable) {
                    AppCompletionStatus::HostOffline
                } else {
                    AppCompletionStatus::Ready
                };
                (status, Vec::new())
            }
        };
        self.shared
            .update_conversation(generation, &session, |conv| {
                if self
                    .shared
                    .composer_input_seq
                    .load(std::sync::atomic::Ordering::SeqCst)
                    != input_seq
                {
                    return;
                }
                if !conv.completion_probe_matches(&text, AppCompletionTrigger::At, &detected.query)
                {
                    return;
                }
                conv.apply_completion_items(
                    AppCompletionTrigger::At,
                    &detected.query,
                    items,
                    status,
                );
            });
        Ok(())
    }

    /// Commit one completion row and run the instant command when applicable.
    pub(super) async fn apply_composer_completion(&self, item_id: &str) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let host_name = self.host_display_name(&session.host_id);
        let (commit, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, &session) {
                return None;
            }
            let commit = state.conversation.commit_completion(item_id, &host_name);
            if commit.is_some() {
                // Selecting a completion row is a newer composer intent than
                // any in-flight `@` capability/search probe: advance the input
                // fence so a late answer cannot rewrite the committed mention
                // or reopen the popup.
                self.shared
                    .composer_input_seq
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            commit
        });
        self.shared.publish(snapshots, Vec::new());
        let Some(commit) = commit else {
            return Err(AppError::new(ErrorCode::InvalidInput));
        };
        if let CompletionCommit::DrillDirectory {
            draft,
            cursor_utf16,
        } = commit
        {
            return self.update_composer_cursor(draft, cursor_utf16).await;
        }
        if matches!(commit, CompletionCommit::RemoteRef { .. }) {
            self.persist_draft_document(&session).await;
        }
        if let CompletionCommit::Instant { trigger, .. } = commit {
            let (capabilities, running) = self.capabilities();
            let preference = self.default_running_delivery();
            let projection = CapabilityProjection::from_session(capabilities.as_ref());
            let choices = projection.delivery_choices(running);
            let delivery = if running {
                effective_running_delivery(preference, &choices)
            } else {
                effective_idle_delivery(&choices)
            };
            self.submit_message(&session, generation, &trigger, delivery, None)
                .await?;
        }
        Ok(())
    }

    /// Load the owning Agent's `/` command and skill catalog.
    pub(super) async fn load_composer_commands(&self, session: &SessionRef) -> AppResult<()> {
        let generation = self.result_generation_for(session);
        let commands = self
            .shared
            .backend
            .composer_commands(&session.key())
            .await
            .unwrap_or_default();
        let items: Vec<AppCompletionItem> = commands
            .iter()
            .map(|command| AppCompletionItem {
                id: command.id.clone(),
                title: command.trigger_name.clone(),
                subtitle: command.description.clone(),
                trigger_name: command.trigger_name.clone(),
                kind: match command.kind {
                    crate::app_state::backend::ComposerCommandKind::Command => {
                        AppCompletionItemKind::Command
                    }
                    crate::app_state::backend::ComposerCommandKind::Skill => {
                        AppCompletionItemKind::Skill
                    }
                },
                instant: command.instant,
                path: None,
            })
            .collect();
        self.shared.update(|state| {
            if generation
                .is_some_and(|generation| state.conversation.is_current(generation, session))
            {
                state.conversation.set_completion_catalog(items);
            }
        });
        Ok(())
    }

    // -----------------------------------------------------------------
    // Draft attachments
    // -----------------------------------------------------------------

    /// Stage one shell-copied local attachment on the composer draft.
    pub(super) async fn stage_local_upload(
        &self,
        staging_path: String,
        name: String,
        media_type: String,
        size_bytes: u64,
        kind: AppDraftLocalUploadKind,
    ) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let (result, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, &session) {
                return Err(AppError::new(ErrorCode::NotOpen));
            }
            let thumbnail_path = (kind.is_image() || crate::api::is_image_media_type(&media_type))
                .then(|| staging_path.clone());
            state.conversation.stage_local_upload(
                staging_path.clone(),
                name.clone(),
                media_type.clone(),
                size_bytes,
                kind,
                thumbnail_path,
            )
        });
        self.shared.publish(snapshots, Vec::new());
        result?;
        self.persist_draft_document(&session).await;
        Ok(())
    }

    /// Remove one draft attachment or remote reference.
    pub(super) async fn remove_draft_item(&self, id: &str) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let ((removed, orphaned_uploads), snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, &session) {
                return (false, Vec::new());
            }
            let (removed, removed_uploads) = state.conversation.remove_draft_item_with_uploads(id);
            if !removed {
                return (false, Vec::new());
            }
            // The user explicitly removed this chip. Its staging bytes are
            // private user content copied only for the live draft, so release
            // them now unless a durable outbox entry (in-flight upload,
            // accepted-awaiting-echo, or failed/resend bubble) still owns the
            // same staging/thumbnail path. Remote-ref chips yield no local
            // uploads, so removing one never touches another chip's files.
            let orphans: Vec<_> = removed_uploads
                .into_iter()
                .filter(|upload| {
                    !state.outbox.references_staging_path(&upload.staging_path)
                        && !upload.thumbnail_path.as_deref().is_some_and(|thumbnail| {
                            state.outbox.references_staging_path(thumbnail)
                        })
                })
                .collect();
            (true, orphans)
        });
        self.shared.publish(snapshots, Vec::new());
        if !removed {
            return Err(AppError::new(ErrorCode::NotFound));
        }
        delete_staged_uploads(&orphaned_uploads);
        self.persist_draft_document(&session).await;
        Ok(())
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
        // Start the Agent catalog read alongside the page RPC, but never let it
        // gate the page: rows commit as soon as the page returns and the fresh
        // catalog reconciles them under the load-more fence.
        let catalog = start_session_agents(&self.shared, host_id).await;
        match self.shared.backend.load_session_page(&request).await {
            Ok(list) => {
                let seen_marks = self
                    .shared
                    .backend
                    .session_seen_marks(host_id)
                    .await
                    .unwrap_or_default();
                self.shared.commit(&scope, |state| {
                    state
                        .session_list
                        .apply_page(token, host_id, &list, &seen_marks, &[], true);
                    if state.session_list.page_is_current(host_id, token, true) {
                        // A load-more page is as authoritative as page one for
                        // every Host summary it carries: resolve the accepted
                        // running hold from the Host's own `running` value.
                        for summary in &list.sessions {
                            state.outbox.clear_accepted_host_sync(&SessionRef::new(
                                host_id,
                                &summary.session_id,
                            ));
                        }
                    }
                });
                reconcile_session_agents(&self.shared, &scope, host_id, token, true, catalog).await;
                Ok(())
            }
            Err(error) => {
                // The page failed, so the catalog reply is not consumed here;
                // a transparent page-one reload below starts its own read.
                catalog.abort();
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
        let (generation, dropped_uploads) = self.shared.mutate_mut(|state| {
            let dropped: Vec<_> = state
                .conversation
                .drain_pending_sent_uploads()
                .into_iter()
                .filter(|upload| !state.outbox.references_staging_path(&upload.staging_path))
                .collect();
            state.conversation.open(session);
            state
                .conversation
                .sync_client_counter(state.outbox.max_sequence());
            let outbox_entries = state.outbox.entries_for_session(session);
            state.conversation.hydrate_outbox_entries(&outbox_entries);
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            (state.conversation.generation(), dropped)
        });
        delete_staged_uploads(&dropped_uploads);
        // A carried stop already proved by a live commit (before the switch or
        // while another conversation was current) can dispatch as soon as its
        // submitting conversation reopens, without waiting for the baseline or
        // the command lane.
        self.claim_reopened_carried_stop(session, generation).await;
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
                let has_cache_dir = self.shared.backend.attachment_cache_dir().is_some();
                let (retired_ids, sent_upload_seeds, retired_uploads) =
                    self.shared.mutate_mut(|state| {
                        if !state.conversation.is_current(generation, session) {
                            return (Vec::new(), Vec::new(), Vec::new());
                        }
                        state.conversation.apply_cached_history(&messages);
                        let retired = state
                            .outbox
                            .retire_committed_for_session(session, &messages);
                        if !retired.is_empty() {
                            // The cached baseline is proof for these entries:
                            // heal hydrated pending / phantom failed bubbles and
                            // converge the command banner in the same transition.
                            state
                                .conversation
                                .reconcile_outbox_commits(&retired, &messages);
                        }
                        let ids: Vec<String> = retired
                            .iter()
                            .map(|retired| retired.entry.client_id.clone())
                            .collect();
                        // A retired accepted entry's staged photos must seed
                        // Core's attachment cache BEFORE their staging files
                        // are released; deleting first loses the local copy.
                        let mut seeds = Vec::new();
                        if has_cache_dir && !retired.is_empty() {
                            seeds = state
                                .conversation
                                .take_sent_upload_seeds_for_retired(&retired, &messages);
                        }
                        let seeded_paths: std::collections::HashSet<&str> = seeds
                            .iter()
                            .map(|(upload, _, _, _)| upload.staging_path.as_str())
                            .collect();
                        let mut uploads = Vec::new();
                        for retired in &retired {
                            for upload in &retired.entry.attachments.local_uploads {
                                if seeded_paths.contains(upload.staging_path.as_str()) {
                                    continue;
                                }
                                if state.outbox.references_staging_path(&upload.staging_path) {
                                    continue;
                                }
                                uploads.push(upload.clone());
                            }
                        }
                        (ids, seeds, uploads)
                    });
                for client_id in retired_ids {
                    let _ = self.shared.backend.delete_outbox_entry(&client_id).await;
                }
                if !sent_upload_seeds.is_empty() {
                    self.shared
                        .seed_sent_uploads_into_attachment_cache(session, sent_upload_seeds);
                }
                delete_staged_uploads(&retired_uploads);
                self.claim_reopened_carried_stop(session, generation).await;
            }
        }
        let cached_capabilities = self
            .shared
            .backend
            .cached_session_capabilities(&key)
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
        let need_remote_capabilities = cached_capabilities.is_none();
        let still_open = self.shared.mutate_mut(|state| {
            if !state.conversation.is_current(generation, session) {
                return false;
            }
            // The session list already knows whether this session is running.
            // Keep that guard until the live State event arrives so a running
            // session never briefly offers start-if-idle.
            state
                .conversation
                .apply_capabilities(cached_capabilities, running);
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
        if need_remote_capabilities {
            let shared = Arc::clone(&self.shared);
            let bg_session = session.clone();
            let bg_key = key.clone();
            tokio::spawn(async move {
                let Ok(Some(capabilities)) =
                    shared.backend.load_session_capabilities(&bg_key).await
                else {
                    return;
                };
                shared.update_conversation_quiet(generation, &bg_session, |conv| {
                    conv.update_capabilities(Some(capabilities));
                });
            });
        }
        let last_session = crate::app_state::snapshot::LastSessionRef {
            host_id: session.host_id.clone(),
            session_id: session.session_id.clone(),
            title,
        };
        // Reflect the opened session in shell state immediately so offline or
        // slow-network opens never lag behind, then start network observation
        // before awaiting local SQLite/fsync persistence.
        self.shared.update(|state| {
            if state.conversation.is_current(generation, session) {
                state.shell.set_last_session(Some(last_session.clone()));
            }
        });
        let obs_result = self.start_observation(generation, session).await;
        if seen_at > 0 {
            let _ = self.shared.backend.mark_session_seen(&key, seen_at).await;
        }
        let still_current = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.is_current(generation, session)
        };
        if still_current {
            let _ = self.shared.backend.set_last_session(last_session).await;
        }
        obs_result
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
        // Capture the continuation and open the request fence in the same
        // transition, so a replacement/cached reload that lands while the RPC
        // is in flight invalidates this token instead of letting the late page
        // splice onto the new window.
        let ((continuation, _request_token), snapshots) =
            self.shared
                .mutate(|state| -> (Option<(Option<String>, u64)>, ()) {
                    if !state.conversation.is_current(generation, &session) {
                        return (None, ());
                    }
                    if state.conversation.older_history_in_flight() {
                        // One older-page read at a time. The in-flight request
                        // owns the window and the outcome; a second one would
                        // drop the surviving page.
                        return (None, ());
                    }
                    if state.conversation.history_window_capped() {
                        // The window is at its memory budget; requesting another
                        // page would either be refused or splice a gap across the
                        // trimmed head. Reopening the conversation restores paging.
                        return (None, ());
                    }
                    let continuation = state.conversation.history_continuation();
                    let token = state.conversation.begin_older_history();
                    (Some((continuation, token)), ())
                });
        let Some((continuation, token)) = continuation else {
            return Ok(());
        };
        self.shared.publish(snapshots, Vec::new());
        match self
            .shared
            .backend
            .load_history(&session.key(), continuation)
            .await
        {
            Ok(page) => {
                let (_, snapshots) = self.shared.mutate(|state| {
                    if state.conversation.is_current(generation, &session) {
                        state.conversation.apply_older_page(token, &page);
                    }
                });
                self.shared.publish(snapshots, Vec::new());
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let (applied, snapshots) = self.shared.mutate(|state| {
                    if state.conversation.is_current(generation, &session) {
                        state.conversation.fail_older_history(token, error.clone())
                    } else {
                        false
                    }
                });
                self.shared.publish(snapshots, Vec::new());
                if applied {
                    Err(error)
                } else {
                    // A superseded older-page read (or an invalidated window)
                    // must not surface its failure over the replacement state.
                    Ok(())
                }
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
        self.claim_reopened_carried_stop(&session, generation).await;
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
        let ((settled, outbox_save, outbox_removed), snapshots) = self.shared.mutate(|state| {
            let (outbox_save, outbox_removed) = state.outbox.reconcile_recovery_by_operation(
                &result.operation_id,
                proved,
                rejected,
            );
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
                    return (
                        Some(FollowProofOutcome::Carried { generation }),
                        outbox_save,
                        outbox_removed,
                    );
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
                return (None, outbox_save, outbox_removed);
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
            (
                Some(FollowProofOutcome::Applied {
                    status,
                    command_id: command.command_id,
                    message_id: command.message_id,
                    claimed,
                    generation: state.conversation.generation(),
                }),
                outbox_save,
                outbox_removed,
            )
        });
        if let Some(entry) = outbox_save {
            let _ = self.shared.backend.save_outbox_entry(&entry).await;
        }
        if let Some(removed) = outbox_removed {
            let _ = self
                .shared
                .backend
                .delete_outbox_entry(&removed.client_id)
                .await;
            delete_staged_uploads(&removed.attachments.local_uploads);
        }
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
        let has_attachments = !self
            .shared
            .state
            .lock()
            .expect("app state")
            .conversation
            .draft_attachments()
            .is_empty();
        if text.trim().is_empty() && !has_attachments {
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
        let has_attachments = !self
            .shared
            .state
            .lock()
            .expect("app state")
            .conversation
            .resend_attachments(item_id)
            .is_empty();
        if text.trim().is_empty() && !has_attachments {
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
        let resend_item = resend.as_ref().and_then(|resend| resend.item_id.clone());
        let mut draft_clear: Option<(u64, DraftPersistTarget)> = None;
        let shared = &self.shared;
        let submitted = self.shared.mutate_mut(
            |state| -> AppResult<(
                String,
                SendAttachments,
                crate::app_state::stores::outbox::OutboxEntry,
                bool,
            )> {
                if !state.conversation.is_current(generation, session) {
                    return Err(AppError::new(ErrorCode::NotOpen));
                }
                state.conversation.set_delivery(delivery);
                let attachments = if explicit_send {
                    state.conversation.validate_draft_attachments()?;
                    state.conversation.draft_attachments()
                } else {
                    state
                        .conversation
                        .resend_attachments(resend_item.as_deref())
                };
                if explicit_send {
                    // The text and attachments being sent belong to the
                    // composer draft. Clear both immediately so the message and
                    // its attachments move into the conversation stream
                    // together, without deleting staging files until the Host
                    // accepts the submission. A resend comes from a failed row
                    // and must never clear a draft the user is still editing.
                    state.conversation.clear_draft();
                    state.conversation.clear_draft_attachments();
                    // Sending clears the draft and closes any completion
                    // popup: advance the input fence so a capability/search
                    // answer started for the sent text cannot reopen it.
                    shared
                        .composer_input_seq
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // The draft rows are being cleared for sending; record the
                    // clear as the newest draft intent under the same state
                    // lock so an older in-flight SaveDraft cannot resurrect
                    // the sent text afterwards.
                    let revision =
                        shared.record_draft_change_locked(session, DraftPersistTarget::Clear);
                    draft_clear = Some((revision, DraftPersistTarget::Clear));
                }
                let queued_behind_turn =
                    delivery == AppDeliveryChoice::Queue && state.conversation.running();
                state
                    .conversation
                    .sync_client_counter(state.outbox.max_sequence());
                // Snapshot the committed user messages already visible before
                // this submission. A later history/cache baseline may only
                // retire this entry on content for messages that are new
                // relative to this snapshot; an older same-text message (or an
                // earlier attachment message) is never proof for this send.
                let (baseline_user_ids, baseline_complete) = state
                    .conversation
                    .baseline_user_messages()
                    .map_or((None, false), |(ids, complete)| (Some(ids), complete));
                let client_id = state.conversation.begin_send_with_attachments(
                    text,
                    &attachments,
                    now,
                    delivery,
                    resend_item.as_deref(),
                );
                let sequence = state.conversation.send_sequence(&client_id);
                state
                    .conversation
                    .set_send_operation_id(&client_id, operation_id.clone());
                state
                    .conversation
                    .set_send_attachments(&client_id, attachments.clone());
                let outbox_entry = crate::app_state::stores::outbox::OutboxEntry {
                    client_id: client_id.clone(),
                    sequence,
                    operation_id: operation_id.clone(),
                    session: session.clone(),
                    text: text.to_owned(),
                    delivery,
                    attachments: attachments.clone(),
                    created_at_unix_ms: now,
                    state: crate::app_state::stores::outbox::OutboxState::Sending,
                    interrupt_after_send: false,
                    stop_dispatched: false,
                    queued_behind_turn,
                    accepted_pending_host_sync: false,
                    baseline_user_ids,
                    baseline_complete,
                };
                state.outbox.upsert(outbox_entry.clone());
                Ok((client_id, attachments, outbox_entry, queued_behind_turn))
            },
        );
        let (client_id, attachments, outbox_entry, queued_behind_turn) = match submitted {
            Ok(submitted) => submitted,
            Err(error) => return Err(error),
        };
        let _ = self.shared.backend.save_outbox_entry(&outbox_entry).await;
        if let Some((revision, target)) = draft_clear {
            let _ = self
                .persist_draft_target(session, revision, target, false)
                .await;
        }
        match self
            .shared
            .backend
            .send_message_with_attachments(
                &operation_id,
                &session.key(),
                text,
                delivery.core_mode(),
                &attachments,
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
                let receipt_status = command_status(handle.status);
                let accepted = matches!(
                    receipt_status,
                    AppCommandStatus::Accepted | AppCommandStatus::Settled
                );
                let has_cache_dir = self.shared.backend.attachment_cache_dir().is_some();
                let (
                    (
                        result,
                        outbox_save,
                        outbox_delete,
                        extra_uploads_to_delete,
                        restore_draft_doc,
                    ),
                    snapshots,
                ) = self.shared.mutate(|state| {
                    let mut outbox_save: Option<crate::app_state::stores::outbox::OutboxEntry> =
                        None;
                    let mut outbox_delete: Vec<String> = Vec::new();
                    let mut extra_uploads_to_delete: Vec<
                        crate::app_state::snapshot::AppDraftLocalUpload,
                    > = Vec::new();
                    let mut restore_draft_doc = false;

                    if state.conversation.session() == Some(session)
                        && state.conversation.accepts_send_receipt(&client_id)
                    {
                        // A live committed echo may already have settled this
                        // submission while its command receipt was still in
                        // flight. In that case the outbox entry must be retired
                        // (or deleted if not yet retired), never retained as a
                        // stranded Accepted row waiting for an echo that has
                        // already been applied.
                        let live_settled_before_receipt =
                            accepted && state.conversation.send_settled_by_commit(&client_id);
                        state.conversation.apply_send_receipt(&client_id, &handle);
                        if !accepted
                            && explicit_send
                            && !state
                                .conversation
                                .has_local_bubble_owning_send(&client_id, text)
                        {
                            state.conversation.restore_draft_attachments(
                                &attachments,
                                Some(ErrorCode::HostRejected.as_str()),
                            );
                            restore_draft_doc = true;
                        }
                        if let Some(item_id) = discard_after_accept {
                            let status = state.conversation.command_status();
                            if matches!(
                                status,
                                AppCommandStatus::Accepted | AppCommandStatus::Settled
                            ) && state.conversation.is_local_failed_item(item_id)
                            {
                                state.conversation.discard_local_item(item_id);
                                if state.outbox.remove(item_id).is_some() {
                                    outbox_delete.push(item_id.to_owned());
                                }
                            }
                        }
                        // Capture the receipt settlement before the claim, because
                        // `begin_interrupt` resets the command banner to
                        // `Submitted` while the interrupt RPC is in flight.
                        let status = state.conversation.command_status();
                        // The accepted receipt is the proof; claim the deferred
                        // stop in the same transition as the receipt application.
                        // Both owners are consumed and persisted: the
                        // conversation clears its transient flags, and the
                        // durable outbox records that its stop was dispatched,
                        // so a later reopen cannot replay it from the accepted
                        // entry.
                        let conversation_claimed = state.conversation.claim_deferred_interrupt()
                            || state.conversation.take_carried_deferred_stop(
                                session,
                                Some(&client_id),
                                None,
                            );
                        let outbox_claimed = accepted && state.outbox.claim_interrupt(&client_id);
                        let claimed = conversation_claimed || outbox_claimed;
                        // Update durable outbox entry.
                        if accepted {
                            if delivery == AppDeliveryChoice::Queue {
                                if state.outbox.remove(&client_id).is_some() {
                                    outbox_delete.push(client_id.clone());
                                }
                            } else if live_settled_before_receipt {
                                // The live commit already proved this send and
                                // seeded its uploads; the later receipt only
                                // settles the command lane.
                                if let Some(removed) = state.outbox.remove(&client_id) {
                                    outbox_delete.push(client_id.clone());
                                    extra_uploads_to_delete
                                        .extend(removed.attachments.local_uploads);
                                }
                            } else {
                                let (updated, evicted) = state.outbox.mark_accepted(
                                    &client_id,
                                    Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
                                    handle.message_id.clone(),
                                );
                                if !has_cache_dir {
                                    state.outbox.clear_local_uploads(&client_id);
                                }
                                // Persist the post-claim entry (disarmed and
                                // stop-dispatched), never the pre-claim clone.
                                outbox_save = state.outbox.entry_clone(&client_id).or(updated);
                                for entry in evicted {
                                    outbox_delete.push(entry.client_id);
                                    extra_uploads_to_delete.extend(entry.attachments.local_uploads);
                                }
                            }
                        } else if receipt_status == AppCommandStatus::Uncertain {
                            outbox_save = state.outbox.mark_uncertain(
                                &client_id,
                                Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
                                None,
                            );
                        } else if receipt_status == AppCommandStatus::Rejected {
                            if queued_behind_turn {
                                if state.outbox.remove(&client_id).is_some() {
                                    outbox_delete.push(client_id.clone());
                                }
                                restore_draft_doc = true;
                            } else {
                                outbox_save = state.outbox.mark_failed(
                                    &client_id,
                                    AppError::new(ErrorCode::HostRejected),
                                );
                            }
                        }
                        // An accepted send hands its local staging files over
                        // so Core can seed the attachment cache once the Host
                        // echoes the committed user message with its cache key;
                        // in cacheless environments (CLI/tests) delete them now.
                        let cleared_uploads = if accepted {
                            let uploads = state
                                .conversation
                                .take_send_attachments(&client_id)
                                .local_uploads;
                            if has_cache_dir && !live_settled_before_receipt {
                                state.conversation.remember_sent_uploads(uploads)
                            } else {
                                uploads
                            }
                        } else {
                            Vec::new()
                        };
                        let conv = state.conversation.snapshot();
                        super::sync_session_list_from_conversation(state, session, &conv);
                        return (
                            Some(SendProofOutcome::Applied {
                                status,
                                claimed,
                                generation: state.conversation.generation(),
                                cleared_uploads,
                            }),
                            outbox_save,
                            outbox_delete,
                            extra_uploads_to_delete,
                            restore_draft_doc,
                        );
                    }
                    // The user exited or switched conversations while this send
                    // was in flight. Update the durable outbox, keep the
                    // session list accurate, and dispatch any armed stop.
                    if accepted {
                        if delivery == AppDeliveryChoice::Queue {
                            let mut candidate_uploads = Vec::new();
                            if let Some(removed) = state.outbox.remove(&client_id) {
                                outbox_delete.push(client_id.clone());
                                candidate_uploads.extend(removed.attachments.local_uploads);
                            }
                            if let Some(item_id) = discard_after_accept {
                                if let Some(removed) = state.outbox.remove(item_id) {
                                    outbox_delete.push(item_id.to_owned());
                                    candidate_uploads.extend(removed.attachments.local_uploads);
                                }
                            }
                            for upload in candidate_uploads {
                                if !state.outbox.references_staging_path(&upload.staging_path)
                                    && !extra_uploads_to_delete
                                        .iter()
                                        .any(|u| u.staging_path == upload.staging_path)
                                {
                                    extra_uploads_to_delete.push(upload);
                                }
                            }
                        } else {
                            let (updated, evicted) = state.outbox.mark_accepted(
                                &client_id,
                                Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
                                handle.message_id.clone(),
                            );
                            outbox_save = if !has_cache_dir {
                                state.outbox.clear_local_uploads(&client_id).or(updated)
                            } else {
                                updated
                            };
                            for entry in evicted {
                                outbox_delete.push(entry.client_id);
                                extra_uploads_to_delete.extend(entry.attachments.local_uploads);
                            }
                            if !has_cache_dir {
                                extra_uploads_to_delete.extend(attachments.local_uploads.clone());
                            }
                            if let Some(row) = state
                                .session_list
                                .row(&session.host_id, &session.session_id)
                            {
                                let needs_confirmation = row.status
                                    == crate::app_state::snapshot::SessionStatus::NeedsConfirmation;
                                state.session_list.sync_live_status(
                                    &session.host_id,
                                    &session.session_id,
                                    needs_confirmation,
                                    true,
                                    None,
                                );
                            }
                        }
                        let carried_claimed = state.conversation.take_carried_deferred_stop(
                            session,
                            Some(&client_id),
                            None,
                        );
                        let outbox_claimed = state.outbox.claim_interrupt(&client_id);
                        if carried_claimed || outbox_claimed {
                            // The durable entry must persist the consumed stop
                            // even when the carried conversation proof claimed
                            // it, otherwise reopening before the echo would
                            // hydrate the armed flag and dispatch a second
                            // interrupt RPC.
                            if let Some(entry) = state.outbox.entry_clone(&client_id) {
                                outbox_save = Some(entry);
                            }
                            let generation = if state.conversation.session() == Some(session) {
                                state.conversation.generation()
                            } else {
                                generation
                            };
                            return (
                                Some(SendProofOutcome::Carried { generation }),
                                outbox_save,
                                outbox_delete,
                                extra_uploads_to_delete,
                                restore_draft_doc,
                            );
                        }
                    } else {
                        state.conversation.discard_carried_deferred_stop(
                            session,
                            Some(&client_id),
                            None,
                        );
                        if receipt_status == AppCommandStatus::Uncertain {
                            outbox_save = state.outbox.mark_uncertain(
                                &client_id,
                                Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
                                None,
                            );
                        } else if queued_behind_turn {
                            if state.outbox.remove(&client_id).is_some() {
                                outbox_delete.push(client_id.clone());
                            }
                            restore_draft_doc = true;
                        } else {
                            outbox_save = state
                                .outbox
                                .mark_failed(&client_id, AppError::new(ErrorCode::HostRejected));
                        }
                        if !state.outbox.has_running_send(session) {
                            if let Some(row) = state
                                .session_list
                                .row(&session.host_id, &session.session_id)
                            {
                                let needs_confirmation = row.status
                                    == crate::app_state::snapshot::SessionStatus::NeedsConfirmation;
                                state.session_list.sync_live_status(
                                    &session.host_id,
                                    &session.session_id,
                                    needs_confirmation,
                                    false,
                                    None,
                                );
                            }
                        }
                    }
                    (
                        None,
                        outbox_save,
                        outbox_delete,
                        extra_uploads_to_delete,
                        restore_draft_doc,
                    )
                });
                if let Some(entry) = outbox_save {
                    let _ = self.shared.backend.save_outbox_entry(&entry).await;
                }
                for id in outbox_delete {
                    let _ = self.shared.backend.delete_outbox_entry(&id).await;
                }
                delete_staged_uploads(&extra_uploads_to_delete);
                if restore_draft_doc {
                    self.restore_persisted_draft_document(session, text, &attachments, false)
                        .await;
                }
                match result {
                    Some(SendProofOutcome::Applied {
                        status,
                        claimed,
                        generation: current_generation,
                        cleared_uploads,
                    }) => {
                        delete_staged_uploads(&cleared_uploads);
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
                        self.shared.publish(snapshots, Vec::new());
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
                        if let Some(dispatch) =
                            state.conversation.converge_live_committed_carried_stop(
                                session,
                                Some(&client_id),
                                None,
                                true,
                            )
                        {
                            let _ = state.outbox.remove(&client_id);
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
                        && !state
                            .conversation
                            .converge_send_from_carried_proof(&client_id)
                    {
                        return None;
                    }
                    let _ = state.outbox.remove(&client_id);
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
                    let _ = self.shared.backend.delete_outbox_entry(&client_id).await;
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
                let (outbox_save, outbox_delete, restore) = self.shared.mutate_mut(|state| {
                    // A non-converged failure cannot consume a stop; drop any
                    // carried stop for this submission so a later proof cannot
                    // claim it.
                    state.conversation.discard_carried_deferred_stop(
                        session,
                        Some(&client_id),
                        None,
                    );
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
                    let drop_from_outbox = quota_retry_at.is_some() || queued_behind_turn;
                    let (outbox_save, outbox_delete) = if drop_from_outbox {
                        let removed = state.outbox.remove(&client_id).is_some();
                        (None, removed)
                    } else if in_flight
                        && matches!(error.code, ErrorCode::UnknownResult | ErrorCode::Timeout)
                    {
                        // The conversation is still open on this send and the
                        // live store already projects its nonterminal failure
                        // as `Uncertain` (`fail_send`). Persist that same
                        // uncertainty like the receipt `Uncertain` branch does
                        // instead of a terminal `Failed` row, so reopen and
                        // restart preserve the uncertain outcome. Any already
                        // armed pre-timeout stop stays on the entry for a late
                        // accepted proof to claim once.
                        //
                        // A send that timed out only after its conversation
                        // was closed or switched away keeps the existing
                        // retryable `Failed` contract: the shell presents a
                        // retryable message/photo bubble for that case, so
                        // changing it to `Uncertain` would alter unrelated
                        // recovery UX.
                        (
                            state
                                .outbox
                                .mark_uncertain(&client_id, None, Some(error.clone())),
                            false,
                        )
                    } else {
                        (state.outbox.mark_failed(&client_id, error.clone()), false)
                    };
                    if !same_session && !state.outbox.has_running_send(session) {
                        if let Some(row) = state
                            .session_list
                            .row(&session.host_id, &session.session_id)
                        {
                            let needs_confirmation = row.status
                                == crate::app_state::snapshot::SessionStatus::NeedsConfirmation;
                            state.session_list.sync_live_status(
                                &session.host_id,
                                &session.session_id,
                                needs_confirmation,
                                false,
                                None,
                            );
                        }
                    }
                    // Restore to the composer draft only when no local bubble
                    // owns the failed submission (quota block or queued-behind-
                    // turn send). Normal failures stay in the outbox as a
                    // retryable failed bubble in the session timeline, even
                    // after navigating away, so attachments are never dropped
                    // and a new draft is never clobbered.
                    let wants_draft = (explicit_send && quota_retry_at.is_some())
                        || queued_behind_turn
                        || (same_session
                            && !state
                                .conversation
                                .has_local_bubble_owning_send(&client_id, text));
                    if !wants_draft {
                        return (outbox_save, outbox_delete, None);
                    }
                    if same_session && state.conversation.draft_is_empty() {
                        state.conversation.set_draft(Some(text.to_owned()));
                    }
                    if same_session {
                        state
                            .conversation
                            .restore_draft_attachments(&attachments, Some(error.code.as_str()));
                    }
                    let draft = if in_flight {
                        state
                            .conversation
                            .draft()
                            .filter(|draft| !draft.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| text.to_owned())
                    } else {
                        text.to_owned()
                    };
                    (
                        outbox_save,
                        outbox_delete,
                        Some((draft, explicit_send && same_session && in_flight)),
                    )
                });
                if let Some(entry) = outbox_save {
                    let _ = self.shared.backend.save_outbox_entry(&entry).await;
                } else if outbox_delete {
                    let _ = self.shared.backend.delete_outbox_entry(&client_id).await;
                }
                if let Some((draft, unconditional)) = restore {
                    self.restore_persisted_draft_document(
                        session,
                        &draft,
                        &attachments,
                        unconditional,
                    )
                    .await;
                }
                Err(error)
            }
        }
    }

    /// Persist a restored draft document (text + attachments) without losing
    /// attachments or overwriting a newer non-empty draft when `unconditional`
    /// is false.
    pub(super) async fn restore_persisted_draft_document(
        &self,
        session: &SessionRef,
        text: &str,
        attachments: &SendAttachments,
        unconditional: bool,
    ) {
        let document = DraftDocument {
            text: text.to_owned(),
            remote_refs: attachments.remote_refs.clone(),
            local_uploads: attachments.local_uploads.clone(),
        };
        if document.is_empty() {
            return;
        }
        // Restore is a fallback for a draft that a failed send cleared. It may
        // only become the newest draft intent while the latest recorded target
        // is still a clear (or no draft write has been recorded yet). If any
        // newer Document intent exists — a SaveDraft typed after the send
        // cleared, or a freshly staged chip — that newer writer owns the disk
        // draft and the older restore must be skipped, even if its disk read
        // saw the pre-save empty state or `unconditional` was requested.
        let record_restore = |target: DraftPersistTarget| -> Option<u64> {
            let _state = self.shared.state.lock().expect("app state");
            let newer_intent =
                self.shared
                    .latest_draft_write(session)
                    .is_some_and(|(_, latest)| {
                        !matches!(
                            latest,
                            DraftPersistTarget::Clear
                                | DraftPersistTarget::ClearTextPreservingAttachments
                        )
                    });
            if newer_intent {
                None
            } else {
                Some(self.shared.record_draft_change_locked(session, target))
            }
        };
        if unconditional {
            let target = DraftPersistTarget::Document(document);
            let Some(revision) = record_restore(target.clone()) else {
                return;
            };
            let _ = self
                .persist_draft_target(session, revision, target, false)
                .await;
            return;
        }
        let existing = self
            .shared
            .backend
            .load_draft_document(&session.key())
            .await
            .ok()
            .flatten();
        if existing.as_ref().is_none_or(DraftDocument::is_empty) {
            let target = DraftPersistTarget::Document(document);
            let Some(revision) = record_restore(target.clone()) else {
                return;
            };
            let _ = self
                .persist_draft_target(session, revision, target, false)
                .await;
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
        let (dispatch_now, outbox_saves) = self.shared.mutate_mut(|state| {
            if !state.conversation.is_current(generation, session) {
                return (false, Vec::new());
            }
            let dispatch_now = state.conversation.request_interrupt();
            let saves = if dispatch_now {
                // A direct stop consumes every deferred arming for this
                // session (including an already-armed pre-timeout stop on an
                // uncertain send); persist that so a restart cannot replay it.
                state.outbox.mark_stop_dispatched_for_session(session)
            } else {
                state.outbox.arm_interrupt(session).into_iter().collect()
            };
            (dispatch_now, saves)
        });
        for entry in outbox_saves {
            let _ = self.shared.backend.save_outbox_entry(&entry).await;
        }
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
    ///
    /// The durable outbox arm is consumed and persisted in the same transition
    /// as the dispatch so the later accepted send receipt can never claim the
    /// same stop again for a second interrupt RPC.
    async fn claim_reopened_carried_stop(&self, session: &SessionRef, generation: u64) -> bool {
        let ((claimed, outbox_save), snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, session) {
                return (None, None);
            }
            let Some(client_id) = state
                .conversation
                .claim_live_committed_carried_stop_for_current()
            else {
                return (None, None);
            };
            state.outbox.claim_interrupt(&client_id);
            let outbox_save = state.outbox.entry_clone(&client_id);
            (Some(client_id), outbox_save)
        });
        if claimed.is_none() {
            return false;
        }
        if let Some(entry) = outbox_save {
            let _ = self.shared.backend.save_outbox_entry(&entry).await;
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
                    .update_conversation(generation, session, |conv| {
                        conv.fail_interrupt_command(&error);
                    });
                Err(error)
            }
        }
    }

    pub(super) fn apply_command_for(
        &self,
        generation: u64,
        session: &SessionRef,
        handle: &CommandHandle,
        command_token: u64,
    ) {
        let (status, snapshots) = self.shared.mutate(|state| {
            if !state.conversation.is_current(generation, session) {
                return None;
            }
            // Only apply this auxiliary receipt if no newer send/interrupt
            // claimed the shared banner while its RPC was in flight.
            state
                .conversation
                .apply_auxiliary_receipt(command_token, handle);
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
        self.refresh_queue_for(generation, &session).await
    }

    /// Refresh one exact conversation target's queue.
    ///
    /// Explicit refreshes use the current open target; the reconcile read
    /// after an ambiguous queue mutation passes the target captured before its
    /// RPC. The generation check and `queue_fence` token make a late answer a
    /// no-op instead of overwriting a closed, switched or reopened
    /// conversation's newer state.
    async fn refresh_queue_for(&self, generation: u64, session: &SessionRef) -> AppResult<()> {
        // Fence overlapping refreshes so a slower older response cannot apply
        // on top of a newer queue state.
        let Some(token) = self.shared.begin_queue(generation, session) else {
            return Ok(());
        };
        match self.shared.backend.load_queue(&session.key()).await {
            Ok(queue) => {
                self.shared
                    .update_conversation(generation, session, |conv| {
                        conv.apply_queue(token, &queue);
                    });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation(generation, session, |conv| {
                        conv.fail_queue(token, error.clone());
                    });
                Err(error)
            }
        }
    }

    /// Reconcile the queue with Host truth after a mutation whose outcome is
    /// ambiguous, only while the same conversation generation is still open.
    ///
    /// One bounded `load_queue` read; best effort, so a failed or superseded
    /// read never replaces the mutation's own uncertain error.
    async fn reconcile_queue_after_mutation(&self, generation: u64, session: &SessionRef) {
        let still_open = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.is_current(generation, session)
        };
        if still_open {
            let _ = self.refresh_queue_for(generation, session).await;
        }
    }

    pub(super) async fn queue_action(
        &self,
        item_id: &str,
        action: crate::app_state::snapshot::QueueItemAction,
        text: Option<&str>,
    ) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let action = core_queue_action(action);
        if matches!(action, PendingQueueAction::Edit) && text.is_none() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let text = text.unwrap_or_default();
        let (command_token, rollback) = self
            .shared
            .mutate_mut(|state| {
                if !state.conversation.queue_available() {
                    return None;
                }
                let token = state.conversation.begin_auxiliary_command();
                let rollback = state
                    .conversation
                    .begin_queue_mutation(item_id, action, text);
                // The projection is a state transition like any other: the
                // session row's queued count must move with it instead of
                // waiting for a later authoritative read.
                super::sync_conversation_session_list(state, &session);
                Some((token, rollback))
            })
            .ok_or_else(|| AppError::new(ErrorCode::Unsupported))?;
        match self
            .shared
            .backend
            .mutate_queue(&session.key(), item_id, action, text)
            .await
        {
            Ok(handle) => {
                let failure = command_handle_failure(&handle);
                self.apply_command_for(generation, &session, &handle, command_token);
                let Some(error) = failure else {
                    // The accepted mutation is authoritative. Confirming it is
                    // a follow-up read: when that read fails, the mutation did
                    // not, and reporting the read error would resurface the
                    // already-applied change as a failure the user retries.
                    self.reconcile_queue_after_mutation(generation, &session)
                        .await;
                    return Ok(());
                };
                // A refused mutation is newer information than the local
                // projection, so restore the row the shell stopped showing.
                self.shared
                    .update_conversation(generation, &session, |conv| {
                        conv.rollback_queue_mutation(rollback);
                        conv.fail_auxiliary_command(command_token, &error);
                    });
                if queue_mutation_outcome_is_ambiguous(&error) {
                    // An `Uncertain`/`Idle`/`Submitted` receipt does not prove
                    // the Host refused the change: it may have applied it while
                    // the result was lost. Keep the uncertain banner, then read
                    // the authoritative queue so the strip converges to Host
                    // truth instead of asserting the pre-mutation state.
                    self.reconcile_queue_after_mutation(generation, &session)
                        .await;
                }
                Err(error)
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update_conversation(generation, &session, |conv| {
                        // A failed mutation is newer information than the local
                        // projection, so restore the exact previous observation
                        // instead of leaving a phantom row.
                        conv.rollback_queue_mutation(rollback);
                        conv.fail_auxiliary_command(command_token, &error);
                    });
                if queue_mutation_outcome_is_ambiguous(&error) {
                    // A timeout/unknown RPC may have been applied by the Host.
                    // Reconcile with one bounded read before returning the
                    // uncertain outcome; a failed follow-up read never replaces
                    // the mutation's own error.
                    self.reconcile_queue_after_mutation(generation, &session)
                        .await;
                }
                Err(error)
            }
        }
    }

    pub(super) async fn resolve_approval(&self, approval_id: &str, approve: bool) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let (approval, command_token) = {
            let mut state = self.shared.state.lock().expect("app state");
            let approval = state.conversation.approval(approval_id).cloned();
            let token = state.conversation.begin_auxiliary_command();
            (approval, token)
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
                        state
                            .conversation
                            .remove_approval(approval_id, approval.version);
                    }
                    state
                        .conversation
                        .apply_auxiliary_receipt(command_token, &handle);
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
                    .update_conversation(generation, &session, |conv| {
                        conv.fail_auxiliary_command(command_token, &error);
                    });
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
        let (batch, command_token) = {
            let mut state = self.shared.state.lock().expect("app state");
            let batch = state.conversation.question_batch(batch_id);
            let token = state.conversation.begin_auxiliary_command();
            (batch, token)
        };
        let batch = batch.ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        if !batch
            .phase_value()
            .is_some_and(|phase| phase.is_answerable())
        {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        // An answer set that names no question, repeats one, or selects a label
        // the batch does not offer is malformed. Rejecting it here keeps the
        // batch answerable instead of resolving it against a Host that cannot
        // attribute the answer to anything.
        if !Self::answers_match_the_batch(&batch, &answers) {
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
        self.finish_question_mutation(
            generation,
            session,
            batch_id,
            batch.version,
            result,
            command_token,
        )
        .await
    }

    /// Whether every submitted answer belongs to the batch and only selects labels
    /// the batch offers.
    ///
    /// The shell (and the CLI) builds this list from what it displays, so a mismatch
    /// means a stale or hand-written answer set. The Host cannot attribute it, and
    /// resolving the batch would silently drop the user's intent.
    fn answers_match_the_batch(
        batch: &crate::api::QuestionBatchInfo,
        answers: &[QuestionAnswerInput],
    ) -> bool {
        if answers.is_empty() {
            return false;
        }
        let mut seen = std::collections::HashSet::with_capacity(answers.len());
        answers.iter().all(|answer| {
            if !seen.insert(answer.id.as_str()) {
                return false;
            }
            let Some(question) = batch
                .questions
                .iter()
                .find(|question| question.id == answer.id)
            else {
                return false;
            };
            question.options.is_empty()
                || answer
                    .selected
                    .iter()
                    .all(|label| question.options.iter().any(|option| &option.label == label))
        })
    }

    pub(super) async fn cancel_question(&self, batch_id: &str) -> AppResult<()> {
        let (session, generation) = self.session_scope()?;
        let (batch, command_token) = {
            let mut state = self.shared.state.lock().expect("app state");
            let batch = state.conversation.question_batch(batch_id);
            let token = state.conversation.begin_auxiliary_command();
            (batch, token)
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
        self.finish_question_mutation(
            generation,
            session,
            batch_id,
            batch.version,
            result,
            command_token,
        )
        .await
    }

    async fn finish_question_mutation(
        &self,
        generation: u64,
        session: SessionRef,
        batch_id: &str,
        version: u64,
        result: Result<crate::api::CommandHandle, crate::CoreError>,
        command_token: u64,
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
                        state.conversation.remove_question(batch_id, version);
                    }
                    state
                        .conversation
                        .apply_auxiliary_receipt(command_token, &handle);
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
                    .update_conversation(generation, &session, |conv| {
                        conv.fail_auxiliary_command(command_token, &error);
                    });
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

/// Start one Host Agent-catalog read for a session-list page and let it reach
/// its first await before the page RPC is awaited, so the two Host round trips
/// overlap instead of running back to back.
async fn start_session_agents(
    shared: &Arc<Shared>,
    host_id: &str,
) -> tokio::task::JoinHandle<crate::api::CoreResult<Vec<crate::api::SourceInstance>>> {
    let backend = Arc::clone(&shared.backend);
    let host = host_id.to_owned();
    let task = tokio::spawn(async move { backend.load_session_agents(&host).await });
    tokio::task::yield_now().await;
    task
}

/// Apply a completed Agent-catalog read to the page it was started for.
///
/// The store fences the update to that exact page token, so a superseded load,
/// filter change or Host switch ignores the late reply. A failed or aborted
/// read (or an empty answer) keeps the previously projected catalog.
async fn reconcile_session_agents(
    shared: &Arc<Shared>,
    scope: &ScopeToken,
    host_id: &str,
    page_token: OpToken,
    append: bool,
    catalog: tokio::task::JoinHandle<crate::api::CoreResult<Vec<crate::api::SourceInstance>>>,
) {
    let Ok(Ok(raw)) = catalog.await else {
        return;
    };
    let agents = crate::app_state::stores::session_list::agent_summaries(&raw);
    if agents.is_empty() {
        return;
    }
    shared.commit(scope, |state| {
        state
            .session_list
            .apply_agents_after_page(host_id, page_token, append, &agents);
    });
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
    // The Agent catalog starts with the page RPC so both round trips overlap,
    // but the page commits as soon as it returns: rows never wait on the
    // unrelated catalog read. The catalog then reconciles under the load fence.
    let catalog = start_session_agents(shared, host_id).await;
    let page = shared.backend.load_session_page(&request).await;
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
                state
                    .session_list
                    .apply_page(page_token, host_id, &list, &seen_marks, &[], false);
                if state
                    .session_list
                    .page_is_current(host_id, page_token, false)
                {
                    // Any authoritative page observation resolves the accepted
                    // running hold for the sessions it carries, whether the
                    // Host reports the turn still running or already finished.
                    // Otherwise a fast turn (or a cold-start page that never
                    // saw `running == true`) would latch the row `Running`
                    // forever and every later refresh would re-pin it.
                    for summary in &list.sessions {
                        state.outbox.clear_accepted_host_sync(&SessionRef::new(
                            host_id,
                            &summary.session_id,
                        ));
                    }
                }
            });
            reconcile_session_agents(shared, &scope, host_id, page_token, false, catalog).await;
            Ok(())
        }
        Err(error) => {
            // A failed page still reports the freshly projected Agent catalog
            // (for example to distinguish "no enabled Agents" from a transport
            // failure), so settle the read that was started with it. A failed
            // catalog read keeps the previously projected summaries.
            let agents_result = catalog
                .await
                .ok()
                .and_then(|result| result.ok())
                .map(|raw| crate::app_state::stores::session_list::agent_summaries(&raw));
            let agents = agents_result.as_deref().unwrap_or(&[]);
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

/// Convert one Host search entry into a completion row.
fn completion_item(entry: &RemoteDirEntry) -> AppCompletionItem {
    AppCompletionItem {
        id: entry.full_path.clone(),
        title: entry.name.clone(),
        subtitle: if entry.relative_path.is_empty() {
            entry.full_path.clone()
        } else {
            entry.relative_path.clone()
        },
        trigger_name: String::new(),
        kind: match entry.kind {
            crate::api::RemoteEntryKind::Directory => AppCompletionItemKind::RemoteDirectory,
            crate::api::RemoteEntryKind::File | crate::api::RemoteEntryKind::Image => {
                AppCompletionItemKind::RemoteFile
            }
        },
        instant: false,
        path: Some(entry.full_path.clone()),
    }
}

/// Drop persisted upload metadata whose staging file the OS reclaimed.
///
/// A staging path that no longer exists is silently dropped: the shell never
/// deletes an active draft, but the OS may reclaim a file after a crash, and a
/// chip referencing missing bytes must not survive the reload.
fn reconcile_staged_uploads(document: DraftDocument) -> DraftDocument {
    let local_uploads = document
        .local_uploads
        .into_iter()
        .filter(|upload| std::path::Path::new(&upload.staging_path).is_file())
        .map(|upload| crate::app_state::snapshot::AppDraftLocalUpload {
            upload_state: AppDraftUploadState::Staged,
            error: None,
            ..upload
        })
        .collect();
    DraftDocument {
        local_uploads,
        ..document
    }
}

/// Remove the temporary staging files of an accepted send.
///
/// Best effort: the shell owns the staging directory, and a file it already
/// deleted (or the OS reclaimed) is not an error for the accepted submission.
pub(super) fn delete_staged_uploads(uploads: &[crate::app_state::snapshot::AppDraftLocalUpload]) {
    for upload in uploads {
        if !upload.staging_path.trim().is_empty() {
            let _ = std::fs::remove_file(&upload.staging_path);
        }
        if let Some(thumbnail) = &upload.thumbnail_path {
            let _ = std::fs::remove_file(thumbnail);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::snapshot::{
        AppDraftLocalUploadKind, AppDraftRemoteRef, AppRemoteBrowserEntry, AppRemoteEntryKind,
    };

    fn upload(
        staging_path: &str,
        thumbnail: Option<&str>,
    ) -> crate::app_state::snapshot::AppDraftLocalUpload {
        crate::app_state::snapshot::AppDraftLocalUpload {
            id: "u1".to_owned(),
            name: "a.log".to_owned(),
            media_type: "text/plain".to_owned(),
            size_bytes: 4,
            kind: AppDraftLocalUploadKind::File,
            staging_path: staging_path.to_owned(),
            thumbnail_path: thumbnail.map(str::to_owned),
            upload_state: AppDraftUploadState::Uploaded,
            error: Some("stale".to_owned()),
        }
    }

    #[test]
    fn reconciliation_drops_missing_staging_files_and_resets_the_rest() {
        let directory = tempfile::tempdir().expect("temp dir");
        let present = directory.path().join("present.log");
        std::fs::write(&present, b"data").expect("write");
        let document = DraftDocument {
            text: "hello".to_owned(),
            remote_refs: vec![AppDraftRemoteRef {
                id: "r1".to_owned(),
                host_name: "Host".to_owned(),
                display_path: "README.md".to_owned(),
                full_path: "/work/README.md".to_owned(),
                kind: AppRemoteEntryKind::File,
            }],
            local_uploads: vec![
                upload(&present.to_string_lossy(), None),
                upload("/definitely/missing/staging/file", None),
            ],
        };
        let reconciled = reconcile_staged_uploads(document);
        assert_eq!(reconciled.text, "hello");
        assert_eq!(reconciled.remote_refs.len(), 1);
        assert_eq!(reconciled.local_uploads.len(), 1);
        assert_eq!(
            reconciled.local_uploads[0].upload_state,
            AppDraftUploadState::Staged
        );
        assert!(reconciled.local_uploads[0].error.is_none());
    }

    #[test]
    fn accepted_send_cleanup_removes_staging_and_thumbnail_files() {
        let directory = tempfile::tempdir().expect("temp dir");
        let staging = directory.path().join("staging.log");
        let thumbnail = directory.path().join("thumb.png");
        std::fs::write(&staging, b"data").expect("write");
        std::fs::write(&thumbnail, b"thumb").expect("write");
        let cleared = vec![upload(
            &staging.to_string_lossy(),
            Some(&thumbnail.to_string_lossy()),
        )];
        delete_staged_uploads(&cleared);
        assert!(!staging.exists());
        assert!(!thumbnail.exists());
        // Missing paths are a best-effort no-op.
        delete_staged_uploads(&cleared);
    }

    #[test]
    fn host_search_entries_project_completion_rows() {
        let file = crate::api::RemoteDirEntry {
            name: "README.md".to_owned(),
            full_path: "/work/README.md".to_owned(),
            relative_path: "README.md".to_owned(),
            kind: crate::api::RemoteEntryKind::File,
            is_hidden: false,
            size_bytes: 12,
        };
        let item = completion_item(&file);
        assert_eq!(item.id, "/work/README.md");
        assert_eq!(item.title, "README.md");
        assert_eq!(item.subtitle, "README.md");
        assert_eq!(item.kind, AppCompletionItemKind::RemoteFile);
        assert_eq!(item.path.as_deref(), Some("/work/README.md"));
        assert!(!item.instant);

        let directory = crate::api::RemoteDirEntry {
            kind: crate::api::RemoteEntryKind::Directory,
            relative_path: String::new(),
            full_path: "/work/src".to_owned(),
            name: "src".to_owned(),
            is_hidden: false,
            size_bytes: 0,
        };
        let item = completion_item(&directory);
        assert_eq!(item.kind, AppCompletionItemKind::RemoteDirectory);
        assert_eq!(item.subtitle, "/work/src");

        let browser_entry = AppRemoteBrowserEntry {
            name: "src".to_owned(),
            full_path: "/work/src".to_owned(),
            relative_path: "src".to_owned(),
            kind: AppRemoteEntryKind::Directory,
            is_hidden: false,
            size_bytes: 0,
        };
        assert_eq!(browser_entry.kind, AppRemoteEntryKind::Directory);
    }
}
