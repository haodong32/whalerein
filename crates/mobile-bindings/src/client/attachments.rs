use super::*;

#[uniffi::export]
impl MobileCore {
    /// Start a verified attachment download into an app-owned destination.
    ///
    /// The transfer runs on this object's runtime; progress and the terminal
    /// verified path are observed through `attachmentDownloadProgress` and
    /// `takeAttachmentResult`. Incomplete staging data is removed by Core on
    /// failure or cancellation, and an existing final file is preserved unless
    /// `overwrite` is true.
    pub fn begin_attachment_download(
        &self,
        request: AttachmentDownloadRequestView,
    ) -> Result<String, MobileError> {
        validate_id(&request.reference.session.host_id)?;
        validate_id(&request.reference.session.session_id)?;
        validate_id(&request.reference.attachment_ref)?;
        if request.destination.is_empty() || request.destination.len() > MAX_PATH_BYTES {
            return Err(MobileError::invalid_input());
        }
        if let Some(name) = request.file_name.as_deref() {
            if name.is_empty() || name.len() > 512 {
                return Err(MobileError::invalid_input());
            }
        }
        let reference = request
            .reference
            .to_core()
            .map_err(|()| MobileError::invalid_input())?;
        let mut download =
            DownloadRequest::new(reference, Path::new(&request.destination).to_path_buf());
        download.file_name = request.file_name;
        download.overwrite = request.overwrite;

        let id = format!(
            "attachment-{:08x}",
            self.attachment_transfers
                .next
                .fetch_add(1, Ordering::SeqCst)
        );
        let state = Arc::new(AttachmentTransferState::new(id.clone()));
        self.attachment_transfers.insert(Arc::clone(&state))?;

        let core = self.core.clone();
        let task_state = Arc::clone(&state);
        self.runtime.handle.spawn(async move {
            let progress_state = Arc::clone(&task_state);
            let cancellation = task_state.cancellation.clone();
            let outcome = core
                .download_attachment(download, &cancellation, move |progress| {
                    progress_state.set_progress(progress);
                })
                .await;
            let terminal = match outcome {
                Ok(download) => AttachmentTerminal {
                    state: "succeeded",
                    download: Some(AttachmentDownloadView::from(download)),
                    error: None,
                },
                Err(error) => {
                    let mapped = MobileError::from(error);
                    AttachmentTerminal {
                        state: if mapped.code() == crate::error::CODE_CANCELLED {
                            "cancelled"
                        } else {
                            "failed"
                        },
                        download: None,
                        error: Some(mapped),
                    }
                }
            };
            task_state.finish(terminal);
        });
        Ok(id)
    }

    /// Latest bounded progress for one app-started transfer, if it is known.
    pub fn attachment_download_progress(
        &self,
        download_id: String,
    ) -> Option<AttachmentProgressView> {
        self.attachment_transfers.get(&download_id).map(|state| {
            state
                .progress
                .lock()
                .map(|value| *value)
                .unwrap_or(AttachmentProgressView {
                    received: 0,
                    total: 0,
                })
        })
    }

    /// Wait up to `waitMs` for one transfer to reach a terminal state.
    ///
    /// A timeout returns the current `running` view rather than an error, so the
    /// caller can keep rendering progress and poll again. Terminal failures are
    /// returned as typed `failed`/`cancelled` views with stable codes.
    pub fn take_attachment_result(
        &self,
        download_id: String,
        wait_ms: u64,
    ) -> Result<AttachmentTransferView, MobileError> {
        if wait_ms > MAX_ATTACHMENT_WAIT_MS {
            return Err(MobileError::invalid_input());
        }
        let state = self
            .attachment_transfers
            .get(&download_id)
            .ok_or_else(MobileError::not_found)?;
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            if let Some(terminal) = state
                .terminal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                self.attachment_transfers.remove(&download_id);
                return Ok(state.view(Some(terminal)));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(state.view(None));
            }
            let guard = state
                .terminal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_some() {
                continue;
            }
            let _ = state
                .notify
                .wait_timeout(guard, deadline.saturating_duration_since(now));
        }
    }

    /// Request cancellation of one transfer. Returns false for an unknown id.
    ///
    /// Cancellation is cooperative: Core removes incomplete staging data and
    /// preserves existing finals; the terminal view becomes `cancelled`.
    pub fn cancel_attachment_download(&self, download_id: String) -> bool {
        match self.attachment_transfers.get(&download_id) {
            Some(state) => {
                state.cancellation.cancel();
                true
            }
            None => false,
        }
    }
}
