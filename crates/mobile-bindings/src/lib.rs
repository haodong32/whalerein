//! UniFFI export shell for the WhaleRein mobile clients.
//!
//! All behavior lives in `whalerein-core`: `app_config` owns the configuration
//! document, `app_state` owns the state machine, and the `ffi` module exports
//! the controller, secrets, diagnostics and configuration functions through the
//! `WhaleReinAppState` UniFFI component. This crate keeps only the
//! `WhaleReinMobile` binding component, the build provenance and the stateless
//! policy wrappers, then re-exports the Core surface so Rust tests and tools
//! have one import path.
//!
//! Swift consumes both generated sources in one `WhaleReinMobile` framework;
//! Kotlin imports `com.whalerein.android.corebridge` for this component and
//! `uniffi.WhaleReinAppState` for the shared records and controller.

uniffi::setup_scaffolding!("WhaleReinMobile");

mod policy;

pub use policy::{delivery_modes, resolved_effort, resolved_effort_name};

pub use whalerein_core::app_state::{AppAction, ErrorCode, StoreScope, StoreSnapshot};
pub use whalerein_core::ffi::{
    CoreDiagnosticSink, DiagnosticContext, DiagnosticEventView, MemorySecretStore,
    MobileAppController,
};

/// Unified Core version plus git provenance for this binding build.
#[uniffi::export]
pub fn core_revision() -> String {
    env!("WHALERIN_MOBILE_REVISION").to_owned()
}

/// The pinned Android App Link callback for one official Cloud environment.
#[uniffi::export]
pub fn android_redirect_uri(environment: String) -> String {
    whalerein_core::api::android_redirect_uri(&environment).to_owned()
}

#[cfg(test)]
pub(crate) const CORE_VERSION: &str = env!("WHALERIN_CORE_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_has_provenance_format() {
        let revision = core_revision();
        assert!(!revision.is_empty());
        assert!(
            revision.starts_with("git:") || revision.starts_with("source:"),
            "{revision}"
        );
        assert!(revision.contains(" core:"), "{revision}");
        assert!(revision.ends_with(CORE_VERSION), "{revision}");
        assert_eq!(revision.matches(' ').count(), 1, "{revision}");
    }

    #[test]
    fn android_redirect_uri_tracks_the_cloud_environment() {
        assert_eq!(
            android_redirect_uri("local".into()),
            "https://app.whalerein.test/client/android/callback"
        );
        assert_eq!(
            android_redirect_uri("staging".into()),
            "https://app.staging.whalerein.com/client/android/callback"
        );
        assert_eq!(
            android_redirect_uri("production".into()),
            "https://app.whalerein.com/client/android/callback"
        );
    }
}
