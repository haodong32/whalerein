//! JSON-described fixtures for the iOS Debug/UI harness.
//!
//! The Swift fixture catalog keeps its product-shaped data; this module turns
//! that data into the same `ScenarioBackend` production scenarios use, so
//! fixture-driven conversations run through `AppController`. Only data crosses
//! the boundary, never policy.

use std::collections::HashMap;
use std::sync::Arc;

use crate::api::{
    ApprovalInfo, HostInfo, ModelCatalog, PendingQueue, PendingQueueBlock, PendingQueueItem,
    QuestionBatchInfo, SessionCapabilities, SessionModel, SessionSummary,
};
use crate::conversation::{
    content_block, ContentBlock, ConversationMessage, MessageRole, ToolActivity, ToolActivityId,
    ToolOutcome, ToolState,
};
use serde::Deserialize;

use crate::app_state::backend::{AttachmentDescriptor, RetainedOperation, RetainedOperations};
use crate::app_state::controller::{AppController, Clock, FixedClock};
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::scenario::{
    scenario_cloud_account, scenario_pairing_prompt, Scenario, ScenarioBackend,
};
use crate::app_state::snapshot::{CloudDirectoryHostEntry, CloudSnapshot};

/// One text message supplied by a fixture.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureMessage {
    pub id: String,
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub tool: Option<FixtureTool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FixtureTool {
    pub name: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub state: String,
}

/// One queued prompt supplied by a fixture.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureQueueItem {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub placement: String,
    #[serde(default)]
    pub actions: Vec<String>,
}

/// One retained operation supplied by a fixture.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureOperation {
    pub operation_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub status: String,
}

impl FixtureOperation {
    fn into_retained(self) -> RetainedOperation {
        RetainedOperation {
            operation_id: self.operation_id,
            kind: if self.kind.is_empty() {
                "control".to_owned()
            } else {
                self.kind
            },
            host_id: self.host_id,
            session_id: self.session_id,
            status: if self.status.is_empty() {
                "submitted".to_owned()
            } else {
                self.status
            },
            receipt: None,
        }
    }
}

/// One attachment descriptor supplied by a fixture. Fixtures use this for
/// references that are outside the committed window the transcript seeds.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureAttachmentDescriptor {
    pub attachment_ref: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default = "default_true")]
    pub available: bool,
}

fn default_true() -> bool {
    true
}

/// One confirmed pairing prompt supplied by a fixture.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FixturePairingPrompt {
    /// Confirmed Host. Defaults to the fixture Host.
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub access_url: String,
    /// Hex fingerprint. A valid value is normalized; an invalid one would be
    /// rejected by Core's handshake, so the fixture keeps it verbatim.
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub fingerprint_display: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub os_family: String,
}

impl FixturePairingPrompt {
    fn into_prompt(self, default_host: &str) -> crate::api::PairingPrompt {
        let fallback = scenario_pairing_prompt(default_host);
        let fingerprint = if self.fingerprint.is_empty() {
            fallback.fingerprint
        } else {
            crate::util::normalize_fingerprint(&self.fingerprint)
        };
        crate::api::PairingPrompt {
            host_id: self.host_id.unwrap_or_else(|| default_host.to_owned()),
            access_url: if self.access_url.is_empty() {
                fallback.access_url
            } else {
                self.access_url
            },
            fingerprint_display: if self.fingerprint_display.is_empty() {
                crate::util::format_fingerprint(&fingerprint)
            } else {
                self.fingerprint_display
            },
            fingerprint,
            display_name: self.display_name,
            os_family: self.os_family,
        }
    }
}

