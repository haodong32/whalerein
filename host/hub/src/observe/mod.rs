//! Observation primitives: diagnostics, structured logging, metrics and the
//! loopback health server.
//!
//! These modules are constructors only. The owner of the Hub lifecycle decides
//! when to install logging, build a snapshot or start the health server.

pub mod health;
pub mod logging;
pub mod metrics;
pub mod redact;

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

pub use crate::runtime::{new_trace_id, ErrorInfo, ErrorLayer, RecentError};

/// Number of recent diagnostics retained for `/debug/state`.
pub const DIAGNOSTIC_CAPACITY: usize = 50;

/// Bounded, process-wide ring of recent diagnostic errors.
///
/// The ring keeps the newest [`DIAGNOSTIC_CAPACITY`] records and evicts the
/// oldest. It is safe to share through `Arc`; recording never blocks on I/O.
pub struct Diagnostics {
    errors: Mutex<VecDeque<ErrorInfo>>,
}

impl Diagnostics {
    pub fn new() -> Self {
        Self {
            errors: Mutex::new(VecDeque::with_capacity(DIAGNOSTIC_CAPACITY)),
        }
    }

    fn errors(&self) -> MutexGuard<'_, VecDeque<ErrorInfo>> {
        self.errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record one diagnostic. The summary is redacted again here so callers
    /// cannot bypass redaction by constructing a record directly.
    pub fn record(&self, mut error: ErrorInfo) -> ErrorInfo {
        error.message = redact::redact_text(&error.message);
        if error.trace_id.trim().is_empty() {
            error.trace_id = new_trace_id();
        }
        // One diagnostic is one structured log record. Logging lives here so
        // every surface that records a diagnostic also reaches the subscriber
        // without a second, competing emit at each call site.
        logging::error_info(&error);
        let mut errors = self.errors();
        errors.push_back(error.clone());
        while errors.len() > DIAGNOSTIC_CAPACITY {
            errors.pop_front();
        }
        error
    }

    /// Build and record one error.
    pub fn record_error(
        &self,
        code: impl Into<String>,
        layer: ErrorLayer,
        trace_id: Option<impl Into<String>>,
        message: impl Into<String>,
    ) -> ErrorInfo {
        self.record(ErrorInfo::new(code, layer, trace_id, message))
    }

    /// Newest-first view for snapshots and debug output.
    pub fn recent(&self) -> Vec<RecentError> {
        self.errors().iter().rev().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.errors().len()
    }

    pub fn is_empty(&self) -> bool {
        self.errors().is_empty()
    }

    pub fn clear(&self) {
        self.errors().clear();
    }

    pub fn capacity(&self) -> usize {
        DIAGNOSTIC_CAPACITY
    }
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_is_bounded_and_keeps_the_newest_errors() {
        let diagnostics = Diagnostics::new();
        let total = DIAGNOSTIC_CAPACITY + 25;
        for index in 0..total {
            diagnostics.record_error(
                format!("error_{index}"),
                ErrorLayer::Runtime,
                Some(format!("trace-{index}")),
                format!("failure {index} password=secret-{index}"),
            );
        }
        assert_eq!(diagnostics.len(), DIAGNOSTIC_CAPACITY);
        assert_eq!(diagnostics.capacity(), 50);
        let recent = diagnostics.recent();
        assert_eq!(recent.len(), DIAGNOSTIC_CAPACITY);
        assert_eq!(recent[0].code, format!("error_{}", total - 1));
        assert_eq!(recent[0].trace_id, format!("trace-{}", total - 1));
        assert_eq!(
            recent[DIAGNOSTIC_CAPACITY - 1].code,
            format!("error_{}", total - DIAGNOSTIC_CAPACITY)
        );
        assert!(!recent.iter().any(|error| error.message.contains("secret-")));
    }

    #[test]
    fn records_get_a_trace_id_and_are_redacted() {
        let diagnostics = Diagnostics::new();
        let recorded = diagnostics.record_error(
            "cloud_connect_failed",
            ErrorLayer::Cloud,
            None::<String>,
            "connect failed Authorization: Bearer top-secret",
        );
        assert!(!recorded.trace_id.is_empty());
        assert!(!recorded.message.contains("top-secret"));
        assert_eq!(diagnostics.len(), 1);
        assert!(!diagnostics.is_empty());
        diagnostics.clear();
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn error_info_serializes_with_stable_fields() {
        let error = ErrorInfo::new(
            "store_write_failed",
            ErrorLayer::Store,
            Some("trace-1"),
            "summary",
        )
        .with_timestamp(1_700_000_000_000);
        let value = serde_json::to_value(&error).expect("error serializes");
        assert_eq!(value["code"], "store_write_failed");
        assert_eq!(value["layer"], "store");
        assert_eq!(value["trace_id"], "trace-1");
        assert_eq!(value["at_unix_ms"], 1_700_000_000_000_i64);
    }
}
