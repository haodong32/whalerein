//! Core's immutable diagnostic capture and export APIs.

use std::path::Path;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::Ordering;

use crate::api::{
    CoreError, CoreResult, DiagnosticExportMode, DiagnosticExportTarget, DiagnosticsSnapshot,
    DoctorReport, ExportManifest,
};
use crate::cache::Cache;
use crate::diagnostics;

use super::Core;

/// A Host-aware capture can satisfy only requests for that same Host.
pub(super) struct DiagnosticCapture {
    host_id: Option<String>,
    snapshot: DiagnosticsSnapshot,
}

impl Core {
    /// Snapshot stored on disk. This does not open a channel.
    pub fn doctor(&self) -> CoreResult<DoctorReport> {
        self.doctor_with_cache_status().map(|(report, _)| report)
    }

    /// Complete doctor report for one Host.
    ///
    /// Local disk facts are read once, then the Host is asked for its canonical
    /// [`crate::api::RuntimeSnapshot`]. A Host that cannot answer is reported as an error;
    /// this method never substitutes a client-side probe or directory presence.
    pub async fn doctor_for_host(&self, host_id: &str) -> CoreResult<DoctorReport> {
        let (mut report, _) = self.doctor_with_cache_status()?;
        report.runtime = Some(self.runtime_snapshot(host_id).await?);
        Ok(report)
    }

    /// Snapshot stored on disk plus an explicit local-cache warning.
    ///
    /// A corrupt `cache.sqlite3` must not make diagnostics unavailable: the
    /// report is built from an empty in-memory cache and the second value is
    /// `Some("cache_unavailable")`. Operations that need the real cache keep
    /// failing through [`Core::cache`]. Callers that can present the warning
    /// should use this method; [`Core::doctor`] stays source-compatible.
    pub fn doctor_with_cache_status(&self) -> CoreResult<(DoctorReport, Option<&'static str>)> {
        let address = self
            .current_config()
            .map(|config| config.access_url.clone());
        match self.cache_or_empty() {
            Ok(cache) => Ok((diagnostics::build_report(&cache, address), None)),
            Err(CoreError::Cache(_)) => {
                let empty = Cache::open_in_memory([0u8; 32])?;
                Ok((
                    diagnostics::build_report(&empty, address),
                    Some("cache_unavailable"),
                ))
            }
            Err(error) => Err(error),
        }
    }

    /// The current immutable diagnostic capture.
    ///
    /// The first call builds one capture from allowlisted local facts; later
    /// calls return exactly those bytes even after connection state, command
    /// counts or the last failure changed. Nothing is written or uploaded.
    /// Only [`Core::refresh_diagnostics`] replaces the capture explicitly.
    pub fn diagnostics_snapshot(&self) -> CoreResult<DiagnosticsSnapshot> {
        let mut capture = self
            .diagnostic_capture
            .lock()
            .expect("diagnostic capture lock");
        if let Some(existing) = capture.as_ref() {
            return Ok(existing.snapshot.clone());
        }
        let snapshot = self.build_diagnostic_snapshot()?;
        *capture = Some(DiagnosticCapture {
            host_id: None,
            snapshot: snapshot.clone(),
        });
        Ok(snapshot)
    }

    /// The diagnostic capture for one Host, including its runtime snapshot.
    ///
    /// The capture is keyed by Host. Repeating the same Host returns the exact
    /// captured bytes; a local-only capture or a capture for another Host is
    /// replaced by a fresh one for `host_id`. Only an explicit
    /// [`Core::refresh_diagnostics`] replaces it again.
    pub async fn diagnostics_snapshot_for_host(
        &self,
        host_id: &str,
    ) -> CoreResult<DiagnosticsSnapshot> {
        {
            let capture = self
                .diagnostic_capture
                .lock()
                .expect("diagnostic capture lock");
            if let Some(existing) = capture
                .as_ref()
                .filter(|existing| existing.host_id.as_deref() == Some(host_id))
            {
                return Ok(existing.snapshot.clone());
            }
        }
        // The Host query can suspend. Keep the capture lock available to local
        // readers and reconcile a concurrent capture after the query finishes.
        let (mut report, cache_warning) = self.doctor_with_cache_status()?;
        report.runtime = Some(self.runtime_snapshot(host_id).await?);
        let snapshot = self.build_diagnostic_snapshot_with(report, cache_warning)?;
        let mut capture = self
            .diagnostic_capture
            .lock()
            .expect("diagnostic capture lock");
        // Another caller may have captured this same Host while this one was
        // building; keep that immutable capture. A capture for a different Host
        // never satisfies this request and is replaced.
        if let Some(existing) = capture
            .as_ref()
            .filter(|existing| existing.host_id.as_deref() == Some(host_id))
        {
            return Ok(existing.snapshot.clone());
        }
        *capture = Some(DiagnosticCapture {
            host_id: Some(host_id.to_owned()),
            snapshot: snapshot.clone(),
        });
        Ok(snapshot)
    }