/// One conversation fixture. Every field is data only; the backend owns the
/// transition rules.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureSpec {
    pub host_id: String,
    #[serde(default)]
    pub host_display_name: String,
    #[serde(default)]
    pub sessions: Vec<SessionSummary>,
    pub active_session: String,
    #[serde(default)]
    pub conversation: Vec<FixtureMessage>,
    #[serde(default)]
    pub queue: Vec<FixtureQueueItem>,
    #[serde(default)]
    pub approval: Option<ApprovalInfo>,
    #[serde(default)]
    pub question: Option<QuestionBatchInfo>,
    #[serde(default)]
    pub capabilities: Option<SessionCapabilities>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub now_unix_ms: i64,
    #[serde(default)]
    pub echo_user: bool,
    #[serde(default)]
    pub reply_text: Option<String>,
    #[serde(default)]
    pub stream_text: Option<String>,
    #[serde(default)]
    pub send_uncertain: bool,
    #[serde(default)]
    pub send_rejected: bool,
    #[serde(default)]
    pub short_history: bool,
    #[serde(default)]
    pub paged_history: bool,
    #[serde(default)]
    pub approval_changed_once: bool,
    #[serde(default)]
    pub delay_question_removal: bool,
    #[serde(default)]
    pub stream_on_open: bool,
    #[serde(default)]
    pub watch_ended_on_open: bool,
    #[serde(default)]
    pub run_after_send: bool,
    #[serde(default)]
    pub cached_history: bool,
    /// Leave the online history read pending so a fixture can render the
    /// cached transcript while the page is still aligning (`Syncing`).
    #[serde(default)]
    pub history_pending: bool,
    #[serde(default)]
    pub recover_read_fails_once: bool,
    #[serde(default)]
    pub draft_text: Option<String>,
    #[serde(default)]
    pub host_connection_state: Option<String>,
    #[serde(default)]
    pub host_connection_code: Option<String>,
    /// Ambiguous sends listed in the shell recovery inventory.
    #[serde(default)]
    pub retained_operations: Vec<FixtureOperation>,
    /// Durable control commands and an unconsumed Standalone pairing FINISH.
    #[serde(default)]
    pub pending_operations: Vec<FixtureOperation>,
    /// Attachment metadata for references outside the seeded transcript.
    #[serde(default)]
    pub attachment_descriptors: Vec<FixtureAttachmentDescriptor>,
    /// Seed a verified Cloud account with the fixture's current app session.
    #[serde(default)]
    pub cloud_signed_in: bool,
    /// The fixture Host reports the device as revoked when sessions load.
    #[serde(default)]
    pub session_list_revoked: bool,
    /// The fixture Host reports the device as revoked when history is observed.
    #[serde(default)]
    pub session_history_revoked: bool,
    /// The fixture Host reports the device as revoked when session details load.
    #[serde(default)]
    pub session_details_revoked: bool,
    /// The fixture Host reports the device as revoked when a draft is loaded.
    #[serde(default)]
    pub draft_revoked: bool,
    /// The fixture Host reports the device as revoked when Cloud sign-in is cancelled.
    #[serde(default)]
    pub cloud_auth_cancel_revoked: bool,
    /// The fixture Host reports the device as revoked when reading the Cloud directory.
    #[serde(default)]
    pub cloud_directory_revoked: bool,
    /// The fixture Host reports the device as revoked when creating a session.
    #[serde(default)]
    pub create_revoked: bool,
    /// The fixture Host reports the device as revoked when selecting a default host.
    #[serde(default)]
    pub default_host_revoked: bool,
    /// The fixture Host reports the device as revoked when revoking the device.
    #[serde(default)]
    pub revoke_device_revoked: bool,
    /// The fixture Host reports the device as revoked when loading the shell.
    #[serde(default)]
    pub shell_revoked: bool,
    /// The fixture Host reports the device as revoked when loading diagnostics.
    #[serde(default)]
    pub diagnostics_revoked: bool,
    /// The fixture Host reports the device as revoked when starting the host monitor.
    #[serde(default)]
    pub host_monitor_revoked: bool,
    /// The fixture Host reports the device as revoked when accepting a send.
    #[serde(default)]
    pub send_revoked: bool,
    /// The local forget-device operation fails.
    #[serde(default)]
    pub forget_device_failure: bool,
    /// Cloud computer directory, when the fixture seeds a signed-in account.
    #[serde(default)]
    pub cloud_directory: Vec<CloudDirectoryHostEntry>,
    /// Confirmed prompt for a fixture pairing attempt. Defaults to the fixture
    /// Host with a deterministic fingerprint.
    #[serde(default)]
    pub pairing_prompt: Option<FixturePairingPrompt>,
    /// Fail the pairing attempt before a prompt is published.
    #[serde(default)]
    pub pairing_fails: bool,
    /// The fixture Host reports the device as revoked while pairing.
    #[serde(default)]
    pub pairing_revoked: bool,
    /// Never publish a pairing prompt, exercising the prompt window.
    #[serde(default)]
    pub pairing_silent: bool,
}

