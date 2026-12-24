//! Diagnostics store: one redacted capture and its export manifest.

use crate::api::{DiagnosticsSnapshot as CoreDiagnostics, ExportManifest};

use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AppDiagnosticsHost, DiagnosticsFailureFactView, DiagnosticsSnapshot, DiagnosticsSummaryHost,
    DiagnosticsSummaryView,
};
use crate::app_state::stores::op_fence::{OpFence, OpToken};

#[derive(Default)]
pub(crate) struct DiagnosticsStore {
    revision: u64,
    /// Fences captured reports against newer reads and explicit clears.
    read: OpFence,
    loading: bool,
    error: Option<AppError>,
    capture_id: Option<String>,
    captured_at_unix_ms: Option<i64>,
    summary: Option<String>,
    last_failure_code: Option<String>,
    host_labels: Vec<String>,
    hosts: Vec<AppDiagnosticsHost>,
    redacted_fields: Vec<String>,
    /// Structured projection built from the capture's own facts; `None` until
    /// a capture is retained.
    structured: Option<DiagnosticsSummaryView>,
    document_text: String,
    document: Vec<u8>,
    document_bytes: u64,
    export_path: Option<String>,
    exported_bytes: Option<u64>,
}

impl DiagnosticsStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn snapshot(&self) -> DiagnosticsSnapshot {
        DiagnosticsSnapshot {
            revision: self.revision,
            loading: self.loading,
            error: self.error.clone(),
            capture_id: self.capture_id.clone(),
            captured_at_unix_ms: self.captured_at_unix_ms,
            summary: self.summary.clone(),
            last_failure_code: self.last_failure_code.clone(),
            host_labels: self.host_labels.clone(),
            hosts: self.hosts.clone(),
            redacted_fields: self.redacted_fields.clone(),
            structured: self.structured.clone(),
            document_text: self.document_text.clone(),
            document: self.document.clone(),
            document_bytes: self.document_bytes,
            export_path: self.export_path.clone(),
            exported_bytes: self.exported_bytes,
        }
    }

    pub(crate) fn begin_read(&mut self) -> OpToken {
        self.read.begin()
    }

    pub(crate) fn begin_refresh(&mut self) -> OpToken {
        let token = self.read.begin();
        self.loading = true;
        self.error = None;
        self.bump();
        token
    }

    pub(crate) fn apply_read(&mut self, token: OpToken, capture: &CoreDiagnostics) {
        if !self.read.accepts(token) {
            return;
        }
        self.apply(capture);
    }

    pub(crate) fn fail_read(&mut self, token: OpToken, error: AppError) {
        if !self.read.accepts(token) {
            return;
        }
        self.fail(error);
    }

    pub(crate) fn apply(&mut self, capture: &CoreDiagnostics) {
        self.loading = false;
        self.error = None;
        self.capture_id = Some(capture.capture_id.clone());
        self.captured_at_unix_ms = Some(capture.capture_time_unix_ms);
        self.summary = Some(capture.summary.clone());
        self.last_failure_code = capture.last_failure_code.clone();
        self.host_labels = capture
            .hosts
            .iter()
            .map(|host| host.label.clone())
            .collect();
        self.hosts = capture
            .hosts
            .iter()
            .map(|host| AppDiagnosticsHost {
                label: host.label.clone(),
                host_ref: host.host_ref.clone(),
                connection_state: host.connection_state.clone(),
            })
            .collect();
        self.redacted_fields = capture.redaction_fields.clone();
        self.structured = Some(project_structured(capture));
        self.document_text = capture.text.clone();
        self.document = capture.bytes.clone();
        self.document_bytes = capture.bytes.len().try_into().unwrap_or(u64::MAX);
        self.bump();
    }

    pub(crate) fn fail(&mut self, error: AppError) {
        self.loading = false;
        self.error = Some(error);
        self.bump();
    }

    pub(crate) fn apply_export(&mut self, manifest: &ExportManifest) {
        self.export_path = Some(manifest.path.clone());
        self.exported_bytes = Some(manifest.bytes);
        self.error = None;
        self.bump();
    }

    pub(crate) fn fail_export(&mut self, error: AppError) {
        self.error = Some(error);
        self.bump();
    }

    /// Drop the retained capture after Core cleared its journal.
    pub(crate) fn clear(&mut self) {
        self.read.invalidate();
        self.loading = false;
        self.error = None;
        self.capture_id = None;
        self.captured_at_unix_ms = None;
        self.summary = None;
        self.last_failure_code = None;
        self.host_labels.clear();
        self.hosts.clear();
        self.redacted_fields.clear();
        self.structured = None;
        self.document_text.clear();
        self.document.clear();
        self.document_bytes = 0;
        self.export_path = None;
        self.exported_bytes = None;
        self.bump();
    }
}

