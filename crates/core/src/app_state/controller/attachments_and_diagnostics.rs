//! Attachment transfers, retained operation recovery and diagnostics intents.

use super::*;

/// Upper bound on history pages read to re-seal one expired attachment handle.
///
/// The latest page alone misses attachments on older loaded pages, or ones
/// pushed off the newest page by later traffic. The refresh walks newest to
/// oldest by continuation and stops as soon as the page holding the target
/// stable `cache_key` is read, so the common case still costs one read and a
/// miss costs at most this many bounded pages (each itself bounded by Core's
/// history page budget). It never re-reads all history without a bound.
const MAX_EXPIRED_ATTACHMENT_REFRESH_PAGES: usize = 8;

/// Whether a failed download may be retried once with a re-sealed handle.
///
/// A Hub-expired sealed handle is preserved by the Host/Source error paths as
/// `ErrorCode::Expired`; Core's own relay-transfer expiry and Access errors
/// surface as `CoreError::Api { code: Expired }`. Every boundary carrying the
/// preserved code is accepted, not only `Api`.
///
/// An N-1 Hub (before #252) reported the same expired handle as a generic
/// invalid-handle `not_found` error code. One bounded re-seal attempt is safe
/// against that skew: the replacement handle comes from the same authorized
/// history read, and the retry still passes the Host's open-authorization
/// checks, so a genuinely invalid or deleted handle simply fails again. Only
/// preserved wire `not_found` codes qualify; Core's local `NotFound` (for
/// example a relay object 404) is not a stale-handle signal and is not retried.
fn expired_attachment_handle_error(error: &CoreError) -> bool {
    use whalerein_proto::ErrorCode as WireCode;
    matches!(
        error,
        CoreError::Host {
            code: Some(WireCode::Expired),
            ..
        } | CoreError::Source {
            code: Some(WireCode::Expired),
            ..
        } | CoreError::Api {
            code: Some(WireCode::Expired),
            ..
        } | CoreError::Host {
            code: Some(WireCode::NotFound),
            ..
        } | CoreError::Source {
            code: Some(WireCode::NotFound),
            ..
        } | CoreError::Api {
            code: Some(WireCode::NotFound),
            ..
        }
    )
}