impl FixtureSpec {
    fn message_role(value: &str) -> MessageRole {
        match value.to_ascii_lowercase().as_str() {
            "user" => MessageRole::User,
            "assistant" => MessageRole::Assistant,
            "tool" => MessageRole::Tool,
            "notice" => MessageRole::Notice,
            "context" | "system" => MessageRole::Context,
            _ => MessageRole::Unspecified,
        }
    }

    fn conversation(&self) -> Vec<ConversationMessage> {
        self.conversation
            .iter()
            .map(|message| ConversationMessage {
                message_id: message.id.clone(),
                role: Self::message_role(&message.role),
                blocks: if let Some(tool) = &message.tool {
                    let state = match tool.state.as_str() {
                        "running" => ToolState::Running,
                        "failed" => ToolState::Failed,
                        "interrupted" => ToolState::Interrupted,
                        _ => ToolState::Succeeded,
                    };
                    vec![ContentBlock {
                        block_id: format!("{}-block-0", message.id),
                        content: Some(content_block::Content::ToolActivity(ToolActivity {
                            id: ToolActivityId {
                                call_id: format!("call-{}", message.id),
                            },
                            name: tool.name.clone(),
                            summary: Some(if tool.summary.is_empty() {
                                message.text.clone()
                            } else {
                                tool.summary.clone()
                            }),
                            order: 0,
                            state,
                            stages: Vec::new(),
                            progress: None,
                            failure_code: None,
                            result: Vec::new(),
                            outcome: if state == ToolState::Failed {
                                ToolOutcome::Failed
                            } else {
                                ToolOutcome::Succeeded
                            },
                            attempt: None,
                            call_missing: false,
                            questions: Vec::new(),
                        })),
                    }]
                } else {
                    vec![ContentBlock {
                        block_id: format!("{}-text", message.id),
                        content: Some(content_block::Content::Text(content_block::TextContent {
                            text: message.text.clone(),
                        })),
                    }]
                },
                authored_at_unix_ms: message.at,
                delivery_id: None,
            })
            .collect()
    }

    fn default_capabilities(&self) -> SessionCapabilities {
        SessionCapabilities {
            history: true,
            resumable_history: true,
            live_text: true,
            interrupt: true,
            approvals: true,
            live_reasoning: true,
            tool_activity: true,
            conversation_notices: true,
            attachments: true,
            history_page: true,
            history_exact: true,
            send_followup: true,
            delivery_modes: vec![
                "start_if_idle".to_owned(),
                "enqueue_after_run".to_owned(),
                "steer".to_owned(),
            ],
            model_selection: true,
            model_catalog: true,
            model_read: true,
            pending_queue_read: true,
            pending_queue_edit: true,
            pending_queue_remove: true,
            pending_queue_steer: true,
            questions_read: true,
            questions_answer_open: true,
            questions_answer_continued: true,
            session_fork: true,
            session_create: true,
        }
    }

