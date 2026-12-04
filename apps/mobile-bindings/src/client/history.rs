use super::*;

#[uniffi::export]
impl MobileCore {
    /// Read one bounded latest-first page of committed history.
    ///
    /// `cache == true` serves the encrypted local cache without a network call;
    /// otherwise the page comes from the Host. `continuation` is the opaque
    /// token from a previous page and is only valid for the original
    /// Host/session scope and projection. A stale, expired or foreign token is
    /// `stale_history` and never yields content from another traversal.
    pub fn history_page(
        &self,
        host_id: String,
        session_id: String,
        cache: bool,
        continuation: Option<String>,
        max_messages: u32,
        max_bytes: u32,
    ) -> Result<HistoryPageView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let session = SessionKey {
            host_id,
            session_id,
        };
        let mut request = HistoryPageRequest::new(session);
        if cache {
            request = request.cache();
        }
        if let Some(continuation) = continuation {
            if continuation.is_empty() || continuation.len() > 8192 {
                return Err(MobileError::stale_history());
            }
            let continuation = continuation
                .parse::<HistoryContinuation>()
                .map_err(|_| MobileError::stale_history())?;
            request = request.continuation(continuation);
        }
        request.max_messages = max_messages;
        request.max_bytes = max_bytes;
        self.run(QUERY_TIMEOUT, self.core.history_page(&request))
            .map(|page| HistoryPageView::from(&page))
    }

    /// Read one exact scoped committed message from Core history.
    ///
    /// The reference is reconstructed from the typed fields, including the
    /// opaque `source_locator`; a malformed or foreign reference is a typed
    /// error and never falls back to a different message.
    pub fn read_history_message(
        &self,
        reference: MessageReferenceView,
    ) -> Result<MessageView, MobileError> {
        validate_id(&reference.session.host_id)?;
        validate_id(&reference.session.session_id)?;
        let reference = reference
            .to_core()
            .map_err(|()| MobileError::invalid_input())?;
        let message = self.run(QUERY_TIMEOUT, self.core.history_message(&reference))?;
        Ok(message_view(&message))
    }
}
