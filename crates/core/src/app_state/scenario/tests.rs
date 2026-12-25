#[cfg(test)]
mod refresh_command_tests {
    use super::super::*;
    use crate::app_state::action::AppAction;
    use crate::app_state::snapshot::{
        AppCommandStatus, AppDeliveryChoice, SessionRef, StoreScope, StoreSnapshot,
    };

    #[tokio::test]
    async fn uncertain_send_refreshes_to_settled() {
        let mut scenario = scenario_by_id("conversation.idle-ready").expect("scenario");
        let behavior = ScenarioBehavior {
            send_uncertain: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario.clone(),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        scenario.active_session = scenario.sessions.first().map(|s| s.session_id.clone());
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        controller
            .dispatch(AppAction::SendMessage {
                text: "uncertain journey".to_owned(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        let status = match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(conversation) => conversation.command.status,
            _ => panic!("conversation"),
        };
        assert_eq!(status, AppCommandStatus::Uncertain);
        tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        controller
            .dispatch(AppAction::RefreshCommand)
            .await
            .expect("refresh");
        let status = match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(conversation) => conversation.command.status,
            _ => panic!("conversation"),
        };
        assert_eq!(status, AppCommandStatus::Settled);
    }
}

#[cfg(test)]
mod cached_and_recovery_tests {
    use super::super::*;
    use crate::app_state::action::AppAction;
    use crate::app_state::snapshot::{
        AppCommandStatus, AppDeliveryChoice, ConversationSnapshot, SessionRef, StoreScope,
        StoreSnapshot,
    };
    use std::time::Duration;

    fn conversation(controller: &AppController) -> ConversationSnapshot {
        match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(conversation) => conversation,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    async fn wait_for_ready(controller: &AppController) {
        for _ in 0..200 {
            let snapshot = conversation(controller);
            if snapshot.status.is_ready() && !snapshot.timeline.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("conversation did not become ready");
    }

    #[tokio::test]
    async fn cached_history_replaces_the_window_from_the_local_cache() {
        let behavior = ScenarioBehavior {
            cached_history: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;

        controller
            .dispatch(AppAction::LoadCachedHistory)
            .await
            .expect("cached");
        let snapshot = conversation(&controller);
        assert!(snapshot.history.cached);
        assert!(snapshot.history.complete);
        assert!(!snapshot.history.has_more);
        assert!(snapshot.history.error.is_none());
        assert_eq!(snapshot.timeline.len(), 2);
        assert!(snapshot
            .timeline
            .iter()
            .all(|item| item.client_id.is_none()));
    }

    #[tokio::test]
    async fn a_backend_without_a_cache_reports_not_found() {
        let backend = Arc::new(ScenarioBackend::new(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;

        let error = controller
            .dispatch(AppAction::LoadCachedHistory)
            .await
            .expect_err("no cache");
        assert_eq!(error.code, crate::app_state::error::ErrorCode::NotFound);
        let snapshot = conversation(&controller);
        assert!(!snapshot.history.cached);
        assert_eq!(snapshot.timeline.len(), 2);
    }

    #[tokio::test]
    async fn recover_send_settles_the_original_uncertain_operation() {
        let behavior = ScenarioBehavior {
            send_uncertain: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;
        controller
            .dispatch(AppAction::SendMessage {
                text: "uncertain journey".to_owned(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        let uncertain = conversation(&controller);
        assert_eq!(uncertain.command.status, AppCommandStatus::Uncertain);
        let operation_id = uncertain.command.request_id.clone().expect("request id");

        controller
            .dispatch(AppAction::RecoverSend)
            .await
            .expect("recover");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert_eq!(
            snapshot.command.request_id.as_deref(),
            Some(operation_id.as_str()),
            "recovery keeps the original operation identity"
        );
        assert!(snapshot.command.reply_error.is_none());
        assert!(snapshot
            .timeline
            .iter()
            .any(|item| item.item_id.starts_with("recovered-")));
    }

    #[tokio::test]
    async fn retry_content_read_recovers_the_reply_after_a_read_failure() {
        let behavior = ScenarioBehavior {
            send_uncertain: true,
            recover_read_fails_once: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;
        controller
            .dispatch(AppAction::SendMessage {
                text: "ambiguous".to_owned(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        controller
            .dispatch(AppAction::RecoverSend)
            .await
            .expect("recover");

        let unread = conversation(&controller);
        assert_eq!(unread.command.status, AppCommandStatus::Settled);
        assert!(unread.command.reply_error.is_some(), "reply must be unread");
        assert!(unread
            .timeline
            .iter()
            .all(|item| !item.item_id.starts_with("recovered-")));

        controller
            .dispatch(AppAction::RetryContentRead)
            .await
            .expect("retry");
        let recovered = conversation(&controller);
        assert!(recovered.command.reply_error.is_none());
        assert!(recovered
            .timeline
            .iter()
            .any(|item| item.item_id.starts_with("recovered-")));
        assert_eq!(recovered.command.status, AppCommandStatus::Settled);
    }
}

#[cfg(test)]
mod backend_projection_tests {
    use super::super::*;
    use crate::api::SessionKey;
    use crate::app_state::backend::CoreBackend;
    use crate::app_state::snapshot::LastSessionRef;

    #[tokio::test]
    async fn the_scenario_backend_projects_every_management_surface() {
        let scenario = scenario_by_id("conversation.idle-ready").expect("scenario");
        let backend = ScenarioBackend::new(scenario.clone());
        let host = scenario.host_id.clone();
        let key = SessionKey {
            host_id: host.clone(),
            session_id: scenario.sessions[0].session_id.clone(),
        };

        assert_eq!(
            backend.connect_host(&host).await.expect("connect").state,
            crate::api::ConnectionState::Connected
        );
        backend.disconnect_host(&host);
        assert!(backend.load_session_details(&key).await.is_ok());
        assert!(backend.load_session_agents(&host).await.is_ok());
        assert!(backend.load_session_create_agents(&host).await.is_ok());
        assert!(backend.session_create_supported(&host).await.is_ok());
        assert!(backend
            .load_host_model_catalog(&host, Some("agent"))
            .await
            .is_ok());
        assert!(backend.load_session_model_catalog(&key).await.is_ok());
        assert!(backend.fork_session(&key).await.is_ok());
        assert!(backend.load_history(&key, None).await.is_ok());
        assert!(backend.load_cached_history(&key).await.is_ok());
        assert!(backend.recover_send(&key, "operation").await.is_ok());
        assert!(backend
            .recover_retained_send("operation", false)
            .await
            .is_ok());
        assert!(backend.load_cached_message_count(&key).await.is_ok());
        assert!(backend.refresh_command(&key, "command").await.is_ok());
        assert!(backend.select_default_host(&host).await.is_ok());
        assert!(backend.select_default_host("missing").await.is_err());
        assert!(backend.connect_cloud(&host).await.is_ok());
        assert!(backend.cloud_directory().await.is_ok());
        assert!(backend.cloud_account_sessions().await.is_ok());
        assert!(backend.cloud_revoke_session("session").await.is_ok());
        assert!(backend.cloud_revoke_all_sessions().await.is_ok());
        assert!(backend.cloud_auth_start().await.is_ok());
        assert!(backend.cloud_auth_start_android("production").await.is_ok());
        assert!(backend.cloud_auth_recover().await.is_ok());
        assert!(backend
            .cloud_auth_complete("whalerein://auth/callback")
            .await
            .is_ok());
        assert!(backend.cloud_auth_cancel().await.is_ok());
        assert!(backend.refresh_cloud_account().await.is_ok());
        assert!(backend.cloud_sign_out().await.is_ok());
        assert!(backend.revoke_cloud_host(&host).await.is_ok());
        assert!(backend.load_draft(&key).await.is_ok());
        assert!(backend.save_draft(&key, "draft").await.is_ok());
        assert!(backend.clear_draft(&key).await.is_ok());
        assert!(backend
            .set_last_session(LastSessionRef {
                host_id: host.clone(),
                session_id: key.session_id.clone(),
                title: "Synthetic session".to_owned(),
            })
            .await
            .is_ok());
        assert!(backend.clear_last_session().await.is_ok());
        assert!(backend.refresh_diagnostics().await.is_ok());
        assert!(backend.clear_diagnostics().await.is_ok());
        let _ = backend.describe_attachment(&key, "ref-1").await;
        assert!(backend.load_retained_operations().await.is_ok());
        let _ = backend.recover_pending_command("operation").await;
        assert!(backend.start_host_monitor(Vec::new()).await.is_ok());
        assert!(backend.stop_host_monitor().await.is_ok());
    }
}

#[cfg(test)]
mod activity_scenario_tests {
    use super::super::*;
    use crate::app_state::snapshot::{
        ActivityProjection, SessionActivityPhase, StoreScope, StoreSnapshot,
    };

    const ACTIVITY_SCENARIOS: [(&str, SessionActivityPhase, u32); 6] = [
        ("activity.running", SessionActivityPhase::Running, 0),
        (
            "activity.awaiting-approval",
            SessionActivityPhase::AwaitingApproval,
            1,
        ),
        (
            "activity.awaiting-question",
            SessionActivityPhase::AwaitingQuestion,
            1,
        ),
        ("activity.completed", SessionActivityPhase::Completed, 0),
        ("activity.failed", SessionActivityPhase::Failed, 0),
        ("activity.multi-session", SessionActivityPhase::Running, 0),
    ];

    fn activity(id: &str) -> ActivityProjection {
        let controller = AppController::for_scenario(id).expect(id);
        let StoreSnapshot::Conversation(snapshot) = controller.snapshot(StoreScope::Conversation)
        else {
            panic!("{id} did not project a conversation snapshot")
        };
        snapshot
            .activity
            .unwrap_or_else(|| panic!("{id} did not seed an activity projection"))
    }

    #[test]
    fn every_activity_scenario_is_listed_and_resolvable() {
        let summaries = scenario_summaries();
        for (id, _, _) in ACTIVITY_SCENARIOS {
            assert!(
                summaries.iter().any(|summary| summary.id == id),
                "{id} is missing from scenario_summaries"
            );
            let scenario = scenario_by_id(id).expect(id);
            assert_eq!(scenario.id, id);
            assert_eq!(scenario.host_id, "host-local");
            assert!(!scenario.description.is_empty());
        }
    }

    #[test]
    fn activity_scenarios_seed_the_expected_phase_and_labels() {
        for (id, phase, pending_count) in ACTIVITY_SCENARIOS {
            let projection = activity(id);
            assert_eq!(projection.phase, phase, "{id}");
            assert_eq!(projection.pending_count, pending_count, "{id}");
            assert_eq!(projection.route_key.len(), 32, "{id}");
            assert!(projection
                .route_key
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            assert_eq!(projection.title, "Ship the activity projection", "{id}");
            assert_eq!(projection.workspace_label.as_deref(), Some("whalerein"));
            assert_eq!(projection.host_label, "Local Host");
            assert_eq!(projection.agent_label.as_deref(), Some("DSH"));
            assert_eq!(
                projection.session,
                SessionRef::new("host-local", "session-activity"),
                "{id}"
            );
            assert_eq!(
                projection.started_at_unix_ms, projection.updated_at_unix_ms,
                "{id} seeds one activation instant"
            );
        }
    }

    #[test]
    fn multi_session_focuses_the_first_session_and_seeding_raises_no_alert() {
        let controller = AppController::for_scenario("activity.multi-session").expect("controller");
        let StoreSnapshot::SessionList(list) = controller.snapshot(StoreScope::SessionList) else {
            panic!("session list")
        };
        assert_eq!(list.rows.len(), 2);
        assert!(list.rows.iter().all(|row| row.running));
        let StoreSnapshot::Shell(shell) = controller.snapshot(StoreScope::Shell) else {
            panic!("shell")
        };
        assert!(
            shell.session_alerts.is_empty(),
            "seeding a brand-new focus is not a transition"
        );
        let expected = route_key_for("fingerprint", "session-activity");
        assert_eq!(activity("activity.multi-session").route_key, expected);
    }

    /// The scenario Host fingerprint is the same one the CLI contract test
    /// uses, so the routing key derivation is pinned end to end.
    fn route_key_for(host_identity: &str, session_id: &str) -> String {
        let material = format!("whalerein/push-route/v1\n{host_identity}\n{session_id}");
        crate::util::sha256_hex(material.as_bytes())[..32].to_owned()
    }
}