impl AppController {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn begin_attachment_download(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
        destination: String,
        file_name: Option<String>,
        overwrite: bool,
        media_type: &str,
        name: &str,
    ) -> AppResult<()> {
        self.begin_attachment_download_inner(
            session,
            attachment_ref,
            destination,
            file_name,
            overwrite,
            media_type,
            name,
            None,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn begin_attachment_download_with_gate(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
        destination: String,
        file_name: Option<String>,
        overwrite: bool,
        media_type: &str,
        name: &str,
        gate: &(dyn Fn() + Send + Sync),
    ) -> AppResult<()> {
        self.begin_attachment_download_inner(
            session,
            attachment_ref,
            destination,
            file_name,
            overwrite,
            media_type,
            name,
            Some(gate),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_attachment_download_inner(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
        destination: String,
        file_name: Option<String>,
        overwrite: bool,
        media_type: &str,
        name: &str,
        gate: Option<&(dyn Fn() + Send + Sync)>,
    ) -> AppResult<()> {
        let host_present = {
            let state = self.shared.state.lock().expect("app state");
            state.shell.has_host(&session.host_id)
        };
        if !host_present {
            return Err(AppError::new(ErrorCode::NotFound));
        }
        let key = (session.clone(), attachment_ref.to_owned());
        // Register the cancellation slot before touching state. Identity reset
        // drains this map; holding the slot from the start means a reset that
        // lands in the state/registration gap still cancels this transfer.
        let scope_token = self.shared.identity_child_token();
        let cancellation = Cancellation::new();
        let inserted = {
            let mut downloads = self.shared.downloads.lock().expect("download lock");
            if downloads
                .get(&key)
                .is_some_and(|current| !current.is_cancelled())
            {
                false
            } else {
                downloads.insert(key.clone(), cancellation.clone());
                true
            }
        };
        if !inserted {
            return Ok(());
        }
        let ((token, generation), snapshots) = self.shared.mutate(|state| {
            let token = state.identity_scope();
            let generation =
                state
                    .attachments
                    .begin_download(session, attachment_ref, name, media_type);
            (token, generation)
        });
        self.shared.publish(snapshots, Vec::new());
        let Some(generation) = generation else {
            self.remove_download_entry(&key, &cancellation);
            return Ok(());
        };
        if let Some(gate) = gate {
            gate();
        }
        if scope_token.is_cancelled() || cancellation.is_cancelled() {
            self.remove_download_entry(&key, &cancellation);
            cancellation.cancel();
            self.shared.update(|state| {
                state
                    .attachments
                    .cancel_generation(session, attachment_ref, generation);
            });
            self.shared.attachment_changed.notify_waiters();
            return Ok(());
        }
        let request = AttachmentRequest {
            key: session.key(),
            reference: attachment_ref.to_owned(),
            destination,
            file_name,
            overwrite,
        };
        let shared = Arc::clone(&self.shared);
        let result_token = token;
        let forward_token = result_token.clone();
        let session = session.clone();
        let attachment_ref = attachment_ref.to_owned();
        tokio::spawn(async move {
            let (sender, mut receiver) = mpsc::unbounded_channel::<DownloadProgress>();
            let forward_shared = Arc::clone(&shared);
            let forward_session = session.clone();
            let forward_ref = attachment_ref.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(progress) = receiver.recv().await {
                    forward_shared.apply_attachment_progress(
                        &forward_token,
                        &forward_session,
                        &forward_ref,
                        generation,
                        progress,
                    );
                }
            });
            let scope_cancellation = cancellation.clone();
            let scope_watcher = tokio::spawn(async move {
                scope_token.cancelled().await;
                scope_cancellation.cancel();
            });
            let finish_cancellation = cancellation.clone();
            let result = shared
                .backend
                .download_attachment(request, sender, cancellation)
                .await;
            scope_watcher.abort();
            forwarder.await.ok();
            shared.finish_download(
                &result_token,
                &session,
                &attachment_ref,
                generation,
                &finish_cancellation,
                result,
            );
        });
        Ok(())
    }

    fn remove_download_entry(&self, key: &(SessionRef, String), cancellation: &Cancellation) {
        let mut downloads = self.shared.downloads.lock().expect("download lock");
        if downloads
            .get(key)
            .is_some_and(|current| current.same(cancellation))
        {
            downloads.remove(key);
        }
    }

    /// Wait until one transfer is terminal or the caller's budget expires.
    pub(super) async fn attachment_transfer(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
        timeout_ms: u64,
    ) -> AppResult<()> {
        const MAX_WAIT_MS: u64 = 30_000;
        if attachment_ref.is_empty() || timeout_ms > MAX_WAIT_MS {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let transfer_state = {
            let state = self.shared.state.lock().expect("app state");
            state
                .attachments
                .get(session, attachment_ref)
                .map(|transfer| transfer.state)
        };
        let Some(mut current) = transfer_state else {
            return Err(AppError::new(ErrorCode::NotFound));
        };
        if !matches!(
            current,
            crate::app_state::snapshot::TransferState::Queued
                | crate::app_state::snapshot::TransferState::Running
        ) {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let notified = self.shared.attachment_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            current = {
                let state = self.shared.state.lock().expect("app state");
                match state.attachments.get(session, attachment_ref) {
                    Some(transfer) => transfer.state,
                    None => return Err(AppError::new(ErrorCode::NotFound)),
                }
            };
            if !matches!(
                current,
                crate::app_state::snapshot::TransferState::Queued
                    | crate::app_state::snapshot::TransferState::Running
            ) {
                return Ok(());
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(());
            }
        }
    }

    pub(super) async fn describe_attachment(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
    ) -> AppResult<()> {
        if attachment_ref.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let known = {
            let state = self.shared.state.lock().expect("app state");
            state
                .attachments
                .descriptor(session, attachment_ref)
                .is_some()
        };
        if known {
            return Ok(());
        }
        let token = self.shared.identity_scope();
        match self
            .shared
            .backend
            .describe_attachment(&session.key(), attachment_ref)
            .await
        {
            Ok(descriptor) => {
                let view = AppAttachmentDescriptor {
                    session: session.clone(),
                    attachment_ref: attachment_ref.to_owned(),
                    name: descriptor.name,
                    media_type: descriptor.media_type,
                    size: descriptor.size,
                    available: descriptor.available,
                };
                self.shared.commit(&token, |state| {
                    state.attachments.remember_descriptor(view);
                });
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    pub(super) async fn load_retained_operations(&self) -> AppResult<()> {
        let token = self.shared.identity_scope();
        match self.shared.backend.load_retained_operations().await {
            Ok(operations) => {
                self.shared.commit(&token, |state| {
                    state.shell.apply_retained_operations(operations);
                });
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    pub(super) async fn recover_pending_command(&self, operation_id: &str) -> AppResult<()> {
        if operation_id.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let token = self.shared.identity_scope();
        match self
            .shared
            .backend
            .recover_pending_command(operation_id)
            .await
        {
            Ok(operation) => {
                self.shared.commit(&token, |state| {
                    state.shell.apply_recovered_operation(operation);
                });
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    pub(super) fn cancel_attachment(&self, session: &SessionRef, attachment_ref: &str) {
        // Cached downloads are registered in `downloads` under their stable
        // cache key, while legacy caller-staged downloads use `attachment_ref`.
        // Resolve the canonical key first so cancelling by occurrence reference
        // aborts the in-flight task in both paths.
        let canonical_key = {
            let state = self.shared.state.lock().expect("app state");
            state.attachments.canonical_key(session, attachment_ref)
        };
        let cancellations: Vec<Cancellation> = {
            let downloads = self.shared.downloads.lock().expect("download lock");
            let mut found = Vec::new();
            if let Some(key) = canonical_key.as_ref() {
                if let Some(cancellation) = downloads.get(&(session.clone(), key.clone())) {
                    found.push(cancellation.clone());
                }
            }
            if canonical_key.as_deref() != Some(attachment_ref) {
                if let Some(cancellation) =
                    downloads.get(&(session.clone(), attachment_ref.to_owned()))
                {
                    found.push(cancellation.clone());
                }
            }
            found
        };
        for cancellation in cancellations {
            cancellation.cancel();
        }
        self.shared.update(|state| {
            state.attachments.cancel(session, attachment_ref);
        });
        self.shared.attachment_changed.notify_waiters();
    }

    pub(super) async fn load_diagnostics(&self) -> AppResult<()> {
        let token = self
            .shared
            .mutate_mut(|state| state.diagnostics.begin_read());
        match self.shared.backend.load_diagnostics().await {
            Ok(capture) => {
                self.shared
                    .update(|state| state.diagnostics.apply_read(token, &capture));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.diagnostics.fail_read(token, error.clone()));
                Err(error)
            }
        }
    }

    pub(super) async fn refresh_diagnostics(&self) -> AppResult<()> {
        let token = self
            .shared
            .mutate_mut(|state| state.diagnostics.begin_refresh());
        match self.shared.backend.refresh_diagnostics().await {
            Ok(capture) => {
                self.shared
                    .update(|state| state.diagnostics.apply_read(token, &capture));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.diagnostics.fail_read(token, error.clone()));
                Err(error)
            }
        }
    }

    pub(super) async fn load_cached_message_count(&self, session: &SessionRef) -> AppResult<()> {
        let token = self.shared.identity_scope();
        let count = self
            .shared
            .backend
            .load_cached_message_count(&session.key())
            .await
            .map_err(AppError::from)?;
        self.shared.commit(&token, |state| {
            state.shell.apply_cached_message(AppCachedMessageEvidence {
                session: session.clone(),
                count,
            })
        });
        Ok(())
    }

    pub(super) async fn clear_diagnostics(&self) -> AppResult<()> {
        self.shared
            .backend
            .clear_diagnostics()
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| state.diagnostics.clear());
        Ok(())
    }

    pub(super) async fn export_diagnostics(&self, path: &str) -> AppResult<()> {
        match self.shared.backend.export_diagnostics(path).await {
            Ok(manifest) => {
                self.shared
                    .update(|state| state.diagnostics.apply_export(&manifest));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.diagnostics.fail_export(error.clone()));
                Err(error)
            }
        }
    }
}

/// One queued attachment download the scheduler is about to start.
pub(super) struct CachedDownloadDispatch {
    pub(super) session: SessionRef,
    pub(super) key: String,
    pub(super) reference: String,
    pub(super) generation: u64,
    pub(super) media_type: String,
}

impl AppController {
    /// Ask Core to keep one attachment in its own recoverable cache.
    ///
    /// Core owns the whole policy: the tier budget decides whether an automatic
    /// prefetch starts, an explicit request bypasses that budget, and a cached
    /// copy short-circuits everything. The call is idempotent, so a redrawn cell
    /// or a refreshed history page that re-sends the same content key only
    /// refreshes the occurrence reference.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ensure_attachment_cached(
        &self,
        session: &SessionRef,
        cache_key: &str,
        attachment_ref: &str,
        media_type: &str,
        name: &str,
        size: u64,
        network_tier: crate::app_state::action::NetworkTier,
        manual: bool,
    ) -> AppResult<()> {
        if attachment_ref.is_empty() || media_type.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let key =
            crate::app_state::stores::attachments::stable_attachment_key(cache_key, attachment_ref);
        let host_present = {
            let state = self.shared.state.lock().expect("app state");
            state.shell.has_host(&session.host_id)
        };
        if !host_present {
            return Err(AppError::new(ErrorCode::NotFound));
        }
        // A verified copy Core already holds is the happy path: nothing to
        // fetch, only the LRU stamp moves. A row whose file the system
        // reclaimed is dropped here so the occurrence behaves as not cached.
        let cached = self
            .shared
            .mutate_mut(|state| state.attachments.cached_copy(session, &key).cloned());
        if let Some(copy) = cached {
            if std::path::Path::new(&copy.local_path).is_file() {
                // A hit still refreshes the occurrence handle: if the file is
                // reclaimed later, the retry needs the newest authority.
                self.shared.mutate_mut(|state| {
                    state
                        .attachments
                        .remember_ref(session, &key, attachment_ref);
                });
                let _ = self
                    .shared
                    .backend
                    .touch_cached_attachment(&session.key(), &key);
                return Ok(());
            }
            self.shared
                .mutate_mut(|state| state.attachments.forget_cached(session, &key));
            let _ = self
                .shared
                .backend
                .forget_cached_attachment(&session.key(), &key);
        }
        if self.shared.backend.attachment_cache_dir().is_none() {
            // Memory-only environment (CLI, single-shot consumers): there is no
            // durable destination to own, so automatic caching stays off. The
            // refusal is reported instead of returning success: a shell that
            // cannot distinguish "started" from "did nothing" would otherwise
            // render a loading placeholder that never resolves, and the
            // documented fallback for this client class is a retry capsule.
            return Err(AppError::new(ErrorCode::Unsupported));
        }
        if !manual && !network_tier.allows_automatic_download(size) {
            self.shared.mutate_mut(|state| {
                state.attachments.mark_needs_manual_download(
                    session,
                    &key,
                    attachment_ref,
                    name,
                    media_type,
                );
            });
            return Ok(());
        }
        let generation = self.shared.mutate_mut(|state| {
            state.attachments.begin_cached_download(
                session,
                &key,
                attachment_ref,
                name,
                media_type,
                if manual {
                    crate::app_state::snapshot::TransferOrigin::Manual
                } else {
                    crate::app_state::snapshot::TransferOrigin::Auto
                },
            )
        });
        if generation.is_some() {
            self.shared
                .mutate_mut(|state| state.attachments.enqueue(session, &key));
        }
        self.pump_attachment_queue();
        Ok(())
    }

    /// Drop a queued automatic prefetch that scrolled out of the viewport.
    pub(super) fn cancel_queued_auto_attachment(
        &self,
        session: &SessionRef,
        cache_key: &str,
    ) -> AppResult<()> {
        if cache_key.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        self.shared
            .mutate_mut(|state| state.attachments.cancel_queued_auto(session, cache_key));
        Ok(())
    }
}

impl AppController {
    /// Dispatch queued downloads while a concurrency slot is free.
    ///
    /// The store hands out the newest queued key first (LIFO), so a long scroll
    /// leaves the reader's current viewport at the head of the queue instead of
    /// downloading everything that flashed past.
    fn pump_attachment_queue(&self) {
        loop {
            let dispatches: Vec<CachedDownloadDispatch> = self.shared.mutate_mut(|state| {
                let mut out = Vec::new();
                while let Some((session, key)) = state.attachments.next_dispatch() {
                    let Some(transfer) = state.attachments.get(&session, &key).cloned() else {
                        state.attachments.release_slot();
                        continue;
                    };
                    // Read the freshest handle at dispatch time, never the one
                    // captured when the task was queued.
                    let Some(reference) = state
                        .attachments
                        .latest_ref(&session, &key)
                        .map(str::to_owned)
                    else {
                        state.attachments.release_slot();
                        continue;
                    };
                    out.push(CachedDownloadDispatch {
                        session,
                        key,
                        reference,
                        generation: transfer.generation,
                        media_type: transfer.media_type,
                    });
                }
                out
            });
            if dispatches.is_empty() {
                break;
            }
            for dispatch in dispatches {
                self.spawn_cached_download(dispatch);
            }
        }
    }

    /// Align the in-memory verified copy index with the persistent one.
    ///
    /// The cache enforces its byte budget by deleting the least-recently-used
    /// files; after a commit the projection re-reads the index so an evicted
    /// copy is forgotten (and its block local path cleared) instead of pointing
    /// at a deleted file until the next appearance.
    fn sync_cached_attachment_index(&self) {
        let Ok(records) = self.shared.backend.cached_attachments() else {
            return;
        };
        let live: std::collections::HashSet<(SessionRef, String)> = records
            .into_iter()
            .map(|record| {
                (
                    SessionRef::new(
                        record.session.host_id.clone(),
                        record.session.session_id.clone(),
                    ),
                    record.cache_key,
                )
            })
            .collect();
        self.shared.mutate_mut(|state| {
            if state.attachments.retain_cached(&live) {
                state.reconcile_attachment_hydration();
            }
        });
    }

    fn spawn_cached_download(&self, dispatch: CachedDownloadDispatch) {
        let Some(cache_dir) = self.shared.backend.attachment_cache_dir() else {
            self.shared.mutate_mut(|state| {
                state.attachments.release_slot();
                state.attachments.cancel(&dispatch.session, &dispatch.key);
            });
            return;
        };
        // The attachment cache lives in OS-purgeable Caches and may also be
        // swept on sign-out before a subsequent sign-in on the same controller.
        // Self-heal the directory before handing it to `download_attachment`.
        let _ = std::fs::create_dir_all(&cache_dir);
        let file_name = crate::api::attachment_cache_file_name(
            &dispatch.key,
            crate::attachments::attachment_extension(&dispatch.media_type),
        );
        let download_key = (dispatch.session.clone(), dispatch.key.clone());
        let scope_token = self.shared.identity_child_token();
        let cancellation = Cancellation::new();
        {
            let mut downloads = self.shared.downloads.lock().expect("download lock");
            if downloads
                .get(&download_key)
                .is_some_and(|current| !current.is_cancelled())
            {
                // One task per stable key: a second request is a duplicate.
                drop(downloads);
                self.shared.mutate_mut(|state| {
                    state.attachments.release_slot();
                    state.attachments.cancel(&dispatch.session, &dispatch.key);
                });
                return;
            }
            downloads.insert(download_key.clone(), cancellation.clone());
        }
        let token = self.shared.identity_scope();
        let request = AttachmentRequest {
            key: dispatch.session.key(),
            reference: dispatch.reference,
            destination: cache_dir.to_string_lossy().into_owned(),
            file_name: Some(file_name),
            overwrite: true,
        };
        let session = dispatch.session;
        let cache_key = dispatch.key;
        let media_type = dispatch.media_type;
        let generation = dispatch.generation;
        let controller = self.clone();
        tokio::spawn(async move {
            let (sender, mut receiver) = mpsc::unbounded_channel::<DownloadProgress>();
            let forward_shared = Arc::clone(&controller.shared);
            let forward_session = session.clone();
            let forward_key = cache_key.clone();
            let forward_token = token.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(progress) = receiver.recv().await {
                    forward_shared.apply_attachment_progress(
                        &forward_token,
                        &forward_session,
                        &forward_key,
                        generation,
                        progress,
                    );
                }
            });
            let scope_cancellation = cancellation.clone();
            let scope_watcher = tokio::spawn(async move {
                scope_token.cancelled().await;
                scope_cancellation.cancel();
            });
            let finish_cancellation = cancellation.clone();
            let mut request = request;
            let mut result = controller
                .shared
                .backend
                .download_attachment(request.clone(), sender.clone(), cancellation.clone())
                .await;
            let expired_handle = matches!(
                &result,
                Err(error) if expired_attachment_handle_error(error)
            );
            if !cancellation.is_cancelled() && expired_handle {
                if let Some(fresh_ref) = controller
                    .refresh_expired_attachment_ref(
                        &token,
                        &session,
                        &cache_key,
                        &request.reference,
                        &cancellation,
                    )
                    .await
                {
                    request.reference = fresh_ref;
                    result = controller
                        .shared
                        .backend
                        .download_attachment(request, sender.clone(), cancellation)
                        .await;
                }
            }
            drop(sender);
            scope_watcher.abort();
            forwarder.await.ok();
            controller.finish_cached_download(
                &token,
                &session,
                &cache_key,
                generation,
                &media_type,
                &finish_cancellation,
                result,
            );
            controller.pump_attachment_queue();
        });
    }

    /// Re-seal attachment handles after a 30-minute sealed handle has expired,
    /// locate the fresh handle for `cache_key`, update every freshly sealed ref
    /// on the pages read, and return the new handle if it changed.
    ///
    /// The walk starts at the latest bounded history page and follows each
    /// returned continuation toward older history for at most
    /// [`MAX_EXPIRED_ATTACHMENT_REFRESH_PAGES`] pages. It stops as soon as the
    /// page carrying the target stable key is read, or when the page is
    /// complete / has no continuation, a continuation repeats, `load_history`
    /// fails, or the download is cancelled. Once the target is found, older
    /// pages are not fetched. Refs collected from every page already read are
    /// committed even when the target is not found, so co-located occurrences
    /// still receive their fresh handles.
    ///
    /// Legacy rows with an empty Host `cache_key` have no local stable content
    /// identity: the store keys them by the occurrence ref itself, whereas a
    /// refreshed occurrence arrives keyed by its new ref, so the rotated handle
    /// cannot be correlated. Such rows stay report-only: only the latest page
    /// is read so co-located refs still refresh, the walk does not scan older
    /// pages, and the original error stays surfaced for the shell's retry
    /// capsule (the wire/durable re-seal follow-up owns full legacy recovery).
    async fn refresh_expired_attachment_ref(
        &self,
        token: &ScopeToken,
        session: &SessionRef,
        cache_key: &str,
        expired_ref: &str,
        cancellation: &Cancellation,
    ) -> Option<String> {
        // A legacy occurrence is addressed by its expired ref; a rotated ref
        // can never match that synthetic key.
        let legacy_identity = cache_key == expired_ref;
        let mut fresh = std::collections::HashMap::<String, String>::new();
        let mut seen_continuations = std::collections::HashSet::<String>::new();
        let mut continuation: Option<String> = None;
        for _ in 0..MAX_EXPIRED_ATTACHMENT_REFRESH_PAGES {
            if cancellation.is_cancelled() {
                break;
            }
            let Ok(page) = self
                .shared
                .backend
                .load_history(&session.key(), continuation.take())
                .await
            else {
                break;
            };
            for message in &page.messages {
                for block in &message.blocks {
                    match block.content.as_ref() {
                        Some(crate::conversation::content_block::Content::Attachment(
                            attachment,
                        )) => {
                            if !attachment.attachment_ref.is_empty() {
                                let key =
                                    crate::app_state::stores::attachments::stable_attachment_key(
                                        &attachment.cache_key,
                                        &attachment.attachment_ref,
                                    );
                                fresh.insert(key, attachment.attachment_ref.clone());
                            }
                        }
                        Some(crate::conversation::content_block::Content::ToolActivity(tool)) => {
                            for part in &tool.result {
                                if let crate::conversation::ToolResultPart::Attachment(attachment) =
                                    part
                                {
                                    if !attachment.attachment_ref.is_empty() {
                                        let key = crate::app_state::stores::attachments::stable_attachment_key(
                                            &attachment.cache_key,
                                            &attachment.attachment_ref,
                                        );
                                        fresh.insert(key, attachment.attachment_ref.clone());
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            // Without a stable content key the refreshed occurrence is keyed by
            // its new ref, which never equals the expired ref we hold: stop
            // after the latest page and keep the row report-only.
            if legacy_identity {
                break;
            }
            // The target page is read: older pages cannot improve on it.
            if fresh.contains_key(cache_key) {
                break;
            }
            if page.complete {
                break;
            }
            let Some(next) = page.continuation else {
                break;
            };
            let next = next.to_string();
            if !seen_continuations.insert(next.clone()) {
                break;
            }
            continuation = Some(next);
        }
        let refreshed = fresh
            .get(cache_key)
            .filter(|candidate| candidate.as_str() != expired_ref)
            .cloned();
        if !fresh.is_empty() {
            let session_clone = session.clone();
            self.shared.commit(token, |state| {
                for (key, reference) in &fresh {
                    state
                        .attachments
                        .remember_ref(&session_clone, key, reference);
                }
                if state.conversation.session() == Some(&session_clone) {
                    state.conversation.update_attachment_refs(&fresh);
                }
            });
        }
        refreshed
    }

    /// Settle one scheduled cache download and persist its verified copy.
    #[allow(clippy::too_many_arguments)]
    fn finish_cached_download(
        &self,
        token: &ScopeToken,
        session: &SessionRef,
        cache_key: &str,
        generation: u64,
        media_type: &str,
        cancellation: &Cancellation,
        result: crate::api::CoreResult<DownloadOutcome>,
    ) {
        {
            let key = (session.clone(), cache_key.to_owned());
            let mut downloads = self.shared.downloads.lock().expect("download lock");
            match downloads.get(&key) {
                Some(current) if current.same(cancellation) => {
                    downloads.remove(&key);
                }
                _ => {
                    // This task no longer owns the tracked download: a retry for
                    // the same stable key replaced it, or the Host removal path
                    // dropped it. Its dispatch slot is still accounted to this
                    // task, so it must be released here exactly once; otherwise
                    // every cancel-and-retry permanently retires one slot until
                    // the concurrency budget is exhausted and no image can ever
                    // be downloaded again.
                    drop(downloads);
                    self.shared
                        .mutate_mut(|state| state.attachments.release_slot());
                    return;
                }
            }
        }
        let mut persist: Option<crate::app_state::backend::CachedAttachment> = None;
        // Keep the outer `Option` from `commit` distinct from the inner
        // `Option` returned by the closure: `None` means the identity scope was
        // rejected so the closure never ran, while `Some(_)` means the closure
        // ran and already released its single dispatch slot.
        let commit_outcome = self.shared.commit(token, |state| {
            state.attachments.release_slot();
            match result {
                Ok(outcome) => {
                    if !state
                        .attachments
                        .complete(session, cache_key, generation, &outcome)
                    {
                        return None;
                    }
                    // The verified outcome is authoritative for the media type;
                    // the requested type is the fallback when a backend omits it.
                    let verified_media_type = if outcome.media_type.is_empty() {
                        media_type
                    } else {
                        &outcome.media_type
                    };
                    let ext =
                        crate::attachments::attachment_extension(verified_media_type).to_owned();
                    state.attachments.remember_cached(
                        session,
                        cache_key,
                        crate::app_state::stores::attachments::CachedAttachmentCopy {
                            local_path: outcome.path.to_string_lossy().into_owned(),
                            media_type: outcome.media_type.clone(),
                            ext: ext.clone(),
                            bytes: outcome.bytes,
                            sha256: outcome.sha256.clone(),
                        },
                    );
                    persist = Some(crate::app_state::backend::CachedAttachment {
                        session: session.key(),
                        cache_key: cache_key.to_owned(),
                        media_type: verified_media_type.to_owned(),
                        ext,
                        bytes: outcome.bytes,
                        sha256: outcome.sha256.clone(),
                        local_path: outcome.path.to_string_lossy().into_owned(),
                        last_accessed_unix_ms: crate::util::now_unix_ms(),
                    });
                    state.attachments.get(session, cache_key).cloned()
                }
                Err(error) => {
                    let app_error = AppError::from(error);
                    if app_error.code == ErrorCode::Cancelled {
                        state
                            .attachments
                            .cancel_generation(session, cache_key, generation);
                    } else {
                        state
                            .attachments
                            .fail(session, cache_key, generation, app_error);
                    }
                    state.attachments.get(session, cache_key).cloned()
                }
            }
        });
        let state_after = match commit_outcome {
            Some(transfer) => transfer,
            None => {
                // A rejected identity scope skips the transition entirely;
                // release the dispatch slot once here so capacity cannot leak.
                self.shared
                    .mutate_mut(|state| state.attachments.release_slot());
                None
            }
        };
        if let Some(record) = persist {
            // Persistence is best effort: the bytes are verified and usable for
            // this session even if the metadata row cannot be written.
            let recorded = self
                .shared
                .backend
                .record_cached_attachment(&record)
                .is_ok();
            if recorded {
                // The commit may have evicted older rows and deleted their
                // files; drop those copies from the projection in the same turn
                // so no block keeps a stale local path.
                self.sync_cached_attachment_index();
            }
        }
        if let Some(transfer) = state_after {
            self.shared.attachment_changed.notify_waiters();
            self.shared.publish(
                Vec::new(),
                vec![LiveDelta::TransferProgress {
                    session: session.clone(),
                    attachment_ref: transfer.attachment_ref.clone(),
                    received: transfer.received,
                    total: transfer.total,
                    state: transfer.state,
                }],
            );
        }
    }
}

impl super::Shared {
    /// Seed freshly sent local uploads directly into Core's persistent
    /// attachment cache once the Host commits the user message with its
    /// stable `cache_key`, so the sender never re-downloads their own files.
    pub(super) fn seed_sent_uploads_into_attachment_cache(
        &self,
        session: &SessionRef,
        seeds: Vec<(
            crate::app_state::snapshot::AppDraftLocalUpload,
            String,
            String,
            String,
        )>,
    ) {
        let Some(cache_dir) = self.backend.attachment_cache_dir() else {
            return;
        };
        let mut remembered = Vec::new();
        let mut to_delete = Vec::new();
        for (upload, cache_key, reference, media_type) in seeds {
            let stable_key = crate::app_state::stores::attachments::stable_attachment_key(
                &cache_key, &reference,
            );
            if stable_key.is_empty() {
                to_delete.push(upload);
                continue;
            }
            let Ok(bytes) = std::fs::read(&upload.staging_path) else {
                continue;
            };
            let ext = crate::attachments::attachment_extension(&media_type);
            let file_name = crate::api::attachment_cache_file_name(&stable_key, ext);
            let dest = cache_dir.join(&file_name);
            if !dest.is_file() {
                let tmp = cache_dir.join(format!(".{file_name}.tmp.{}", std::process::id()));
                if std::fs::write(&tmp, &bytes).is_err() || std::fs::rename(&tmp, &dest).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    to_delete.push(upload);
                    continue;
                }
            }
            let sha256 = hex::encode(crate::util::sha256(&bytes));
            let local_path = dest.to_string_lossy().into_owned();
            let record = crate::app_state::backend::CachedAttachment {
                session: session.key(),
                cache_key: stable_key.clone(),
                ext: ext.to_owned(),
                media_type: media_type.clone(),
                bytes: bytes.len() as u64,
                sha256: sha256.clone(),
                local_path: local_path.clone(),
                last_accessed_unix_ms: crate::util::now_unix_ms(),
            };
            let _ = self.backend.record_cached_attachment(&record);
            to_delete.push(upload);
            remembered.push((
                stable_key,
                reference,
                local_path,
                ext.to_owned(),
                media_type,
                bytes.len() as u64,
                sha256,
            ));
        }
        super::conversation::delete_staged_uploads(&to_delete);
        if remembered.is_empty() {
            return;
        }
        // Recording each seed enforces the cache byte budget and may evict
        // older LRU rows/files — and, in one over-budget batch, even an earlier
        // seed. Read the authoritative persistent index back and remember only
        // keys that are still live; then retain the existing in-memory index
        // against it so no visible block keeps a hydrated path to a file the
        // seed just deleted (same invariant as `finish_cached_download`).
        let live: Option<std::collections::HashSet<(SessionRef, String)>> =
            self.backend.cached_attachments().ok().map(|records| {
                records
                    .into_iter()
                    .map(|record| {
                        (
                            SessionRef::new(
                                record.session.host_id.clone(),
                                record.session.session_id.clone(),
                            ),
                            record.cache_key,
                        )
                    })
                    .collect()
            });
        let (_, snapshots) = self.mutate(|state| {
            for (stable_key, reference, local_path, ext, media_type, bytes, sha256) in remembered {
                if live
                    .as_ref()
                    .is_some_and(|live| !live.contains(&(session.clone(), stable_key.clone())))
                {
                    continue;
                }
                state.attachments.remember_cached(
                    session,
                    &stable_key,
                    crate::app_state::stores::attachments::CachedAttachmentCopy {
                        local_path,
                        ext,
                        media_type,
                        bytes,
                        sha256,
                    },
                );
                if !reference.is_empty() {
                    state
                        .attachments
                        .remember_ref(session, &stable_key, &reference);
                }
            }
            if let Some(live) = live.as_ref() {
                if state.attachments.retain_cached(live) {
                    state.reconcile_attachment_hydration();
                }
            }
        });
        self.publish(snapshots, Vec::new());
    }
}
