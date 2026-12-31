//! Activity reconciliation: the single authority that turns the conversation
//! store's derived phase into an [`ActivityProjection`] and transition-only
//! [`SessionAlertEvent`] reminders.
//!
//! The tracker remembers the previously projected state so a shell replaying the
//! same snapshot never raises the same reminder twice and so `started_at` stays
//! stable while one turn moves between `running` and its attention phases.

use crate::app_state::snapshot::{
    ActivityProjection, SessionActivityPhase, SessionAlertEvent, SessionRef, SessionStatus,
};
use crate::app_state::stores::conversation::ActivityInputs;
use crate::app_state::stores::AppState;

/// Upper bound on pending alert events retained in the Shell projection.
///
/// Alerts are oldes-first and trimmed from the front, so the newest reminders
/// always survive and the projection stays bounded.
pub(crate) const MAX_PENDING_ALERTS: usize = 32;

/// Domain separator of the deterministic routing key.
const ROUTE_KEY_DOMAIN: &str = "whalerein/push-route/v1";
/// Domain separator of the deterministic alert event id.
const ALERT_EVENT_DOMAIN: &str = "whalerein/push-event/v1";
/// Length of every truncated SHA-256 hex key/id this module emits.
const TRUNCATED_HEX_LEN: usize = 32;

/// Deterministic opaque routing key for one Host and session.
///
/// `host_identity` is the Host row's `fingerprint` when non-empty and the Host
/// id otherwise. Every device authorized for the Host derives the same key, so
/// the Cloud relay can address a session without a per-device fan-out.
pub(crate) fn route_key(host_identity: &str, session_id: &str) -> String {
    let material = format!("{ROUTE_KEY_DOMAIN}\n{host_identity}\n{session_id}");
    truncated_sha256_hex(&material)
}

/// Public helper for shells indexing local display metadata by Core's opaque
/// routing key: prefers `host_fingerprint` when non-empty and falls back to
/// `host_id`, matching [`AppState::project_activity`].
pub fn session_route_key(host_id: &str, host_fingerprint: &str, session_id: &str) -> String {
    let host_identity = if host_fingerprint.is_empty() {
        host_id
    } else {
        host_fingerprint
    };
    route_key(host_identity, session_id)
}

/// Deterministic identity of one alert transition.
///
/// `sequence` disambiguates two transitions that happen at the same clock tick
/// with the same phase, so an event id is unique within one identity.
fn alert_event_id(
    route_key: &str,
    phase: SessionActivityPhase,
    occurred_at_unix_ms: i64,
    sequence: u64,
) -> String {
    let material = format!(
        "{ALERT_EVENT_DOMAIN}\n{route_key}\n{}\n{occurred_at_unix_ms}\n{sequence}",
        phase.as_str()
    );
    truncated_sha256_hex(&material)
}

fn truncated_sha256_hex(material: &str) -> String {
    crate::util::sha256_hex(material.as_bytes())[..TRUNCATED_HEX_LEN].to_owned()
}

/// Last projected activity state, used to detect transitions.
#[derive(Default)]
pub(crate) struct ActivityTracker {
    /// Session the current projection describes.
    session: Option<SessionRef>,
    /// Phase of the current projection.
    phase: Option<SessionActivityPhase>,
    started_at_unix_ms: i64,
    updated_at_unix_ms: i64,
    pending_count: u32,
    /// `SessionListStore::data_generation()` observed when the tracked session
    /// was last reconciled. Closing the conversation ignores stale session-list
    /// rows (and local UI bumps like `begin_load`/filters) until authoritative
    /// backend row data lands.
    session_list_data_generation: u64,
    /// Monotone sequence that keeps alert event ids unique per identity.
    next_event_sequence: u64,
}

impl ActivityTracker {
    /// Forget the focused session while keeping the pending alert history and
    /// the event sequence.
    pub(crate) fn clear_focus(&mut self) {
        self.session = None;
        self.phase = None;
        self.started_at_unix_ms = 0;
        self.updated_at_unix_ms = 0;
        self.pending_count = 0;
        self.session_list_data_generation = 0;
    }

    /// Drop the focus when its Host was removed from this identity.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| removed_hosts.contains(&session.host_id))
        {
            self.clear_focus();
        }
    }

    /// Reset the whole tracker, including the event sequence, for a new
    /// identity.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