    fn into_scenario(self) -> Scenario {
        let now = if self.now_unix_ms > 0 {
            self.now_unix_ms
        } else {
            crate::app_state::controller::SystemClock.now_unix_ms()
        };
        let host = HostInfo {
            host_id: self.host_id.clone(),
            display_name: if self.host_display_name.is_empty() {
                self.host_id.clone()
            } else {
                self.host_display_name.clone()
            },
            agent_count: 1,
            connected_clients: 1,
            summary_observed_at_unix_ms: now,
            summary_stale: false,
            online: true,
            protocol_version: whalerein_proto::PROTOCOL_VERSION,
            fingerprint: "fixture".to_owned(),
        };
        let id: &'static str = Box::leak(format!("fixture-{}", self.host_id).into_boxed_str());
        let description: &'static str = "iOS fixture catalog";
        let session = self.active_session.clone();
        let sessions = self.sessions.clone();
        let messages = self.conversation();
        let host_id = self.host_id.clone();
        let mut capabilities = HashMap::new();
        capabilities.insert(
            session.clone(),
            self.capabilities
                .clone()
                .unwrap_or_else(|| self.default_capabilities()),
        );
        Scenario {
            id,
            description,
            shell: crate::app_state::backend::ShellStatus {
                paired: true,
                signed_in: false,
                hosts: vec![host],
                recovery: Vec::new(),
                service: if self.cloud_signed_in {
                    "whalerein_cloud".to_owned()
                } else {
                    "standalone".to_owned()
                },
                device_access: "ready".to_owned(),
                access_origin: if self.cloud_signed_in {
                    None
                } else {
                    Some("https://access.standalone.test/".to_owned())
                },
                cloud: if self.cloud_signed_in {
                    CloudSnapshot {
                        account: Some(scenario_cloud_account()),
                        current_session_id: Some("session-fixture".to_owned()),
                        directory: self.cloud_directory.clone(),
                        // Seeded fixture data is an authoritative, completed
                        // directory read, so the shell may act on it.
                        directory_fresh: true,
                        ..CloudSnapshot::default()
                    }
                } else {
                    CloudSnapshot::default()
                },
                ..crate::app_state::backend::ShellStatus::default()
            },
            host_id,
            sessions,
            capabilities,
            catalog: ModelCatalog {
                default_selection: None,
                groups: Vec::new(),
                failures: Vec::new(),
                effect_scope: "session".to_owned(),
                complete: true,
            },
            session_model: SessionModel {
                pending: None,
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: None,
                pending_known: true,
            },
            history: messages,
            queue: PendingQueue {
                session_id: session.clone(),
                available: true,
                running: self.running,
                items: self
                    .queue
                    .iter()
                    .map(|item| PendingQueueItem {
                        item_id: item.id.clone(),
                        placement: if item.placement.is_empty() {
                            "queued".to_owned()
                        } else {
                            item.placement.clone()
                        },
                        delivery_id: None,
                        blocks: vec![PendingQueueBlock::Text {
                            text: item.text.clone(),
                        }],
                        actions: item.actions.clone(),
                    })
                    .collect(),
            },
            approvals: self.approval.into_iter().collect(),
            questions: self.question.into_iter().collect(),
            active_session: Some(session),
            running: self.running,
            last_turn_phase: None,
            now_unix_ms: now,
            diagnostics_summary: String::new(),
            retained_operations: RetainedOperations {
                retained: self
                    .retained_operations
                    .into_iter()
                    .map(FixtureOperation::into_retained)
                    .collect(),
                pending: self
                    .pending_operations
                    .into_iter()
                    .map(FixtureOperation::into_retained)
                    .collect(),
            },
            attachment_descriptors: self
                .attachment_descriptors
                .into_iter()
                .map(|descriptor| {
                    (
                        descriptor.attachment_ref,
                        AttachmentDescriptor {
                            name: descriptor.name,
                            media_type: descriptor.media_type,
                            size: descriptor.size,
                            available: descriptor.available,
                        },
                    )
                })
                .collect(),
            materialize_attachments: false,
            remote_fs: None,
            remote_browser: None,
            composer_commands: Vec::new(),
            completion: None,
            draft_text: None,
            draft_remote_refs: Vec::new(),
            draft_local_uploads: Vec::new(),
            draft_active_skill: None,
        }
    }
}

/// Maximum accepted fixture document size in UTF-8 bytes.
pub(crate) const MAX_FIXTURE_BYTES: usize = 1024 * 1024;

