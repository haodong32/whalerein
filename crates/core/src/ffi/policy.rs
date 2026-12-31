//! UniFFI wrappers for cross-platform stateless policy and provenance helpers.

use crate::app_state as state;

/// Unified Core version plus git provenance for this binding build.
#[uniffi::export]
pub fn core_revision() -> String {
    env!("WHALERIN_MOBILE_REVISION").to_owned()
}

/// The pinned Android App Link callback for one official Cloud environment.
#[uniffi::export]
pub fn android_redirect_uri(environment: String) -> String {
    crate::api::android_redirect_uri(&environment).to_owned()
}

/// Delivery modes a source advertises, in composer order. The capability rule
/// lives in Rust; shells only render the returned labels.
#[uniffi::export]
pub fn delivery_modes(
    supports_queue: bool,
    supports_start_if_idle: bool,
    supports_steer: bool,
    running: bool,
) -> Vec<String> {
    state::delivery_modes(
        supports_queue,
        supports_start_if_idle,
        supports_steer,
        running,
    )
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Resolve the effective reasoning-effort id from an explicit choice or the
/// model default. Stateless so any shell can call it before opening a session.
#[uniffi::export]
pub fn resolved_effort(default_effort: String, choice_effort: Option<String>) -> Option<String> {
    state::resolved_effort_id(&default_effort, choice_effort.as_deref())
}

/// Display name of the resolved effort, falling back to its id.
#[uniffi::export]
pub fn resolved_effort_name(
    effort_ids: Vec<String>,
    effort_names: Vec<String>,
    default_effort: String,
    choice_effort: Option<String>,
) -> Option<String> {
    state::resolved_effort_name(
        &effort_ids,
        &effort_names,
        &default_effort,
        choice_effort.as_deref(),
    )
}

/// Deterministic opaque routing key for one Host and session, used by shells
/// to index local notification metadata for the Notification Service Extension.
#[uniffi::export]
pub fn session_route_key(host_id: String, host_fingerprint: String, session_id: String) -> String {
    state::session_route_key(&host_id, &host_fingerprint, &session_id)
}

/// Normalize a Host path for display across POSIX and Windows separator
/// families while preserving filesystem roots. Owned by Core so shells never
/// parse Host paths locally.
#[uniffi::export]
pub fn normalize_remote_path(raw: String) -> String {
    state::normalize_remote_path(&raw)
}

/// Primary display name (leaf folder/file name) for a Host path across POSIX
/// and Windows separator families, falling back to the path itself for roots.
#[uniffi::export]
pub fn remote_path_display_name(raw: String) -> String {
    state::remote_path_display_name(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORE_VERSION: &str = env!("WHALERIN_CORE_VERSION");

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
            "https://app.local.whalerein.com/client/android/callback"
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

    #[test]
    fn delivery_modes_follow_the_capability_rules() {
        assert_eq!(
            delivery_modes(true, true, true, false),
            vec!["queue", "send", "steer"]
        );
        assert_eq!(delivery_modes(true, true, false, true), vec!["queue"]);
        assert!(delivery_modes(false, false, false, false).is_empty());
    }

    #[test]
    fn effort_wrappers_pass_values_through() {
        assert_eq!(
            resolved_effort("high".into(), None).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolved_effort_name(
                vec!["high".into()],
                vec!["High".into()],
                "high".into(),
                None
            )
            .as_deref(),
            Some("High")
        );
    }

    #[test]
    fn session_route_key_prefers_fingerprint_and_falls_back_to_host_id() {
        let with_fp = session_route_key("host-1".into(), "fp-1".into(), "sess-1".into());
        let with_id_only = session_route_key("host-1".into(), String::new(), "sess-1".into());
        assert_eq!(with_fp.len(), 32);
        assert_eq!(with_id_only.len(), 32);
        assert_ne!(with_fp, with_id_only);
        assert_eq!(
            with_fp,
            session_route_key("host-other".into(), "fp-1".into(), "sess-1".into())
        );
    }
}
