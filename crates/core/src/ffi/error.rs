//! The one failure type crossing the UniFFI boundary.
//!
//! Every fallible export throws [`FfiError`], which carries Core's own
//! content-free [`AppError`]: a stable [`ErrorCode`] plus its retryability bit.
//! Host messages, paths, invitation tokens and message text never cross the
//! boundary because none of them exist in `AppError`.

use crate::app_state::{AppError, ErrorCode};

/// FFI failure wrapper.
///
/// UniFFI can only throw enums, so the projection-layer record travels as the
/// payload of one variant. Platform shells branch on the inner `code`; there is
/// no second mapping table to keep in sync.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("{0}")]
    App(AppError),
}

impl FfiError {
    /// The classified failure every shell branches on.
    pub fn app_error(&self) -> &AppError {
        match self {
            Self::App(error) => error,
        }
    }

    /// Build one classified failure.
    pub fn new(code: ErrorCode) -> Self {
        Self::App(AppError::new(code))
    }

    /// Internal invariant failure, used where Core has no finer classification.
    pub(crate) fn internal() -> Self {
        Self::new(ErrorCode::Internal)
    }

    /// A request value failed local validation.
    pub(crate) fn invalid_input() -> Self {
        Self::new(ErrorCode::InvalidInput)
    }

    /// A bounded request expired.
    pub(crate) fn timeout() -> Self {
        Self::new(ErrorCode::Timeout)
    }

    /// Two authoritative facts conflict.
    pub(crate) fn conflict() -> Self {
        Self::new(ErrorCode::Conflict)
    }
}

impl From<AppError> for FfiError {
    fn from(error: AppError) -> Self {
        Self::App(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_errors_keep_their_code_and_retryability() {
        let error = FfiError::from(AppError::new(ErrorCode::HostOffline));
        assert_eq!(error.app_error().code, ErrorCode::HostOffline);
        assert!(error.app_error().retryable);
        assert_eq!(error.to_string(), "host_offline");
        assert_eq!(FfiError::invalid_input().to_string(), "invalid_argument");
        assert_eq!(FfiError::internal().to_string(), "internal_error");
        assert_eq!(FfiError::timeout().to_string(), "timeout");
        assert_eq!(FfiError::conflict().to_string(), "conflict");
    }
}
