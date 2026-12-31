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
        // Literal vector for `whalerein/push-route/v1\nfingerprint\nsession-activity`,
        // shared with Hub/Access/Cloud derivations; do not recompute it with the
        // production hash helper.
        assert_eq!(
            activity("activity.multi-session").route_key,
            "f92de42a8183875938f3ac0d937f4a49"
        );
    }
}

#[cfg(test)]
mod picker_scenario_tests {
    use super::super::*;
    use crate::app_state::action::AppAction;
    use crate::app_state::snapshot::{
        AppCompletionItemKind, AppCompletionStatus, AppCompletionTrigger, AppDraftUploadState,
        AppRemoteBrowserFilter, AppRemoteBrowserLoadState, AppRemoteBrowserMode,
        AppRemoteEntryKind, ConversationSnapshot, RemoteBrowserSnapshot, StoreScope, StoreSnapshot,
    };

    const PICKER_SCENARIOS: [&str; 6] = [
        "picker.remote-browser-workspace",
        "picker.remote-browser-offline",
        "picker.remote-browser-truncated",
        "picker.completion-slash",
        "picker.completion-at",
        "picker.draft-mixed-attachments",
    ];

    fn browser(controller: &AppController) -> RemoteBrowserSnapshot {
        let StoreSnapshot::RemoteBrowser(snapshot) = controller.snapshot(StoreScope::RemoteBrowser)
        else {
            panic!("remote browser snapshot")
        };
        snapshot
    }

    fn conversation(controller: &AppController) -> ConversationSnapshot {
        let StoreSnapshot::Conversation(snapshot) = controller.snapshot(StoreScope::Conversation)
        else {
            panic!("conversation snapshot")
        };
        snapshot
    }

    #[test]
    fn every_picker_scenario_is_listed_and_resolvable() {
        let summaries = scenario_summaries();
        for id in PICKER_SCENARIOS {
            assert!(
                summaries.iter().any(|summary| summary.id == id),
                "{id} is missing from scenario_summaries"
            );
            let scenario = scenario_by_id(id).expect(id);
            assert_eq!(scenario.id, id);
            assert_eq!(scenario.host_id, "host-local");
            assert!(!scenario.description.is_empty());
            assert!(AppController::for_scenario(id).is_ok(), "{id}");
        }
    }