impl AppState {
    /// Project the open conversation's activity and raise transition alerts.
    ///
    /// Called from `Shared::mutate` after every state transition (before the
    /// revision comparison) and from `AppController::snapshot` before reading,
    /// so a read-only shell observes the same projection a transition would
    /// publish.
    pub(crate) fn reconcile_activity(&mut self, now_unix_ms: i64) {
        let open_inputs = self.conversation.session().cloned().and_then(|session| {
            self.conversation
                .activity_inputs()
                .map(|inputs| (session, inputs))
        });

        let Some((session, inputs)) = open_inputs else {
            self.conversation.set_activity(None);
            self.reconcile_tracked_from_session_list(now_unix_ms);
            return;
        };

        let conv_projection = self.project_activity(&session, inputs, now_unix_ms);
        self.conversation
            .set_activity(Some(conv_projection.clone()));

        let keep_running_tracked = self.activity.session.as_ref().is_some_and(|tracked| {
            tracked != &session
                && self
                    .activity
                    .phase
                    .is_some_and(|phase| !phase.is_terminal())
                && inputs.phase.is_terminal()
        });
        if keep_running_tracked {
            self.reconcile_tracked_from_session_list(now_unix_ms);
            return;
        }

        self.commit_tracked_activity(
            session,
            inputs,
            conv_projection,
            self.session_list.data_generation(),
            now_unix_ms,
        );
    }

    /// Continue tracking the previously focused session after the conversation
    /// closes (or while viewing a different, already-terminal conversation),
    /// deriving updates from fresh authoritative `session_list` updates.
    fn reconcile_tracked_from_session_list(&mut self, now_unix_ms: i64) {
        let Some(tracked) = self.activity.session.clone() else {
            self.shell.set_active_activity(None);
            return;
        };
        if self.shell.host(&tracked.host_id).is_none() {
            self.activity.clear_focus();
            self.shell.set_active_activity(None);
            return;
        }

        let current_list_gen = self.session_list.data_generation();
        let previous_phase = self.activity.phase;
        let list_updated = current_list_gen > self.activity.session_list_data_generation;

        let Some(row) = self.session_list.row(&tracked.host_id, &tracked.session_id) else {
            if self.shell.active_activity().is_none() {
                self.activity.clear_focus();
            }
            return;
        };

        if row.archived {
            self.activity.clear_focus();
            self.shell.set_active_activity(None);
            return;
        }

        let derived_inputs = match row.status {
            SessionStatus::NeedsConfirmation => Some(ActivityInputs {
                phase: if previous_phase == Some(SessionActivityPhase::AwaitingQuestion) {
                    SessionActivityPhase::AwaitingQuestion
                } else {
                    SessionActivityPhase::AwaitingApproval
                },
                pending_count: self.activity.pending_count.max(1),
            }),
            SessionStatus::Running => Some(ActivityInputs {
                phase: SessionActivityPhase::Running,
                pending_count: 0,
            }),
            SessionStatus::Queued | SessionStatus::Unread | SessionStatus::Idle => {
                if row.running || self.outbox.has_running_send(&tracked) {
                    Some(ActivityInputs {
                        phase: SessionActivityPhase::Running,
                        pending_count: 0,
                    })
                } else if list_updated {
                    match previous_phase {
                        Some(phase) if phase.is_terminal() => Some(ActivityInputs {
                            phase,
                            pending_count: 0,
                        }),
                        Some(_) => Some(ActivityInputs {
                            phase: SessionActivityPhase::Completed,
                            pending_count: 0,
                        }),
                        None => None,
                    }
                } else {
                    previous_phase.map(|phase| ActivityInputs {
                        phase,
                        pending_count: self.activity.pending_count,
                    })
                }
            }
        };

        let Some(inputs) = derived_inputs else {
            self.activity.clear_focus();
            self.shell.set_active_activity(None);
            return;
        };

        let projection = self.project_activity(&tracked, inputs, now_unix_ms);
        self.commit_tracked_activity(tracked, inputs, projection, current_list_gen, now_unix_ms);
    }