impl AppController {
    /// Build a controller from one JSON fixture. The backend is the same
    /// deterministic scenario backend used by Rust scenarios and the CLI.
    pub fn for_fixture(json: &str) -> AppResult<Self> {
        // The public FFI constructor receives this document from the platform
        // fixture catalog / agent path. Reject an empty or oversized document
        // and classify malformed JSON as caller input: a shell must show
        // invalid_argument (fix_input), never retry it as an internal error.
        if json.is_empty() || json.len() > MAX_FIXTURE_BYTES {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let spec: FixtureSpec =
            serde_json::from_str(json).map_err(|_| AppError::new(ErrorCode::InvalidInput))?;
        let behavior = crate::app_state::scenario::ScenarioBehavior {
            echo_user: spec.echo_user,
            reply_text: spec.reply_text.clone(),
            stream_text: spec.stream_text.clone(),
            send_uncertain: spec.send_uncertain,
            send_rejected: spec.send_rejected,
            send_quota_blocked: false,
            quota_retry_after_ms: None,
            short_history: spec.short_history,
            paged_history: spec.paged_history,
            approval_changed_once: spec.approval_changed_once,
            approval_conflict_empty: false,
            approval_command: None,
            question_command: None,
            queue_command: None,
            model_selection_command: None,
            interrupt_command: None,
            delay_question_removal: spec.delay_question_removal,
            stream_on_open: spec.stream_on_open,
            watch_ended_on_open: spec.watch_ended_on_open,
            run_after_send: spec.run_after_send,
            cached_history: spec.cached_history,
            history_pending: spec.history_pending,
            recover_read_fails_once: spec.recover_read_fails_once,
            draft_text: spec.draft_text.clone(),
            host_connection_state: spec.host_connection_state.clone(),
            host_connection_code: spec.host_connection_code.clone(),
            cloud_failure: false,
            cloud_unauthorized: false,
            session_list_revoked: spec.session_list_revoked,
            session_history_revoked: spec.session_history_revoked,
            session_details_revoked: spec.session_details_revoked,
            draft_revoked: spec.draft_revoked,
            cloud_auth_cancel_revoked: spec.cloud_auth_cancel_revoked,
            cloud_directory_revoked: spec.cloud_directory_revoked,
            create_revoked: spec.create_revoked,
            default_host_revoked: spec.default_host_revoked,
            revoke_device_revoked: spec.revoke_device_revoked,
            shell_revoked: spec.shell_revoked,
            shell_protocol_incompatible: false,
            shell_device_access: None,
            diagnostics_revoked: spec.diagnostics_revoked,
            host_monitor_revoked: spec.host_monitor_revoked,
            send_revoked: spec.send_revoked,
            cloud_auth_complete_timeout: false,
            pairing_fails: spec.pairing_fails,
            pairing_revoked: spec.pairing_revoked,
            forget_device_failure: spec.forget_device_failure,
            pairing_silent: spec.pairing_silent,
            pairing_commit_delay_ms: 0,
            pairing_prompt: spec
                .pairing_prompt
                .clone()
                .map(|prompt| prompt.into_prompt(&spec.host_id)),
        };
        let scenario = spec.into_scenario();
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario.clone(),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = Self::with_parts(
            backend,
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            None,
        );
        controller.seed(&scenario);
        Ok(controller)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> String {
        serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [{
                "session_id": "s-001",
                "title": "Release checklist",
                "cwd": "/work/whalerein",
                "created_at_unix_ms": 1,
                "updated_at_unix_ms": 2,
                "running": false,
                "agent_available": true,
                "blank": false,
                "parent_session_id": "",
                "origin": "native",
                "history_cursor": "",
                "source_capabilities": null,
                "queued_prompts": 0,
                "archived": false,
                "instance_id": ""
            }],
            "conversation": [
                {"id": "m1", "role": "user", "text": "hello", "at": 10},
                {"id": "m2", "role": "assistant", "text": "hi", "at": 11}
            ]
        })
        .to_string()
    }

    #[test]
    fn malformed_fixture_json_is_invalid_input() {
        // A malformed fixture is caller input, not a Core invariant failure:
        // shells branch on the stable code and must not show/retry it as an
        // internal error.
        let error = AppController::for_fixture("{not json")
            .err()
            .expect("malformed fixture");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        let empty = AppController::for_fixture("").err().expect("empty fixture");
        assert_eq!(empty.code, ErrorCode::InvalidInput);
        let oversized = "x".repeat(MAX_FIXTURE_BYTES + 1);
        let oversized = AppController::for_fixture(&oversized)
            .err()
            .expect("oversized fixture");
        assert_eq!(oversized.code, ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn fixture_can_seed_a_cloud_account_and_directory() {
        let json = serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [],
            "cloud_signed_in": true,
            "cloud_directory": [{
                "host_id": "host-cloud",
                "display_name": "Cloud Host",
                "agent_count": 1,
                "connected_clients": 0,
                "summary_observed_at_unix_ms": 1,
                "summary_stale": false,
                "enrolled": true,
                "online": true,
                "presence": "online",
                "observation": "observed",
                "enrollment_state": "enrolled",
                "pairing_eligible": false,
                "device_access": "granted"
            }]
        })
        .to_string();
        let controller = AppController::for_fixture(&json).unwrap();
        let crate::app_state::StoreSnapshot::Shell(shell) =
            controller.snapshot(crate::app_state::StoreScope::Shell)
        else {
            panic!("shell snapshot");
        };
        assert_eq!(shell.service, "whalerein_cloud");
        assert!(shell.cloud.account.is_some());
        assert_eq!(shell.cloud.directory[0].host_id, "host-cloud");
    }

