use super::*;

#[uniffi::export]
impl MobileCore {
    /// Persist an encrypted draft for one explicit Host and session scope.
    /// Empty text clears the draft.
    pub fn save_draft(
        &self,
        host_id: String,
        session_id: String,
        text: String,
    ) -> Result<(), MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        if text.len() > MAX_TEXT_BYTES {
            return Err(MobileError::invalid_input());
        }
        self.core
            .save_draft(&host_id, &session_id, &text)
            .map_err(MobileError::from)
    }

    /// Load the draft for one Host-qualified session, if any.
    pub fn load_draft(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<Option<String>, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        self.core
            .load_draft(&host_id, &session_id)
            .map_err(MobileError::from)
    }

    /// Clear the draft for one Host-qualified session.
    pub fn clear_draft(&self, host_id: String, session_id: String) -> Result<(), MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        self.core
            .clear_draft(&host_id, &session_id)
            .map_err(MobileError::from)
    }
}
