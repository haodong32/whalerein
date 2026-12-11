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