    #[tokio::test]
    async fn fixture_seeds_a_conversation() {
        let controller = AppController::for_fixture(&spec()).unwrap();
        let crate::app_state::StoreSnapshot::Conversation(conversation) =
            controller.snapshot(crate::app_state::StoreScope::Conversation)
        else {
            panic!("conversation snapshot");
        };
        assert_eq!(conversation.timeline.len(), 2);
        assert_eq!(conversation.status, crate::app_state::LoadStatus::Ready);
    }
}

#[cfg(test)]
mod behavior_tests {
    use super::*;
    use crate::{AppEvent, AppObserver, LiveDelta};
    use std::sync::Mutex;

    struct Collect(Mutex<Vec<LiveDelta>>);

    impl AppObserver for Collect {
        fn on_event(&self, event: AppEvent) {
            if let AppEvent::Delta(delta) = event {
                self.0.lock().expect("deltas").push(delta);
            }
        }
    }

    #[tokio::test]
    async fn fixture_scripts_draft_connection_default_host_and_diagnostics() {
        let json = serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [{
                "session_id": "s-001", "title": "Release checklist", "cwd": "/work",
                "created_at_unix_ms": 1, "updated_at_unix_ms": 2, "running": false,
                "agent_available": true, "blank": false, "parent_session_id": "",
                "origin": "native", "history_cursor": "", "source_capabilities": null,
                "queued_prompts": 0, "archived": false, "instance_id": ""
            }],
            "draft_text": "restored fixture draft",
            "host_connection_state": "offline",
            "host_connection_code": "host_offline"
        })
        .to_string();
        let controller = AppController::for_fixture(&json).unwrap();
        let session = crate::app_state::SessionRef::new("studio-mac", "s-001");
        controller
            .dispatch(crate::app_state::AppAction::LoadDraft {
                session: session.clone(),
            })
            .await
            .unwrap();
        let snapshot = controller.snapshot(crate::app_state::StoreScope::Conversation);
        let crate::app_state::StoreSnapshot::Conversation(conversation) = snapshot else {
            panic!("conversation");
        };
        assert_eq!(
            conversation.draft.as_deref(),
            Some("restored fixture draft")
        );

        controller
            .dispatch(crate::app_state::AppAction::StartHostMonitor {
                host_ids: vec!["studio-mac".to_owned()],
            })
            .await
            .unwrap();
        for _ in 0..100 {
            let snapshot = controller.snapshot(crate::app_state::StoreScope::Shell);
            let crate::app_state::StoreSnapshot::Shell(shell) = snapshot else {
                panic!("shell");
            };
            if shell.hosts[0].connection_state.as_deref() == Some("offline") {
                assert_eq!(
                    shell.hosts[0].connection_code.as_deref(),
                    Some("host_offline")
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        controller
            .dispatch(crate::app_state::AppAction::SelectDefaultHost {
                host_id: "studio-mac".to_owned(),
            })
            .await
            .unwrap();
        let snapshot = controller.snapshot(crate::app_state::StoreScope::Shell);
        let crate::app_state::StoreSnapshot::Shell(shell) = snapshot else {
            panic!("shell");
        };
        assert_eq!(shell.default_host.as_deref(), Some("studio-mac"));

        controller
            .dispatch(crate::app_state::AppAction::ClearDiagnostics)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_scripts_preview_and_reply_deltas() {
        let json = serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [{
                "session_id": "s-001", "title": "Release checklist", "cwd": "/work",
                "created_at_unix_ms": 1, "updated_at_unix_ms": 2, "running": false,
                "agent_available": true, "blank": false, "parent_session_id": "",
                "origin": "native", "history_cursor": "", "source_capabilities": null,
                "queued_prompts": 0, "archived": false, "instance_id": ""
            }],
            "conversation": [{"id": "m1", "role": "user", "text": "hello", "at": 10}],
            "reply_text": "Completed fixture reply",
            "stream_text": "Streaming fixture reply"
        })
        .to_string();
        let controller = AppController::for_fixture(&json).unwrap();
        let deltas = Arc::new(Collect(Mutex::new(Vec::new())));
        controller.subscribe(deltas.clone());
        controller
            .dispatch(crate::app_state::AppAction::OpenConversation {
                session: crate::app_state::SessionRef::new("studio-mac", "s-001"),
            })
            .await
            .unwrap();
        controller
            .dispatch(crate::app_state::AppAction::SendMessage {
                text: "Fixture prompt".to_owned(),
                delivery: crate::app_state::AppDeliveryChoice::Queue,
            })
            .await
            .unwrap();
        for _ in 0..400 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let texts = deltas.0.lock().expect("deltas");
            if texts
                .iter()
                .any(|delta| matches!(delta, LiveDelta::TextDelta { .. }))
                && texts
                    .iter()
                    .any(|delta| matches!(delta, LiveDelta::MessageCommitted { .. }))
            {
                return;
            }
        }
        let values = deltas.0.lock().expect("deltas");
        panic!("missing fixture deltas: {values:?}");
    }
}