    fn commit_tracked_activity(
        &mut self,
        session: SessionRef,
        inputs: ActivityInputs,
        projection: ActivityProjection,
        session_list_data_generation: u64,
        now_unix_ms: i64,
    ) {
        let started_at_unix_ms = projection.started_at_unix_ms;
        let updated_at_unix_ms = projection.updated_at_unix_ms;
        let same_session = self.activity.session.as_ref() == Some(&session);
        let previous_phase = self.activity.phase;
        let phase_changed = previous_phase != Some(inputs.phase);
        if same_session && previous_phase.is_some() && phase_changed && inputs.phase.raises_alert()
        {
            self.push_session_alert(&projection, now_unix_ms);
        }
        self.shell.set_active_activity(Some(projection));
        self.activity.session = Some(session);
        self.activity.phase = Some(inputs.phase);
        self.activity.started_at_unix_ms = started_at_unix_ms;
        self.activity.updated_at_unix_ms = updated_at_unix_ms;
        self.activity.pending_count = inputs.pending_count;
        self.activity.session_list_data_generation = session_list_data_generation;
    }

    /// Build the projection for one session and phase input, resolving display
    /// labels from the session-list row and the shell Host row.
    fn project_activity(
        &self,
        session: &SessionRef,
        inputs: ActivityInputs,
        now_unix_ms: i64,
    ) -> ActivityProjection {
        let (host_label, host_fingerprint) = match self.shell.host(&session.host_id) {
            Some(host) => {
                let label = if host.display_name.trim().is_empty() {
                    host.host_id.clone()
                } else {
                    host.display_name.clone()
                };
                (label, host.fingerprint.clone())
            }
            None => (session.host_id.clone(), String::new()),
        };
        let (title, workspace_label, agent_label) =
            match self.session_list.row(&session.host_id, &session.session_id) {
                Some(row) => {
                    let title = if row.title.trim().is_empty() {
                        session.session_id.clone()
                    } else {
                        row.title.clone()
                    };
                    (title, row.workspace_name.clone(), row.agent_name.clone())
                }
                None => (session.session_id.clone(), None, None),
            };
        let agent_label = agent_label.or_else(|| self.conversation.agent_name().map(str::to_owned));
        let same_session = self.activity.session.as_ref() == Some(session);
        let previous_phase = self.activity.phase;
        let started_at_unix_ms = if same_session
            && previous_phase.is_some()
            && !(previous_phase.is_some_and(SessionActivityPhase::is_terminal)
                && !inputs.phase.is_terminal())
        {
            self.activity.started_at_unix_ms
        } else {
            now_unix_ms
        };
        let updated_at_unix_ms = if !same_session
            || previous_phase != Some(inputs.phase)
            || self.activity.pending_count != inputs.pending_count
        {
            now_unix_ms
        } else {
            self.activity.updated_at_unix_ms
        };
        ActivityProjection {
            session: session.clone(),
            route_key: session_route_key(&session.host_id, &host_fingerprint, &session.session_id),
            phase: inputs.phase,
            started_at_unix_ms,
            updated_at_unix_ms,
            pending_count: inputs.pending_count,
            title,
            workspace_label,
            host_label,
            agent_label,
        }
    }

    /// Append one reminder and keep the pending list bounded.
    fn push_session_alert(&mut self, projection: &ActivityProjection, now_unix_ms: i64) {
        let sequence = self.activity.next_event_sequence;
        self.activity.next_event_sequence = sequence.wrapping_add(1);
        let event = SessionAlertEvent {
            event_id: alert_event_id(
                &projection.route_key,
                projection.phase,
                now_unix_ms,
                sequence,
            ),
            session: projection.session.clone(),
            route_key: projection.route_key.clone(),
            phase: projection.phase,
            title: projection.title.clone(),
            host_label: projection.host_label.clone(),
            agent_label: projection.agent_label.clone(),
            occurred_at_unix_ms: now_unix_ms,
        };
        let mut alerts = self.shell.session_alerts().to_vec();
        alerts.push(event);
        self.shell.replace_session_alerts(alerts);
    }

