use super::*;

#[uniffi::export]
impl MobileCore {
    /// One immutable redacted capture.
    ///
    /// The first call captures allowlisted local facts; later calls return the
    /// same bytes. Nothing is written or uploaded. Use [`Self::refresh_diagnostics`]
    /// for an explicit new capture.
    pub fn diagnostics_snapshot(&self) -> Result<DiagnosticsSnapshotView, MobileError> {
        let snapshot = self
            .core
            .diagnostics_snapshot()
            .map_err(MobileError::from)?;
        Ok(snapshot_view(snapshot, &self.app_version))
    }

    /// Take a new capture, replacing the previous one explicitly.
    pub fn refresh_diagnostics(&self) -> Result<DiagnosticsSnapshotView, MobileError> {
        let snapshot = self.core.refresh_diagnostics().map_err(MobileError::from)?;
        Ok(snapshot_view(snapshot, &self.app_version))
    }

    /// Redacted diagnostic preview. Reads local state only.
    pub fn diagnostics_preview(&self) -> Result<DiagnosticsReportView, MobileError> {
        let snapshot = self
            .core
            .diagnostics_snapshot()
            .map_err(MobileError::from)?;
        Ok(DiagnosticsReportView {
            json: snapshot.text,
            redaction_fields: snapshot.redaction_fields,
            last_failure_code: snapshot.last_failure_code,
            app_version: self.app_version.clone(),
            core_version: CORE_VERSION.to_owned(),
        })
    }

    /// Clear Core's bounded diagnostic journal for this instance.
    ///
    /// The app calls this when the device state is destroyed; the journal is
    /// diagnostic state, not user content. Core owns the retention policy.
    pub fn clear_diagnostics(&self) -> Result<(), MobileError> {
        self.core.clear_diagnostics().map_err(MobileError::from)
    }

    /// Write the captured snapshot to one new local path.
    ///
    /// The file is created exclusively with private permissions; an existing
    /// file is never replaced here. Unlike preview, this has an explicit local
    /// side effect and never uploads. The returned document is read back from
    /// the written file, so it is exactly the bytes the destination received.
    pub fn export_diagnostics(&self, path: String) -> Result<DiagnosticsReportView, MobileError> {
        if path.is_empty() || path.len() > MAX_PATH_BYTES {
            return Err(MobileError::invalid_input());
        }
        let snapshot = self
            .core
            .diagnostics_snapshot()
            .map_err(MobileError::from)?;
        self.core
            .write_diagnostics_snapshot(
                &snapshot,
                Path::new(&path),
                DiagnosticExportMode::CreateNew,
            )
            .map_err(MobileError::from)?;
        let json = std::fs::read_to_string(&path).map_err(|_| MobileError::internal())?;
        Ok(DiagnosticsReportView {
            json,
            redaction_fields: snapshot.redaction_fields,
            last_failure_code: snapshot.last_failure_code,
            app_version: self.app_version.clone(),
            core_version: CORE_VERSION.to_owned(),
        })
    }
}