#[cfg(test)]
mod echo_tests {
    use super::*;
    use crate::{AppAction, SessionRef};

    #[tokio::test]
    async fn send_with_echo_appends_a_host_echo() {
        let json = serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [{
                "session_id": "s-001", "title": "t", "cwd": "/w",
                "created_at_unix_ms": 1, "updated_at_unix_ms": 2, "running": false,
                "agent_available": true, "blank": false, "parent_session_id": "",
                "origin": "native", "history_cursor": "", "source_capabilities": null,
                "queued_prompts": 0, "archived": false, "instance_id": ""
            }],
            "conversation": [{"id": "m1", "role": "user", "text": "hello", "at": 10}],
            "echo_user": true
        })
        .to_string();
        let controller = AppController::for_fixture(&json).unwrap();
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("studio-mac", "s-001"),
            })
            .await
            .unwrap();
        controller
            .dispatch(AppAction::SendMessage {
                text: "Echo me".to_owned(),
                delivery: crate::app_state::AppDeliveryChoice::Queue,
            })
            .await
            .unwrap();
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let snapshot = controller.snapshot(crate::app_state::StoreScope::All);
            let crate::app_state::StoreSnapshot::All(all) = snapshot else {
                continue;
            };
            if all
                .conversation
                .timeline
                .iter()
                .any(|item| item.item_id.starts_with("msg-echo-cmd-"))
            {
                return;
            }
        }
        panic!("no echo item");
    }
}

#[cfg(test)]
mod pairing_tests {
    use super::*;
    use crate::{AppAction, StoreScope, StoreSnapshot};

