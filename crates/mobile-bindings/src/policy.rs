//! UniFFI wrappers for the cross-platform policy primitives.
//!
//! Every decision is made by [`whalerein_core::app_state`]; these exports only
//! translate argument and result shapes for Swift and Kotlin. Anything that
//! needs controller state lives in `whalerein_core::ffi` instead.

use whalerein_core::app_state as state;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_modes_follow_the_capability_rules() {
        assert_eq!(
            delivery_modes(true, true, true, false),
            vec!["queue", "send", "steer"]
        );
        // A running turn cannot start-if-idle, so only queue and steer remain.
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
}