/// Project the shell-visible structured summary of one capture.
///
/// This reads the capture's own allowlisted facts, never the serialized
/// document, so the shell has exactly one source for what the document says.
/// The capture builder always fills a schema and a capture time; optional
/// facts stay absent instead of being rendered as empty strings, matching the
/// pre-structure shell behavior.
fn project_structured(capture: &CoreDiagnostics) -> DiagnosticsSummaryView {
    DiagnosticsSummaryView {
        schema: non_empty(&capture.schema),
        captured_at_unix_ms: Some(capture.capture_time_unix_ms),
        core_version: non_empty(&capture.core_version),
        protocol_version: capture.protocol_version,
        address: capture.address.as_deref().and_then(non_empty),
        hosts: capture
            .hosts
            .iter()
            .map(|host| DiagnosticsSummaryHost {
                label: host.label.clone(),
                connection_state: host.connection_state.clone(),
            })
            .collect(),
        last_failure: project_failure(capture),
        redaction_fields: capture.redaction_fields.clone(),
        field_names: capture.fields.clone(),
    }
}

/// The retained failure fact: the stable code is authoritative and the
/// layer/stage are the ones the capture kept for that same event.
fn project_failure(capture: &CoreDiagnostics) -> Option<DiagnosticsFailureFactView> {
    let code = capture.last_failure_code.as_deref().and_then(non_empty)?;
    Some(DiagnosticsFailureFactView {
        code,
        layer: capture.last_failure_layer.as_deref().and_then(non_empty),
        stage: capture.last_failure_stage.as_deref().and_then(non_empty),
    })
}

