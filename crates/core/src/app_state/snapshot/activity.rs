//! Session activity projection and discrete alert types.
//!
//! Core derives the authoritative phase, the deterministic routing key and the
//! transition-only alert events. Shells render these values directly: they
//! never re-derive a phase or hash a routing key.

use serde::{Deserialize, Serialize};

use super::SessionRef;

/// Authoritative desensitized phase shared by Core and every shell.
///
/// The wire/JSON spelling is the snake_case name returned by
/// [`SessionActivityPhase::as_str`]; the same spelling is used by the phase
/// label in notifications and live activities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SessionActivityPhase {
    /// The Agent is executing work in this session.
    Running,
    /// A tool approval is pending; the user must act for work to continue.
    AwaitingApproval,
    /// A question batch is pending; the user must answer for work to continue.
    AwaitingQuestion,
    /// The most recent turn finished by committing its work.
    Completed,
    /// The most recent turn failed or was interrupted/abandoned.
    Failed,
}

impl SessionActivityPhase {
    /// Stable snake_case name used by projections, alerts and notification
    /// payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::AwaitingQuestion => "awaiting_question",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// True while the phase waits for the user's input.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::AwaitingApproval | Self::AwaitingQuestion)
    }

    /// True when the phase ends a turn instead of describing active work.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    /// Phases that raise one discrete reminder: both attention phases and both
    /// terminal outcomes.
    pub fn raises_alert(self) -> bool {
        self.needs_attention() || self.is_terminal()
    }
}

/// Read-only activity projection consumed directly by iOS ActivityKit, Android
/// live updates, local notifications and the headless CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ActivityProjection {
    /// Host-qualified identity of the session this projection describes.
    pub session: SessionRef,
    /// Deterministic opaque routing key:
    /// `hex(SHA-256("whalerein/push-route/v1\n" + host_identity + "\n" + session_id))[0..32]`.
    ///
    /// `host_identity` is the Host row's `fingerprint` when that is non-empty
    /// and the Host id otherwise. Every device authorized for the same Host
    /// derives the same key, so the Cloud relay never fans a session out per
    /// device. Phase 2's Hub/Cloud derivation must use the same fallback.
    /// Exactly 32 lowercase hex characters.
    pub route_key: String,
    pub phase: SessionActivityPhase,
    /// Start of the current activation: when this session first became active,
    /// or when it left a terminal phase. Stable while one turn moves between
    /// running and its attention phases.
    pub started_at_unix_ms: i64,
    /// When `phase` or `pending_count` last changed.
    pub updated_at_unix_ms: i64,
    /// Number of pending approvals or question batches behind an attention
    /// phase; zero for every other phase.
    pub pending_count: u32,
    /// Local display name; never leaves the device in Phase 1.
    pub title: String,
    /// Last path component of the session's workspace.
    pub workspace_label: Option<String>,
    pub host_label: String,
    pub agent_label: Option<String>,
}

/// One deduplicated discrete reminder emitted on a phase transition.
///
/// A shell acknowledges an event through
/// [`crate::app_state::AppAction::AckSessionAlert`]; replaying the same shell
/// snapshot never re-raises it because alerts are stored until acknowledged,
/// not re-derived from the current phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionAlertEvent {
    /// Deterministic id:
    /// `hex(SHA-256("whalerein/push-event/v1\n" + route_key + "\n" + phase +
    /// "\n" + occurred_at + "\n" + sequence))[0..32]`.
    pub event_id: String,
    pub session: SessionRef,
    pub route_key: String,
    pub phase: SessionActivityPhase,
    pub title: String,
    pub host_label: String,
    pub agent_label: Option<String>,
    pub occurred_at_unix_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_names_match_the_serialized_spelling() {
        for (phase, name) in [
            (SessionActivityPhase::Running, "running"),
            (SessionActivityPhase::AwaitingApproval, "awaiting_approval"),
            (SessionActivityPhase::AwaitingQuestion, "awaiting_question"),
            (SessionActivityPhase::Completed, "completed"),
            (SessionActivityPhase::Failed, "failed"),
        ] {
            assert_eq!(phase.as_str(), name);
            assert_eq!(
                serde_json::to_value(phase).expect("serialize"),
                serde_json::Value::String(name.to_owned())
            );
        }
    }

    #[test]
    fn phase_predicates_classify_every_phase() {
        assert!(!SessionActivityPhase::Running.needs_attention());
        assert!(SessionActivityPhase::AwaitingApproval.needs_attention());
        assert!(SessionActivityPhase::AwaitingQuestion.needs_attention());
        assert!(!SessionActivityPhase::Completed.needs_attention());
        assert!(!SessionActivityPhase::Failed.needs_attention());

        assert!(!SessionActivityPhase::Running.is_terminal());
        assert!(!SessionActivityPhase::AwaitingApproval.is_terminal());
        assert!(!SessionActivityPhase::AwaitingQuestion.is_terminal());
        assert!(SessionActivityPhase::Completed.is_terminal());
        assert!(SessionActivityPhase::Failed.is_terminal());

        assert!(!SessionActivityPhase::Running.raises_alert());
        assert!(SessionActivityPhase::AwaitingApproval.raises_alert());
        assert!(SessionActivityPhase::AwaitingQuestion.raises_alert());
        assert!(SessionActivityPhase::Completed.raises_alert());
        assert!(SessionActivityPhase::Failed.raises_alert());
    }

    #[test]
    fn projection_records_round_trip_through_json() {
        let projection = ActivityProjection {
            session: SessionRef::new("host", "session"),
            route_key: "0123456789abcdef0123456789abcdef".to_owned(),
            phase: SessionActivityPhase::AwaitingApproval,
            started_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            pending_count: 3,
            title: "Release checklist".to_owned(),
            workspace_label: Some("whalerein".to_owned()),
            host_label: "Studio Mac".to_owned(),
            agent_label: Some("DSH".to_owned()),
        };
        let encoded = serde_json::to_value(&projection).expect("serialize");
        assert_eq!(encoded["phase"], "awaiting_approval");
        assert_eq!(encoded["session"]["host_id"], "host");
        let decoded: ActivityProjection = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, projection);
    }

    #[test]
    fn alert_event_round_trips_through_json() {
        let event = SessionAlertEvent {
            event_id: "0".repeat(32),
            session: SessionRef::new("host", "session"),
            route_key: "1".repeat(32),
            phase: SessionActivityPhase::Failed,
            title: "Release checklist".to_owned(),
            host_label: "Studio Mac".to_owned(),
            agent_label: None,
            occurred_at_unix_ms: 7,
        };
        let encoded = serde_json::to_value(&event).expect("serialize");
        assert_eq!(encoded["phase"], "failed");
        let decoded: SessionAlertEvent = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, event);
    }
}