    /// Remove one pending reminder. Unknown and empty ids are a safe no-op.
    pub(crate) fn ack_session_alert(&mut self, event_id: &str) -> bool {
        if event_id.is_empty() {
            return false;
        }
        let remaining: Vec<SessionAlertEvent> = {
            let alerts = self.shell.session_alerts();
            if !alerts.iter().any(|alert| alert.event_id == event_id) {
                return false;
            }
            alerts
                .iter()
                .filter(|alert| alert.event_id != event_id)
                .cloned()
                .collect()
        };
        self.shell.replace_session_alerts(remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{HostInfo, SessionList, SessionSummary};
    use crate::app_state::backend::ShellStatus;

    fn summary(id: &str, title: &str, workspace: &str) -> SessionSummary {
        SessionSummary {
            session_id: id.to_owned(),
            title: title.to_owned(),
            cwd: workspace.to_owned(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: "local".to_owned(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: "agent-1".to_owned(),
            needs_confirmation: false,
        }
    }

    fn host(host_id: &str, display_name: &str, fingerprint: &str) -> HostInfo {
        HostInfo {
            host_id: host_id.to_owned(),
            display_name: display_name.to_owned(),
            agent_count: 1,
            connected_clients: 1,
            summary_observed_at_unix_ms: 0,
            summary_stale: false,
            online: true,
            protocol_version: 0,
            fingerprint: fingerprint.to_owned(),
        }
    }

    fn seeded() -> AppState {
        let mut state = AppState::default();
        state.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![host("host-1", "Studio Mac", "fingerprint-1")],
            ..ShellStatus::default()
        });
        let load = state.session_list.begin_load("host-1");
        state.session_list.apply_page(
            load,
            "host-1",
            &SessionList {
                sessions: vec![summary("session-1", "Release checklist", "/work/whalerein")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        let session = SessionRef::new("host-1", "session-1");
        state.conversation.open(&session);
        state.conversation.apply_capabilities(None, true);
        state.conversation.mark_ready();
        state
    }

    #[test]
    fn route_key_is_deterministic_truncated_and_domain_separated() {
        let first = route_key("fingerprint-1", "session-1");
        assert_eq!(first, route_key("fingerprint-1", "session-1"));
        assert_eq!(first.len(), 32);
        assert!(first
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(first, route_key("fingerprint-2", "session-1"));
        assert_ne!(first, route_key("fingerprint-1", "session-2"));
        // Pin the cross-service wire value independently of the production
        // hash helper so a domain or encoding change cannot move both sides.
        assert_eq!(first, "103b8f7a2dc1b6c43884f9ae59161c78");
    }

    #[test]
    fn alert_event_ids_are_unique_per_transition() {
        let route = route_key("fingerprint-1", "session-1");
        let first = alert_event_id(&route, SessionActivityPhase::Completed, 10, 0);
        assert_eq!(first.len(), 32);
        assert_eq!(
            first,
            alert_event_id(&route, SessionActivityPhase::Completed, 10, 0)
        );
        assert_ne!(
            first,
            alert_event_id(&route, SessionActivityPhase::Completed, 10, 1)
        );
        assert_ne!(
            first,
            alert_event_id(&route, SessionActivityPhase::Failed, 10, 0)
        );
        assert_ne!(
            first,
            alert_event_id(&route, SessionActivityPhase::Completed, 11, 0)
        );
    }

    #[test]
    fn reconcile_projects_running_with_labels_and_identity_fallback() {
        let mut state = seeded();
        state.reconcile_activity(1_000);
        let activity = state.conversation.activity().expect("activity");
        assert_eq!(activity.phase, SessionActivityPhase::Running);
        assert_eq!(activity.title, "Release checklist");
        assert_eq!(activity.workspace_label.as_deref(), Some("whalerein"));
        assert_eq!(activity.host_label, "Studio Mac");
        assert_eq!(activity.route_key, route_key("fingerprint-1", "session-1"));
        assert_eq!(activity.started_at_unix_ms, 1_000);
        assert_eq!(activity.updated_at_unix_ms, 1_000);
        assert_eq!(activity.pending_count, 0);
        assert!(state.conversation.snapshot().activity.is_some());
        assert!(state.shell.session_alerts().is_empty());

        // An empty fingerprint falls back to the Host id as the identity.
        let mut fallback = AppState::default();
        fallback.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![host("host-9", "Host Nine", "")],
            ..ShellStatus::default()
        });
        let session = SessionRef::new("host-9", "session-9");
        fallback.conversation.open(&session);
        fallback.conversation.apply_capabilities(None, true);
        fallback.conversation.mark_ready();
        fallback.reconcile_activity(5);
        let activity = fallback
            .conversation
            .snapshot()
            .activity
            .expect("fallback activity");
        assert_eq!(activity.route_key, route_key("host-9", "session-9"));
        assert_eq!(activity.host_label, "Host Nine");
        // No session-list row: the session id is the display fallback.
        assert_eq!(activity.title, "session-9");
        assert_eq!(activity.workspace_label, None);
    }

    #[test]
    fn blank_display_names_fall_back_to_ids_and_the_agent_name_falls_back_to_the_conversation() {
        let mut state = AppState::default();
        state.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![host("host-9", "", "fp-9")],
            ..ShellStatus::default()
        });
        let load = state.session_list.begin_load("host-9");
        state.session_list.apply_page(
            load,
            "host-9",
            &SessionList {
                sessions: vec![summary("session-9", "", "")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        let session = SessionRef::new("host-9", "session-9");
        state.conversation.open(&session);
        state.conversation.set_agent_name(Some("DSH".to_owned()));
        state.conversation.apply_capabilities(None, true);
        state.conversation.mark_ready();
        state.reconcile_activity(7);
        let activity = state.conversation.snapshot().activity.expect("activity");
        assert_eq!(activity.title, "session-9");
        assert_eq!(activity.host_label, "host-9");
        assert_eq!(activity.workspace_label, None);
        assert_eq!(activity.agent_label.as_deref(), Some("DSH"));
    }

    #[test]
    fn reconcile_without_an_open_ready_conversation_clears_the_projection() {
        let mut state = AppState::default();
        state.reconcile_activity(1);
        assert!(state.conversation.activity().is_none());

        let mut state = seeded();
        state.reconcile_activity(10);
        assert!(state.conversation.activity().is_some());
        state.conversation.close();
        state.reconcile_activity(20);
        assert!(state.conversation.activity().is_none());
        assert!(state.shell.session_alerts().is_empty());
    }

    #[test]
    fn started_at_is_stable_across_attention_phases_and_resets_on_session_switch() {
        let mut state = seeded();
        state.reconcile_activity(100);
        assert_eq!(
            state
                .conversation
                .activity()
                .expect("activity")
                .started_at_unix_ms,
            100
        );

        // Running -> awaiting approval keeps the original start.
        let approval = crate::api::ApprovalInfo {
            approval_id: "approval-1".to_owned(),
            session_id: "session-1".to_owned(),
            tool_name: "shell".to_owned(),
            call_id: "call-1".to_owned(),
            reason: "run".to_owned(),
            digest: vec![1; 32],
            version: 1,
            expires_at_unix_ms: i64::MAX,
            state: "APPROVAL_STATE_PENDING".to_owned(),
            decision: String::new(),
            instance_id: "agent-1".to_owned(),
            review_action: "ls".to_owned(),
            review_target: "dir".to_owned(),
            review_impact: "read".to_owned(),
            review_availability: "complete".to_owned(),
        };
        state.conversation.seed_approvals(vec![approval]);
        state.reconcile_activity(200);
        let activity = state.conversation.activity().expect("activity");
        assert_eq!(activity.phase, SessionActivityPhase::AwaitingApproval);
        assert_eq!(activity.pending_count, 1);
        assert_eq!(activity.started_at_unix_ms, 100);
        assert_eq!(activity.updated_at_unix_ms, 200);

        // An unchanged reconcile keeps `updated_at` fixed.
        state.reconcile_activity(300);
        assert_eq!(
            state
                .conversation
                .activity()
                .expect("activity")
                .updated_at_unix_ms,
            200
        );

        // Opening another session starts a fresh activation.
        let other = SessionRef::new("host-1", "session-2");
        state.conversation.open(&other);
        state.conversation.apply_capabilities(None, true);
        state.conversation.mark_ready();
        state.reconcile_activity(400);
        let activity = state.conversation.activity().expect("switched activity");
        assert_eq!(activity.session, other);
        assert_eq!(activity.started_at_unix_ms, 400);
        assert_eq!(activity.updated_at_unix_ms, 400);
    }

    #[test]
    fn leaving_a_terminal_phase_restarts_the_activation() {
        let mut state = seeded();
        state.reconcile_activity(100);
        state.conversation.apply_capabilities(None, false);
        state
            .conversation
            .seed_last_turn_phase(Some(SessionActivityPhase::Completed));
        state.reconcile_activity(200);
        assert_eq!(
            state.conversation.activity().expect("completed").phase,
            SessionActivityPhase::Completed
        );
        // Completed keeps the turn start even though the phase changed.
        assert_eq!(
            state
                .conversation
                .activity()
                .expect("completed")
                .started_at_unix_ms,
            100
        );

        // A new turn leaves the terminal phase and restarts the activation.
        let _ = state.conversation.begin_send(
            "next",
            250,
            crate::app_state::snapshot::AppDeliveryChoice::Send,
        );
        state.reconcile_activity(300);
        let activity = state.conversation.activity().expect("running again");
        assert_eq!(activity.phase, SessionActivityPhase::Running);
        assert_eq!(activity.started_at_unix_ms, 300);
    }

    #[test]
    fn alerts_are_raised_only_on_transitions_and_acked_by_id() {
        let mut state = seeded();
        state.reconcile_activity(100);
        // Initial focus never raises an alert.
        assert!(state.shell.session_alerts().is_empty());

        state.conversation.apply_capabilities(None, false);
        state
            .conversation
            .seed_last_turn_phase(Some(SessionActivityPhase::Failed));
        state.reconcile_activity(200);
        let alerts = state.shell.session_alerts();
        assert_eq!(alerts.len(), 1);
        let alert = &alerts[0];
        assert_eq!(alert.phase, SessionActivityPhase::Failed);
        assert_eq!(alert.session, SessionRef::new("host-1", "session-1"));
        assert_eq!(alert.title, "Release checklist");
        assert_eq!(alert.host_label, "Studio Mac");
        assert_eq!(alert.occurred_at_unix_ms, 200);
        assert_eq!(alert.event_id.len(), 32);
        assert_eq!(
            alert.route_key,
            state.conversation.activity().expect("activity").route_key
        );
        let event_id = alert.event_id.clone();

        // Replaying the same phase raises nothing new.
        state.reconcile_activity(300);
        assert_eq!(state.shell.session_alerts().len(), 1);

        // Unknown and empty ids are safe no-ops.
        assert!(!state.ack_session_alert("missing"));
        assert!(!state.ack_session_alert(""));
        assert_eq!(state.shell.session_alerts().len(), 1);

        // The real id acknowledges exactly one event.
        assert!(state.ack_session_alert(&event_id));
        assert!(state.shell.session_alerts().is_empty());
        assert!(!state.ack_session_alert(&event_id));
    }

    #[test]
    fn a_session_switch_does_not_raise_an_alert() {
        let mut state = seeded();
        state.reconcile_activity(100);
        let other = SessionRef::new("host-1", "session-2");
        state.conversation.open(&other);
        state.conversation.apply_capabilities(None, false);
        state
            .conversation
            .seed_last_turn_phase(Some(SessionActivityPhase::Completed));
        state.conversation.mark_ready();
        state.reconcile_activity(200);
        assert_eq!(
            state.conversation.activity().expect("activity").phase,
            SessionActivityPhase::Completed
        );
        assert!(
            state.shell.session_alerts().is_empty(),
            "a brand-new focus is not a transition and must not alert"
        );
    }

    #[test]
    fn pending_alerts_are_bounded_to_the_newest_entries() {
        let mut state = seeded();
        state.reconcile_activity(1);
        state.conversation.apply_capabilities(None, false);
        for index in 0..(MAX_PENDING_ALERTS + 5) {
            let phase = if index % 2 == 0 {
                SessionActivityPhase::Completed
            } else {
                SessionActivityPhase::Failed
            };
            state.conversation.seed_last_turn_phase(Some(phase));
            state.reconcile_activity(100 + index as i64);
        }
        let alerts = state.shell.session_alerts();
        assert_eq!(alerts.len(), MAX_PENDING_ALERTS);
        // Oldest-first append with front trimming keeps the newest events.
        let newest = alerts.last().expect("newest");
        assert_eq!(
            newest.occurred_at_unix_ms,
            100 + (MAX_PENDING_ALERTS + 4) as i64
        );
        assert!(alerts
            .windows(2)
            .all(|pair| pair[0].occurred_at_unix_ms <= pair[1].occurred_at_unix_ms));
    }

    #[test]
    fn identity_reset_clears_tracker_and_alerts() {
        let mut state = seeded();
        state.reconcile_activity(1);
        state.conversation.apply_capabilities(None, false);
        state
            .conversation
            .seed_last_turn_phase(Some(SessionActivityPhase::Failed));
        state.reconcile_activity(2);
        assert_eq!(state.shell.session_alerts().len(), 1);

        state.reset_identity();
        assert!(state.shell.session_alerts().is_empty());
        assert!(state.conversation.activity().is_none());
        assert!(state.activity.session.is_none());
        assert!(state.activity.phase.is_none());
        state.reconcile_activity(3);
        assert!(state.shell.session_alerts().is_empty());
    }

    #[test]
    fn host_removal_drops_only_that_hosts_alerts_and_focus() {
        let mut state = seeded();
        state.reconcile_activity(1);
        state.conversation.apply_capabilities(None, false);
        state
            .conversation
            .seed_last_turn_phase(Some(SessionActivityPhase::Failed));
        state.reconcile_activity(2);
        let existing = state.shell.session_alerts()[0].clone();
        let mut other = existing.clone();
        other.session = SessionRef::new("host-2", "session-2");
        other.event_id = "f".repeat(32);
        let mut alerts = state.shell.session_alerts().to_vec();
        alerts.push(other);
        state.shell.replace_session_alerts(alerts);
        assert_eq!(state.shell.session_alerts().len(), 2);

        // Removing another Host keeps the focused projection and its alert.
        state.clear_hosts_from_stores(&["host-2".to_owned()]);
        assert_eq!(state.shell.session_alerts().len(), 1);
        assert_eq!(state.shell.session_alerts()[0].event_id, existing.event_id);
        assert!(state.conversation.activity().is_some());

        // Removing the focused session's Host clears both the focus and alert.
        state.clear_hosts_from_stores(&["host-1".to_owned()]);
        assert!(state.shell.session_alerts().is_empty());
        assert!(state.conversation.activity().is_none());
        assert!(state.conversation.session().is_none());
    }

    #[test]
    fn tracker_clear_focus_keeps_the_event_sequence() {
        let mut tracker = ActivityTracker {
            session: Some(SessionRef::new("host", "session")),
            phase: Some(SessionActivityPhase::Running),
            started_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            pending_count: 3,
            session_list_data_generation: 4,
            next_event_sequence: 9,
        };
        tracker.clear_focus();
        assert!(tracker.session.is_none());
        assert!(tracker.phase.is_none());
        assert_eq!(tracker.started_at_unix_ms, 0);
        assert_eq!(tracker.updated_at_unix_ms, 0);
        assert_eq!(tracker.pending_count, 0);
        assert_eq!(tracker.session_list_data_generation, 0);
        assert_eq!(tracker.next_event_sequence, 9);
        tracker.reset();
        assert_eq!(tracker.next_event_sequence, 0);
    }

    #[test]
    fn clear_hosts_ignores_unrelated_ids() {
        let mut tracker = ActivityTracker {
            session: Some(SessionRef::new("host", "session")),
            phase: Some(SessionActivityPhase::Running),
            started_at_unix_ms: 1,
            updated_at_unix_ms: 1,
            pending_count: 0,
            session_list_data_generation: 0,
            next_event_sequence: 0,
        };
        tracker.clear_hosts(&["other".to_owned()]);
        assert!(tracker.session.is_some());
        tracker.clear_hosts(&["host".to_owned()]);
        assert!(tracker.session.is_none());
    }

    #[test]
    fn active_activity_survives_conversation_close_and_completes_from_session_list() {
        let mut state = seeded();
        state.reconcile_activity(100);
        assert_eq!(
            state.shell.active_activity().expect("shell activity").phase,
            SessionActivityPhase::Running
        );

        // Closing the conversation clears `conversation.activity`, but keeps
        // tracking the running session without raising a false alert while
        // the session list has not updated yet.
        state.conversation.close();
        state.reconcile_activity(200);
        assert!(state.conversation.activity().is_none());
        let carried = state
            .shell
            .active_activity()
            .expect("carried shell activity");
        assert_eq!(carried.phase, SessionActivityPhase::Running);
        assert_eq!(carried.started_at_unix_ms, 100);
        assert!(state.shell.session_alerts().is_empty());

        // Local UI bumps (such as starting a refresh via `begin_load`) must
        // not falsely mark the running session as completed before backend
        // data actually arrives.
        let load = state.session_list.begin_load("host-1");
        state.reconcile_activity(250);
        assert_eq!(
            state
                .shell
                .active_activity()
                .expect("still running while loading")
                .phase,
            SessionActivityPhase::Running
        );
        assert!(state.shell.session_alerts().is_empty());

        // A fresh session-list page showing the session is no longer running
        // transitions `active_activity` to Completed and raises one alert.
        state.session_list.apply_page(
            load,
            "host-1",
            &SessionList {
                sessions: vec![summary("session-1", "Release checklist", "/work/whalerein")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        state.reconcile_activity(300);
        let finished = state
            .shell
            .active_activity()
            .expect("completed shell activity");
        assert_eq!(finished.phase, SessionActivityPhase::Completed);
        assert_eq!(finished.started_at_unix_ms, 100);
        assert_eq!(finished.updated_at_unix_ms, 300);
        assert_eq!(state.shell.session_alerts().len(), 1);
        assert_eq!(
            state.shell.session_alerts()[0].phase,
            SessionActivityPhase::Completed
        );
    }

    #[test]
    fn failed_session_list_refresh_does_not_complete_tracked_activity() {
        let mut state = seeded();
        state.reconcile_activity(100);
        state.conversation.close();
        state.reconcile_activity(200);
        assert_eq!(
            state
                .shell
                .active_activity()
                .expect("carried activity")
                .phase,
            SessionActivityPhase::Running
        );

        // A failed refresh keeps the previous rows and reports an error, but it
        // is not authoritative row data: it must not complete the tracked turn.
        let load = state.session_list.begin_load("host-1");
        state.session_list.fail(
            load,
            crate::app_state::error::AppError::from_code("host_offline"),
        );
        state.reconcile_activity(250);
        let carried = state.shell.active_activity().expect("still running");
        assert_eq!(carried.phase, SessionActivityPhase::Running);
        assert_eq!(carried.started_at_unix_ms, 100);
        assert!(state.shell.session_alerts().is_empty());

        // A later authoritative page settles the same turn exactly once.
        let load = state.session_list.begin_load("host-1");
        state.session_list.apply_page(
            load,
            "host-1",
            &SessionList {
                sessions: vec![summary("session-1", "Release checklist", "/work/whalerein")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        state.reconcile_activity(300);
        let finished = state
            .shell
            .active_activity()
            .expect("completed shell activity");
        assert_eq!(finished.phase, SessionActivityPhase::Completed);
        assert_eq!(finished.started_at_unix_ms, 100);
        assert_eq!(finished.updated_at_unix_ms, 300);
        assert_eq!(state.shell.session_alerts().len(), 1);
        assert_eq!(
            state.shell.session_alerts()[0].phase,
            SessionActivityPhase::Completed
        );
    }

    #[test]
    fn opening_an_already_finished_session_does_not_clobber_running_shell_activity() {
        let mut state = seeded();
        state.reconcile_activity(100);
        assert_eq!(
            state
                .shell
                .active_activity()
                .expect("running")
                .session
                .session_id,
            "session-1"
        );

        let other = SessionRef::new("host-1", "session-2");
        state.conversation.open(&other);
        state.conversation.apply_capabilities(None, false);
        state
            .conversation
            .seed_last_turn_phase(Some(SessionActivityPhase::Completed));
        state.conversation.mark_ready();
        state.reconcile_activity(200);

        // Conversation projection shows session-2, while shell active_activity
        // keeps tracking running session-1.
        assert_eq!(
            state
                .conversation
                .activity()
                .expect("conv activity")
                .session
                .session_id,
            "session-2"
        );
        let shell_activity = state.shell.active_activity().expect("shell activity");
        assert_eq!(shell_activity.session.session_id, "session-1");
        assert_eq!(shell_activity.phase, SessionActivityPhase::Running);
    }
}