/// A non-empty fact renders as itself; an absent or empty one stays absent.
fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::DiagnosticsHost;

    fn capture() -> CoreDiagnostics {
        CoreDiagnostics {
            schema: "whalerein/diagnostics/v1".into(),
            capture_id: "capture".into(),
            capture_time_unix_ms: 42,
            bytes: b"redacted document".to_vec(),
            text: "redacted document".into(),
            summary: "one host".into(),
            redaction_fields: vec!["private keys".into(), "pairing tokens".into()],
            last_failure_code: Some("timeout".into()),
            last_failure_layer: Some("transport".into()),
            last_failure_stage: Some("connect".into()),
            core_version: "0.1.0".into(),
            protocol_version: Some(2),
            address: Some("https://access.test".into()),
            fields: vec!["schema".into(), "core_version".into()],
            hosts: vec![
                DiagnosticsHost {
                    label: "host-1".into(),
                    host_ref: "local".into(),
                    connection_state: "connected".into(),
                },
                DiagnosticsHost {
                    label: "host-2".into(),
                    host_ref: "remote".into(),
                    connection_state: "offline".into(),
                },
            ],
        }
    }

    #[test]
    fn refresh_projects_the_capture_without_exposing_the_document() {
        let mut store = DiagnosticsStore::default();
        store.begin_refresh();
        assert!(store.snapshot().loading);
        store.apply(&capture());
        let snapshot = store.snapshot();
        assert!(!snapshot.loading);
        assert_eq!(snapshot.capture_id.as_deref(), Some("capture"));
        assert_eq!(snapshot.summary.as_deref(), Some("one host"));
        assert_eq!(snapshot.document_bytes, 17);
        assert_eq!(
            snapshot.host_labels,
            vec!["host-1".to_owned(), "host-2".to_owned()]
        );
        assert_eq!(snapshot.hosts[0].host_ref, "local");
        assert_eq!(snapshot.document_text, "redacted document");
        assert_eq!(snapshot.document, b"redacted document");
        assert_eq!(
            snapshot.redacted_fields,
            vec!["private keys".to_owned(), "pairing tokens".to_owned()]
        );
        assert_eq!(snapshot.last_failure_code.as_deref(), Some("timeout"));
    }

    #[test]
    fn a_captured_document_projects_the_structured_summary() {
        let mut store = DiagnosticsStore::default();
        store.apply(&capture());

        let structured = store.snapshot().structured.expect("structured summary");
        assert_eq!(
            structured,
            DiagnosticsSummaryView {
                schema: Some("whalerein/diagnostics/v1".into()),
                captured_at_unix_ms: Some(42),
                core_version: Some("0.1.0".into()),
                protocol_version: Some(2),
                address: Some("https://access.test".into()),
                hosts: vec![
                    DiagnosticsSummaryHost {
                        label: "host-1".into(),
                        connection_state: "connected".into(),
                    },
                    DiagnosticsSummaryHost {
                        label: "host-2".into(),
                        connection_state: "offline".into(),
                    },
                ],
                last_failure: Some(DiagnosticsFailureFactView {
                    code: "timeout".into(),
                    layer: Some("transport".into()),
                    stage: Some("connect".into()),
                }),
                redaction_fields: vec!["private keys".into(), "pairing tokens".into()],
                field_names: vec!["schema".into(), "core_version".into()],
            }
        );
    }

    #[test]
    fn an_empty_store_projects_no_structured_summary() {
        let mut store = DiagnosticsStore::default();
        assert!(store.snapshot().structured.is_none());

        store.apply(&capture());
        assert!(store.snapshot().structured.is_some());

        store.clear();
        assert!(store.snapshot().structured.is_none());
    }

    #[test]
    fn a_capture_without_a_retained_failure_or_optional_facts_stays_absent() {
        let capture = CoreDiagnostics {
            schema: String::new(),
            capture_id: String::new(),
            capture_time_unix_ms: 0,
            bytes: Vec::new(),
            text: String::new(),
            summary: String::new(),
            redaction_fields: Vec::new(),
            last_failure_code: Some(String::new()),
            last_failure_layer: None,
            last_failure_stage: None,
            core_version: String::new(),
            protocol_version: None,
            address: Some(String::new()),
            fields: Vec::new(),
            hosts: Vec::new(),
        };
        let mut store = DiagnosticsStore::default();
        store.apply(&capture);

        let structured = store.snapshot().structured.expect("structured summary");
        assert_eq!(structured.schema, None);
        assert_eq!(structured.captured_at_unix_ms, Some(0));
        assert_eq!(structured.core_version, None);
        assert_eq!(structured.protocol_version, None);
        assert_eq!(structured.address, None);
        assert!(structured.hosts.is_empty());
        assert!(structured.last_failure.is_none());
        assert!(structured.redaction_fields.is_empty());
        assert!(structured.field_names.is_empty());
    }

    #[test]
    fn failures_do_not_clear_a_previous_capture() {
        let mut store = DiagnosticsStore::default();
        store.apply(&capture());
        store.begin_refresh();
        store.fail(AppError::from_code("timeout"));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.error.expect("error").code,
            crate::app_state::error::ErrorCode::Timeout
        );
        assert_eq!(snapshot.capture_id.as_deref(), Some("capture"));
    }

    #[test]
    fn a_successful_export_clears_a_previous_export_error() {
        let mut store = DiagnosticsStore::default();
        store.fail_export(AppError::from_code("conflict"));
        assert!(store.snapshot().error.is_some());
        store.apply_export(&ExportManifest {
            schema: "whalerein/diagnostics/v1".into(),
            path: "/tmp/report.json".into(),
            fields: vec![],
            redactions: vec![],
            bytes: 128,
            capture_id: "capture".into(),
            capture_time_unix_ms: 42,
        });
        assert!(store.snapshot().error.is_none());
    }

    #[test]
    fn export_manifest_updates_the_path_and_size() {
        let mut store = DiagnosticsStore::default();
        store.apply_export(&ExportManifest {
            schema: "whalerein/diagnostics/v1".into(),
            path: "/tmp/report.json".into(),
            fields: vec![],
            redactions: vec![],
            bytes: 128,
            capture_id: "capture".into(),
            capture_time_unix_ms: 42,
        });
        let snapshot = store.snapshot();
        assert_eq!(snapshot.export_path.as_deref(), Some("/tmp/report.json"));
        assert_eq!(snapshot.exported_bytes, Some(128));
        store.fail_export(AppError::from_code("conflict"));
        assert!(store.snapshot().error.is_some());
    }
}