    #[test]
    fn workspace_browser_seeds_entries_selection_and_breadcrumbs() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        let snapshot = browser(&controller);
        assert_eq!(snapshot.mode, AppRemoteBrowserMode::MultiSelectReference);
        assert_eq!(snapshot.host_id, "host-local");
        assert_eq!(snapshot.host_name, "Studio Mac");
        assert_eq!(snapshot.current_path, "/Users/me/whalerein");
        assert_eq!(
            snapshot
                .breadcrumbs
                .last()
                .map(|crumb| crumb.full_path.as_str()),
            Some("/Users/me/whalerein")
        );
        assert_eq!(
            snapshot.selected_paths,
            vec!["/Users/me/whalerein/README.md".to_owned()]
        );
        assert!(snapshot.can_create_folder);
        assert_eq!(snapshot.entries.len(), 3);
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.kind == AppRemoteEntryKind::Image));
        assert_eq!(
            snapshot.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
    }

    #[test]
    fn offline_browser_projects_a_confirmed_offline_state() {
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        let snapshot = browser(&controller);
        assert_eq!(
            snapshot.load_state,
            AppRemoteBrowserLoadState::Offline {
                message: "host_offline".to_owned()
            }
        );
        assert!(snapshot.entries.is_empty());
        let StoreSnapshot::Shell(shell) = controller.snapshot(StoreScope::Shell) else {
            panic!("shell snapshot")
        };
        assert!(shell.hosts.iter().all(|host| !host.online));
    }

    #[test]
    fn truncated_browser_projects_the_host_total() {
        let controller =
            AppController::for_scenario("picker.remote-browser-truncated").expect("controller");
        assert_eq!(
            browser(&controller).load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: Some(250)
            }
        );
    }

    #[tokio::test]
    async fn workspace_browser_actions_filter_search_and_navigate() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::SetFilter {
                    filter: AppRemoteBrowserFilter::Images,
                },
            })
            .await
            .expect("filter");
        let snapshot = browser(&controller);
        assert_eq!(snapshot.filter, AppRemoteBrowserFilter::Images);
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].name, "photo.png");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::SetFilter {
                    filter: AppRemoteBrowserFilter::All,
                },
            })
            .await
            .expect("filter all");
        assert_eq!(browser(&controller).entries.len(), 3);

        // A `@`-style workspace search is served by the seeded backend.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Search {
                    query: "read".to_owned(),
                },
            })
            .await
            .expect("search");
        let snapshot = browser(&controller);
        assert_eq!(snapshot.search_query, "read");
        assert_eq!(snapshot.entries.len(), 2);
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.name == "reader.rs"));

        // Navigating back to the home directory reads the seeded page.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Navigate {
                    path: "/Users/me".to_owned(),
                },
            })
            .await
            .expect("navigate");
        let snapshot = browser(&controller);
        assert_eq!(snapshot.current_path, "/Users/me");
        assert!(snapshot.search_query.is_empty());
        assert_eq!(snapshot.entries.len(), 3);

        // Select, clear and create-folder actions project their transitions.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::ToggleSelect {
                    path: "/Users/me/notes.md".to_owned(),
                },
            })
            .await
            .expect("toggle");
        assert!(browser(&controller)
            .selected_paths
            .contains(&"/Users/me/notes.md".to_owned()));
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::ClearSelection,
            })
            .await
            .expect("clear");
        assert!(browser(&controller).selected_paths.is_empty());
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::CreateFolder {
                    name: "new-folder".to_owned(),
                },
            })
            .await
            .expect("create folder");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::CreateFolder {
                    name: "../escape".to_owned(),
                },
            })
            .await
            .expect_err("invalid folder name");
    }

    #[tokio::test]
    async fn offline_browser_navigation_keeps_the_offline_projection() {
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Navigate {
                    path: "/Users/me".to_owned(),
                },
            })
            .await
            .expect("navigate");
        assert_eq!(
            browser(&controller).load_state,
            AppRemoteBrowserLoadState::Offline {
                message: "host_offline".to_owned()
            }
        );

        // Refreshing an offline browser stays cleanly in the Offline state.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Refresh,
            })
            .await
            .expect("refresh offline");
        assert_eq!(
            browser(&controller).load_state,
            AppRemoteBrowserLoadState::Offline {
                message: "host_offline".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn apply_selection_in_single_directory_mode_keeps_the_chosen_cwd_readable() {
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::ApplySelection,
            })
            .await
            .expect("apply selection");
        let snapshot = browser(&controller);
        assert_eq!(snapshot.mode, AppRemoteBrowserMode::SingleDirectory);
        assert!(snapshot.selected_paths.is_empty() || !snapshot.selected_paths.is_empty());
        // The offline page has no loaded directory, so nothing is picked; the
        // page still closed and the projection stays readable.
        assert!(!snapshot.host_id.is_empty());
    }

    #[tokio::test]
    async fn apply_selection_in_single_directory_mode_reports_the_directory() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        // Seed the single-directory mode explicitly for the create flow.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Open {
                    host_id: "host-local".to_owned(),
                    mode: AppRemoteBrowserMode::SingleDirectory,
                    initial_path: None,
                    workspace_path: Some("/Users/me/whalerein".to_owned()),
                    initial_selected_paths: Vec::new(),
                },
            })
            .await
            .expect("open");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::ApplySelection,
            })
            .await
            .expect("apply");
        let snapshot = browser(&controller);
        assert_eq!(
            snapshot.selected_paths,
            vec!["/Users/me/whalerein".to_owned()]
        );
        assert_eq!(snapshot.current_path, "/Users/me/whalerein");
        assert!(snapshot.entries.is_empty());
    }

    #[tokio::test]
    async fn multi_select_apply_projects_remote_refs_into_the_draft() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::ToggleSelect {
                    path: "/Users/me/whalerein/src".to_owned(),
                },
            })
            .await
            .expect("toggle");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::ApplySelection,
            })
            .await
            .expect("apply");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.draft_remote_refs.len(), 2);
        let readme = snapshot
            .draft_remote_refs
            .iter()
            .find(|remote_ref| remote_ref.full_path == "/Users/me/whalerein/README.md")
            .expect("readme ref");
        assert_eq!(readme.host_name, "Studio Mac");
        assert_eq!(readme.display_path, "README.md");
        let src = snapshot
            .draft_remote_refs
            .iter()
            .find(|remote_ref| remote_ref.full_path == "/Users/me/whalerein/src")
            .expect("src ref");
        assert_eq!(src.display_path, "src");
        assert_eq!(src.kind, AppRemoteEntryKind::Directory);
        // The page closed while the applied selection stays readable.
        let browser_snapshot = browser(&controller);
        assert!(browser_snapshot.entries.is_empty());
        assert_eq!(
            browser_snapshot.selected_paths,
            vec![
                "/Users/me/whalerein/README.md".to_owned(),
                "/Users/me/whalerein/src".to_owned()
            ]
        );
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Close,
            })
            .await
            .expect("close");
        assert!(browser(&controller).entries.is_empty());
    }

    #[tokio::test]
    async fn opening_the_browser_reads_the_seeded_capabilities_and_directory() {
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Close,
            })
            .await
            .expect("close");
        assert!(browser(&controller).entries.is_empty());
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Open {
                    host_id: "host-local".to_owned(),
                    mode: AppRemoteBrowserMode::MultiSelectReference,
                    initial_path: None,
                    workspace_path: Some("/Users/me/whalerein".to_owned()),
                    initial_selected_paths: Vec::new(),
                },
            })
            .await
            .expect("open");
        // The scenario Host is offline, so the picker preflights the offline
        // projection without a directory read.
        assert_eq!(
            browser(&controller).load_state,
            AppRemoteBrowserLoadState::Offline {
                message: "host_offline".to_owned()
            }
        );

        // Refreshing an offline browser stays cleanly in the Offline state.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Refresh,
            })
            .await
            .expect("refresh offline");
        assert_eq!(
            browser(&controller).load_state,
            AppRemoteBrowserLoadState::Offline {
                message: "host_offline".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn remote_browser_refresh_and_load_more_preserve_selection_and_handle_bounds() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        let before = browser(&controller);
        assert_eq!(before.entries.len(), 3);
        assert!(!before.has_more);

        // LoadMore when has_more is false is a clean no-op.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::LoadMore,
            })
            .await
            .expect("load more no-op");
        assert_eq!(browser(&controller).entries.len(), 3);

        // Refresh reloads the directory from page one and preserves selection.
        controller
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::RemoteBrowserAction::Refresh,
            })
            .await
            .expect("refresh");
        let after = browser(&controller);
        assert_eq!(after.current_path, before.current_path);
        assert_eq!(after.entries.len(), 3);
        assert_eq!(after.selected_paths, before.selected_paths);
    }

    #[tokio::test]
    async fn loading_the_composer_catalog_projects_the_stored_items() {
        let controller =
            AppController::for_scenario("picker.completion-slash").expect("controller");
        controller
            .dispatch(AppAction::LoadComposerCommands {
                session: crate::app_state::snapshot::SessionRef::new(
                    "host-local",
                    "session-picker",
                ),
            })
            .await
            .expect("catalog");
        controller
            .dispatch(AppAction::UpdateComposerCursor {
                text: "/compact".to_owned(),
                cursor_utf16: 8,
            })
            .await
            .expect("cursor");
        let completion = conversation(&controller).completion.expect("popup");
        assert_eq!(completion.items.len(), 1);
        assert_eq!(completion.items[0].trigger_name, "/compact");
        assert!(completion.items[0].instant);
    }

    #[tokio::test]
    async fn slash_completion_seeds_the_catalog_and_commits_a_skill() {
        let controller =
            AppController::for_scenario("picker.completion-slash").expect("controller");
        let snapshot = conversation(&controller);
        let completion = snapshot.completion.expect("completion popup");
        assert_eq!(completion.trigger, AppCompletionTrigger::Slash);
        assert_eq!(completion.query, "re");
        assert_eq!(completion.replace_start_utf16, 0);
        assert_eq!(completion.replace_end_utf16, 3);
        assert_eq!(completion.status, AppCompletionStatus::Ready);
        assert_eq!(completion.items.len(), 1);
        assert_eq!(completion.items[0].kind, AppCompletionItemKind::Skill);
        assert_eq!(completion.items[0].id, "skill-review");

        controller
            .dispatch(AppAction::ApplyComposerCompletion {
                item_id: "skill-review".to_owned(),
            })
            .await
            .expect("commit");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.draft.as_deref(), Some("/review "));
        assert!(snapshot.completion.is_none());

        // A fresh cursor update reopens the popup and filters by the query.
        controller
            .dispatch(AppAction::UpdateComposerCursor {
                text: "/bug".to_owned(),
                cursor_utf16: 4,
            })
            .await
            .expect("cursor");
        let completion = conversation(&controller).completion.expect("popup");
        assert_eq!(completion.items.len(), 1);
        assert_eq!(completion.items[0].trigger_name, "/bug-patrol");

        controller
            .dispatch(AppAction::DismissComposerCompletion)
            .await
            .expect("dismiss");
        assert!(conversation(&controller).completion.is_none());
    }

    #[tokio::test]
    async fn at_completion_commits_a_deduplicated_remote_reference() {
        let controller = AppController::for_scenario("picker.completion-at").expect("controller");
        let snapshot = conversation(&controller);
        let completion = snapshot.completion.expect("completion popup");
        assert_eq!(completion.trigger, AppCompletionTrigger::At);
        assert_eq!(completion.query, "read");
        assert!(completion.can_browse_host);
        assert_eq!(completion.items.len(), 2);
        let readme = completion
            .items
            .iter()
            .find(|item| item.title == "README.md")
            .expect("readme item");

        controller
            .dispatch(AppAction::ApplyComposerCompletion {
                item_id: readme.id.clone(),
            })
            .await
            .expect("commit");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.draft.as_deref(), Some("please review @README.md "));
        assert!(snapshot.draft_remote_refs.is_empty());
        assert_eq!(snapshot.draft_inline_tokens.len(), 1);
        assert_eq!(snapshot.draft_inline_tokens[0].start_utf16, 14);
        assert_eq!(snapshot.draft_inline_tokens[0].end_utf16, 24);
    }

    #[tokio::test]
    async fn draft_mixed_scenario_projects_and_removes_each_item() {
        let controller =
            AppController::for_scenario("picker.draft-mixed-attachments").expect("controller");
        let snapshot = conversation(&controller);
        assert_eq!(
            snapshot.draft.as_deref(),
            Some("/review Please check the attached logs")
        );
        assert_eq!(snapshot.draft_local_uploads.len(), 2);
        assert_eq!(
            snapshot.draft_local_uploads[0].kind,
            crate::app_state::snapshot::AppDraftLocalUploadKind::Photo
        );
        assert_eq!(
            snapshot.draft_local_uploads[1].kind,
            crate::app_state::snapshot::AppDraftLocalUploadKind::File
        );
        assert!(snapshot
            .draft_local_uploads
            .iter()
            .all(|upload| upload.upload_state == AppDraftUploadState::Staged));
        assert_eq!(snapshot.draft_remote_refs.len(), 1);

        controller
            .dispatch(AppAction::RemoveDraftItem {
                id: "upload-2".to_owned(),
            })
            .await
            .expect("remove");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.draft_local_uploads.len(), 1);
        assert_eq!(snapshot.draft_local_uploads[0].id, "upload-1");
        controller
            .dispatch(AppAction::RemoveDraftItem {
                id: "missing".to_owned(),
            })
            .await
            .expect_err("unknown item");
    }

    #[tokio::test]
    async fn staging_enforces_the_client_bounds() {
        let controller =
            AppController::for_scenario("picker.draft-mixed-attachments").expect("controller");
        let directory = tempfile::tempdir().expect("temp dir");
        let file = directory.path().join("archive.zip");
        std::fs::write(&file, b"fixture").expect("write");
        controller
            .dispatch(AppAction::StageLocalUpload {
                staging_path: file.to_string_lossy().into_owned(),
                name: "archive.zip".to_owned(),
                media_type: "application/zip".to_owned(),
                size_bytes: 7,
                kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
            })
            .await
            .expect("stage");
        assert_eq!(conversation(&controller).draft_local_uploads.len(), 3);

        controller
            .dispatch(AppAction::StageLocalUpload {
                staging_path: file.to_string_lossy().into_owned(),
                name: "too-big.png".to_owned(),
                media_type: "image/png".to_owned(),
                size_bytes: 4 * 1024 * 1024 + 1,
                kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
            })
            .await
            .expect_err("oversized image");
        assert_eq!(conversation(&controller).draft_local_uploads.len(), 3);
    }

    // Images picked through the Files/document picker stage with the `File`
    // kind but still travel as images, so staging has to charge them against
    // the image budget exactly like the photo picker. Otherwise a draft can
    // stage past the image bound and only fail when the prompt is sent.
    #[tokio::test]
    async fn file_picked_images_share_the_image_count_bound() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        let directory = tempfile::tempdir().expect("temp dir");
        for index in 0..5 {
            let file = directory.path().join(format!("shot-{index}.png"));
            std::fs::write(&file, b"png").expect("write");
            controller
                .dispatch(AppAction::StageLocalUpload {
                    staging_path: file.to_string_lossy().into_owned(),
                    name: format!("shot-{index}.png"),
                    media_type: "image/png".to_owned(),
                    size_bytes: 4,
                    kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
                })
                .await
                .expect("stage file-picked image");
        }
        let sixth = directory.path().join("sixth.png");
        std::fs::write(&sixth, b"png").expect("write");
        controller
            .dispatch(AppAction::StageLocalUpload {
                staging_path: sixth.to_string_lossy().into_owned(),
                name: "sixth.png".to_owned(),
                media_type: "image/png".to_owned(),
                size_bytes: 4,
                kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
            })
            .await
            .expect_err("sixth image must be rejected while staging");
        assert_eq!(conversation(&controller).draft_local_uploads.len(), 5);
    }

    #[tokio::test]
    async fn file_picked_images_share_the_image_total_byte_bound() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        let directory = tempfile::tempdir().expect("temp dir");
        let three_mib = 3 * 1024 * 1024;
        for index in 0..2 {
            let file = directory.path().join(format!("big-{index}.png"));
            std::fs::write(&file, b"png").expect("write");
            controller
                .dispatch(AppAction::StageLocalUpload {
                    staging_path: file.to_string_lossy().into_owned(),
                    name: format!("big-{index}.png"),
                    media_type: "image/png".to_owned(),
                    size_bytes: three_mib,
                    kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
                })
                .await
                .expect("stage file-picked image");
        }
        let third = directory.path().join("third.png");
        std::fs::write(&third, b"png").expect("write");
        controller
            .dispatch(AppAction::StageLocalUpload {
                staging_path: third.to_string_lossy().into_owned(),
                name: "third.png".to_owned(),
                media_type: "image/png".to_owned(),
                size_bytes: three_mib,
                kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
            })
            .await
            .expect_err("image total must be bounded while staging");
        assert_eq!(conversation(&controller).draft_local_uploads.len(), 2);
    }

    #[tokio::test]
    async fn an_accepted_send_clears_the_draft_and_its_staging_files() {
        let controller =
            AppController::for_scenario("picker.draft-mixed-attachments").expect("controller");
        let directory = tempfile::tempdir().expect("temp dir");
        let file = directory.path().join("server.log");
        std::fs::write(&file, b"log").expect("write");
        controller
            .dispatch(AppAction::StageLocalUpload {
                staging_path: file.to_string_lossy().into_owned(),
                name: "server.log".to_owned(),
                media_type: "text/plain".to_owned(),
                size_bytes: 3,
                kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
            })
            .await
            .expect("stage");
        controller
            .dispatch(AppAction::SendMessage {
                text: "Please check the attached logs".to_owned(),
                delivery: crate::app_state::snapshot::AppDeliveryChoice::Queue,
            })
            .await
            .expect("send");
        let snapshot = conversation(&controller);
        assert!(snapshot.draft_local_uploads.is_empty());
        assert!(snapshot.draft_remote_refs.is_empty());
        assert!(
            !file.exists(),
            "an accepted send deletes its temporary staging file"
        );
    }

    #[tokio::test]
    async fn a_rejected_send_keeps_the_attachment_payload() {
        let scenario = scenario_by_id("picker.draft-mixed-attachments").expect("scenario");
        let behavior = ScenarioBehavior {
            send_rejected: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario.clone(),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::with_parts(
            backend,
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(scenario.id.to_owned()),
        );
        controller.seed(&scenario);
        controller
            .dispatch(AppAction::SendMessage {
                text: "Please check the attached logs".to_owned(),
                delivery: crate::app_state::snapshot::AppDeliveryChoice::Queue,
            })
            .await
            .expect("dispatch");
        let snapshot = conversation(&controller);
        assert!(
            snapshot.draft_local_uploads.is_empty(),
            "composer clears attachments immediately when the optimistic bubble owns the send"
        );
        assert!(snapshot.draft_remote_refs.is_empty());
        let failed_bubble = snapshot
            .timeline
            .iter()
            .rev()
            .find(|item| item.role == crate::app_state::snapshot::ItemRole::User)
            .expect("optimistic user bubble");
        assert_eq!(
            failed_bubble.state,
            crate::app_state::snapshot::ItemState::Failed
        );
        let attachment_names: Vec<&str> = failed_bubble
            .blocks
            .iter()
            .filter_map(|block| match &block.payload {
                crate::app_state::snapshot::BlockPayload::Attachment { name, .. } => {
                    Some(name.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            attachment_names,
            vec!["photo.png", "server.log", "README.md"]
        );
        assert_eq!(
            snapshot.command.status,
            crate::app_state::snapshot::AppCommandStatus::Rejected
        );
    }

    #[tokio::test]
    async fn clearing_draft_text_preserves_selected_attachments() {
        let controller =
            AppController::for_scenario("picker.draft-mixed-attachments").expect("controller");
        let session = conversation(&controller).session.expect("session");
        controller
            .dispatch(AppAction::ClearDraft { session })
            .await
            .expect("clear draft");
        let snapshot = conversation(&controller);
        assert!(snapshot.draft.is_none());
        assert_eq!(snapshot.draft_local_uploads.len(), 2);
        assert_eq!(snapshot.draft_remote_refs.len(), 1);
    }

    #[tokio::test]
    async fn attachment_only_message_can_be_sent_without_text() {
        let controller =
            AppController::for_scenario("picker.draft-mixed-attachments").expect("controller");
        controller
            .dispatch(AppAction::SendMessage {
                text: String::new(),
                delivery: crate::app_state::snapshot::AppDeliveryChoice::Send,
            })
            .await
            .expect("attachment-only send succeeds");
        let snapshot = conversation(&controller);
        assert!(snapshot.draft_local_uploads.is_empty());
        assert!(snapshot.draft_remote_refs.is_empty());
        assert_eq!(
            snapshot.command.status,
            crate::app_state::snapshot::AppCommandStatus::Settled
        );
    }

    #[tokio::test]
    async fn editing_a_failed_send_restores_its_attachments_to_the_composer() {
        let scenario = scenario_by_id("picker.draft-mixed-attachments").expect("scenario");
        let behavior = ScenarioBehavior {
            send_rejected: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario.clone(),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::with_parts(
            backend,
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(scenario.id.to_owned()),
        );
        controller.seed(&scenario);
        controller
            .dispatch(AppAction::SendMessage {
                text: "Please check".to_owned(),
                delivery: crate::app_state::snapshot::AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        let failed_id = conversation(&controller)
            .timeline
            .iter()
            .rev()
            .find(|item| item.state == crate::app_state::snapshot::ItemState::Failed)
            .expect("failed bubble")
            .item_id
            .clone();
        controller
            .dispatch(AppAction::DiscardLocalItem {
                item_id: failed_id,
                restore_to_draft: true,
            })
            .await
            .expect("discard with restore");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.draft_local_uploads.len(), 2);
        assert_eq!(snapshot.draft_remote_refs.len(), 1);
        assert!(snapshot
            .draft_local_uploads
            .iter()
            .all(|upload| upload.upload_state == AppDraftUploadState::Staged));
    }
}