    fn fixture(extra: serde_json::Value) -> String {
        let mut value = serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [],
        });
        for (key, item) in extra.as_object().expect("object") {
            value[key] = item.clone();
        }
        value.to_string()
    }

    fn pairing(controller: &AppController) -> crate::app_state::PairingSnapshot {
        match controller.snapshot(StoreScope::Shell) {
            StoreSnapshot::Shell(shell) => shell.pairing,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    async fn wait_pairing(
        controller: &AppController,
        predicate: impl Fn(&crate::app_state::PairingSnapshot) -> bool,
    ) -> crate::app_state::PairingSnapshot {
        for _ in 0..10_000 {
            let snapshot = pairing(controller);
            if predicate(&snapshot) {
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
        panic!("pairing state did not settle: {:?}", pairing(controller));
    }

    #[tokio::test]
    async fn fixture_defaults_pairing_to_the_fixture_host() {
        let controller = AppController::for_fixture(&fixture(serde_json::json!({}))).unwrap();
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=studio-mac&token=t".to_owned(),
            })
            .await
            .expect("start");
        let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some())
            .await
            .prompt
            .expect("prompt");
        assert_eq!(prompt.host_id, "studio-mac");
        assert_eq!(prompt.fingerprint, "ab".repeat(32));
        assert_eq!(prompt.display_name, "Studio Mac");

        controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: Some(prompt.fingerprint),
            })
            .await
            .expect("approve");
        let outcome = wait_pairing(&controller, |pairing| pairing.outcome.is_some())
            .await
            .outcome
            .expect("outcome");
        assert_eq!(outcome.host_id.as_deref(), Some("studio-mac"));
    }

    #[tokio::test]
    async fn fixture_prompt_override_crosses_the_projection() {
        let controller = AppController::for_fixture(&fixture(serde_json::json!({
            "pairing_prompt": {
                "host_id": "host-fixture",
                "display_name": "Fixture Host",
                "os_family": "linux",
                "fingerprint": "cd".repeat(32)
            }
        })))
        .unwrap();
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-fixture&token=t".to_owned(),
            })
            .await
            .expect("start");
        let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some())
            .await
            .prompt
            .expect("prompt");
        assert_eq!(prompt.host_id, "host-fixture");
        assert_eq!(prompt.display_name, "Fixture Host");
        assert_eq!(prompt.os_family, "linux");
        assert_eq!(prompt.fingerprint, "cd".repeat(32));
        assert!(!prompt.fingerprint_display.is_empty());
        controller
            .dispatch(AppAction::PairingCancel)
            .await
            .expect("cancel");
    }

    #[tokio::test]
    async fn fixture_prompt_failure_is_terminal() {
        let controller = AppController::for_fixture(&fixture(serde_json::json!({
            "pairing_fails": true
        })))
        .unwrap();
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=studio-mac&token=t".to_owned(),
            })
            .await
            .expect("start");
        let outcome = wait_pairing(&controller, |pairing| pairing.outcome.is_some())
            .await
            .outcome
            .expect("outcome");
        assert_eq!(outcome.code.as_deref(), Some("unavailable"));
        assert_eq!(
            outcome.failure,
            Some(crate::app_state::snapshot::PairingFailure::Unavailable)
        );
    }
}

#[cfg(test)]
mod standalone_host_tests {
    use super::*;
    use crate::app_state::snapshot::AuthState;
    use crate::{AppAction, StoreScope, StoreSnapshot};

    fn fixture() -> String {
        serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "s-001",
            "sessions": [],
        })
        .to_string()
    }

    fn shell(controller: &AppController) -> crate::app_state::ShellSnapshot {
        match controller.snapshot(StoreScope::Shell) {
            StoreSnapshot::Shell(shell) => shell,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    #[tokio::test]
    async fn removing_the_only_fixture_host_unpairs_the_projection() {
        let controller = AppController::for_fixture(&fixture()).unwrap();
        let before = shell(&controller);
        assert_eq!(before.hosts.len(), 1);
        assert_eq!(before.hosts[0].host_id, "studio-mac");
        assert_eq!(before.hosts[0].fingerprint, "fixture");

        controller
            .dispatch(AppAction::RemoveStandaloneHost {
                host_id: "studio-mac".into(),
            })
            .await
            .expect("remove the seeded Host");
        let after = shell(&controller);
        assert!(after.hosts.is_empty());
        assert_eq!(after.auth, AuthState::SignedOut);

        // The fixture backend stays total: an unknown Host is not_found.
        let error = controller
            .dispatch(AppAction::RemoveStandaloneHost {
                host_id: "host-missing".into(),
            })
            .await
            .expect_err("unknown Host must fail");
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn scenario_preflight_is_total_and_reports_invitation_facts() {
        let controller = AppController::for_scenario("conversation.idle-ready").expect("scenario");
        let uri =
            "whalerein://pair?v=1&access=http%3A%2F%2F192.168.1.20%3A8080&host=host-1&token=t";
        let preflight = controller
            .pairing_preflight(uri)
            .await
            .expect("scenario preflight");
        assert_eq!(preflight.access_origin, "http://192.168.1.20:8080/");
        assert!(preflight.is_insecure_http);
        assert!(preflight.is_local_network);
        assert!(preflight.conflicts_with_bound_origin.is_none());
        assert!(controller.pairing_preflight("not a link").await.is_err());
    }
}