    /// Take a new local capture, replacing any previous snapshot.
    ///
    /// A failed capture clears the previous snapshot before returning the
    /// error, so no stale preview or share action can expose older bytes.
    pub fn refresh_diagnostics(&self) -> CoreResult<DiagnosticsSnapshot> {
        let mut capture = self
            .diagnostic_capture
            .lock()
            .expect("diagnostic capture lock");
        *capture = None;
        let snapshot = self.build_diagnostic_snapshot()?;
        *capture = Some(DiagnosticCapture {
            host_id: None,
            snapshot: snapshot.clone(),
        });
        Ok(snapshot)
    }

    fn build_diagnostic_snapshot(&self) -> CoreResult<DiagnosticsSnapshot> {
        let (report, cache_warning) = self.doctor_with_cache_status()?;
        self.build_diagnostic_snapshot_with(report, cache_warning)
    }

    fn build_diagnostic_snapshot_with(
        &self,
        report: DoctorReport,
        cache_warning: Option<&'static str>,
    ) -> CoreResult<DiagnosticsSnapshot> {
        #[cfg(any(test, feature = "test-support"))]
        if self.fail_diagnostic_capture.load(Ordering::Relaxed) {
            return Err(CoreError::Internal(
                "diagnostic capture could not be produced".into(),
            ));
        }
        let failure = diagnostics::journal::load_failure(&self.options.data_dir);
        let config = self.current_config();
        let mut host_ids = Vec::new();
        if let Some(config) = &config {
            host_ids.push(config.host_id.clone());
            host_ids.extend(config.host_fingerprints.keys().cloned());
        }
        host_ids.sort();
        host_ids.dedup();
        // Only ordinal labels leave this scope; the Host IDs are join keys for
        // the in-process runtime state and never enter the captured bytes.
        let hosts = host_ids
            .iter()
            .enumerate()
            .map(|(index, host_id)| diagnostics::PreviewHost {
                label: format!("host-{}", index + 1),
                host_ref: host_id.clone(),
                connection_state: self.runtime.state(host_id).as_str().to_owned(),
            })
            .collect::<Vec<_>>();
        diagnostics::capture(diagnostics::CaptureInput {
            report: &report,
            cache_warning,
            failure: failure.as_ref(),
            hosts: &hosts,
            metrics: &self.metrics(),
            protocol_version: config.as_ref().map(|config| config.protocol_version),
        })
    }

    /// Full report view for an in-app diagnostic preview.
    ///
    /// This is the captured document decoded without rewriting it. It reads
    /// local state only the first time a capture is taken; it never writes a
    /// file and never opens a channel.
    pub fn diagnostics_preview(&self) -> CoreResult<String> {
        Ok(self.diagnostics_snapshot()?.text)
    }

    /// Classify a diagnostic export destination without following links.
    pub fn diagnostic_export_target(&self, path: &Path) -> CoreResult<DiagnosticExportTarget> {
        diagnostics::export::inspect_target(path)
    }

    /// Write one captured snapshot safely.
    ///
    /// `CreateNew` never replaces a file that appears at the destination.
    /// `ReplaceExisting` stages the whole write in the same directory and only
    /// renames over the explicitly authorized regular file after the staged
    /// bytes are durable; a failed write preserves the previous contents.
    pub fn write_diagnostics_snapshot(
        &self,
        snapshot: &DiagnosticsSnapshot,
        path: &Path,
        mode: DiagnosticExportMode,
    ) -> CoreResult<ExportManifest> {
        diagnostics::export::write_snapshot(snapshot, path, mode)
    }

    /// Write the current redacted snapshot to `path`.
    ///
    /// Bindings that stage a unique path use this; the CLI chooses the mode
    /// explicitly after an overwrite decision. A symbolic link or directory is
    /// refused before anything is written.
    pub fn export_diagnostics(&self, path: &Path) -> CoreResult<ExportManifest> {
        let snapshot = self.diagnostics_snapshot()?;
        self.write_diagnostics_snapshot(&snapshot, path, DiagnosticExportMode::ReplaceExisting)
    }

    /// Test-only failure switch for the capture builder. Available only with
    /// Core's `test-support` feature or in Core unit tests.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn force_diagnostic_capture_failure_for_tests(&self, fail: bool) {
        self.fail_diagnostic_capture.store(fail, Ordering::Relaxed);
    }
}
