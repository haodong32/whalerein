//! Attachment transfers, retained operation recovery and diagnostics intents.

use super::*;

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
        if let Some(cancellation) = self
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .get(&(session.clone(), attachment_ref.to_owned()))
            .cloned()
        {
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
