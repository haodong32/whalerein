//! Tauri command surface, split by responsibility.

//! Typed command interface between the tray WebViews and the Host service.

pub(crate) use std::collections::{BTreeMap, HashSet};

pub(crate) use serde::Serialize;
pub(crate) use tauri::{Emitter, State};
pub(crate) use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
pub(crate) use whalerein_hub::runtime::RuntimeSnapshot;
pub(crate) use whalerein_hub::{CatalogInstance, DiscoveredSource, HubError, InstallState};

pub(crate) use crate::products::{ProductRegistry, SetupPreparation};
pub(crate) use crate::service;
pub(crate) use crate::state::AppState;

mod account;
mod devices;
mod diagnostics;
mod pairing;
mod snapshots;
mod sources;
mod standalone;
mod views;
mod windows;

pub(crate) use account::*;
pub(crate) use devices::*;
pub(crate) use diagnostics::*;
pub(crate) use pairing::*;
pub(crate) use snapshots::*;
pub(crate) use sources::*;
pub(crate) use standalone::*;
pub(crate) use views::*;
pub(crate) use windows::*;

#[cfg(test)]
mod source_view_tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, Availability, EndpointRef, StoreKind};

    #[test]
    fn native_command_errors_keep_a_code_and_a_display_safe_message() {
        let offline = CommandError::from(HubError::Offline);
        assert_eq!(
            serde_json::to_value(offline).unwrap(),
            serde_json::json!({"code":"unavailable","message":"Agent is offline"})
        );
        let corrupt = HubError::Store(whalerein_hub::StoreError::Corrupt("private details".into()));
        let command = CommandError::from(corrupt);
        assert_eq!(command.code, "internal");
        assert_eq!(command.message, "The Hub could not complete the request.");
    }

    pub(super) fn discovered(
        product: &str,
        label: &str,
        install: InstallState,
        live: bool,
    ) -> DiscoveredSource {
        DiscoveredSource {
            product_key: product.to_string(),
            can_start: false,
            candidate: AgentCandidate {
                product: product.to_string(),
                agent_key: format!("key-{label}"),
                profile: label.to_string(),
                locator: None,
                display_hint: label.to_string(),
                instance_id: None,
                registration_key: format!("key-{label}"),
                label: label.to_string(),
                endpoint: EndpointRef {
                    fingerprint: format!("fingerprint-{label}"),
                    descriptor: String::new(),
                },
                store: StoreKind::Isolated,
                install,
                live,
            },
        }
    }

    pub(super) fn catalog_instance(
        public_id: &str,
        product: &str,
        label: &str,
        connected: bool,
        checked: bool,
    ) -> CatalogInstance {
        CatalogInstance {
            public_id: public_id.to_string(),
            product_key: product.to_string(),
            label: label.to_string(),
            availability: if connected {
                Availability::Online
            } else {
                Availability::Offline
            },
            profile: "web".into(),
            conflict: false,
            sessions: 1,
            clients: 1,
            last_seen_unix_ms: 42,
            current_instance_id: connected.then(|| "instance-1".into()),
            store: StoreKind::Isolated,
            capabilities: vec!["sessions".to_string()],
            visibility_generation: 1,
            connected,
            checked,
        }
    }

    #[test]
    fn registered_status_keeps_sharing_state_and_guards_dead_agents() {
        let ready = registered_state(true, true);
        assert_eq!(ready.status, SourceStatus::Ready);
        assert!(ready.remote_enabled);
        assert!(ready.can_toggle);
        assert_eq!(ready.detail, None);

        let off = registered_state(true, false);
        assert_eq!(off.status, SourceStatus::Off);
        assert!(!off.remote_enabled);
        assert!(off.can_toggle);
        assert_eq!(off.detail, None);

        // An offline agent can still be turned off when it was on, but a
        // switch-on that could never succeed is disabled.
        let dead_checked = registered_state(false, true);
        assert_eq!(dead_checked.status, SourceStatus::NotRunning);
        assert!(dead_checked.remote_enabled);
        assert!(dead_checked.can_toggle);
        assert_eq!(dead_checked.detail, Some("Start this agent first."));

        let dead_unchecked = registered_state(false, false);
        assert_eq!(dead_unchecked.status, SourceStatus::NotRunning);
        assert!(!dead_unchecked.remote_enabled);
        assert!(!dead_unchecked.can_toggle);
        assert_eq!(dead_unchecked.detail, Some("Start this agent first."));
    }

    #[test]
    fn source_views_serialize_the_generic_app_server_health() {
        let view = SourceView {
            id: "opencode-profile:abc".to_string(),
            product: "opencode".to_string(),
            label: "OpenCode · repo-a".to_string(),
            agent_id: None,
            profile: Some("repo-a".to_string()),
            clients: 0,
            conflict: false,
            status: "needsSetup".to_string(),
            remote_enabled: false,
            can_toggle: true,
            detail: None,
            capabilities: Vec::new(),
            app_server: Some(whalerein_hub_app_server::AppServerHealth {
                state: whalerein_hub_app_server::AppServerState::Missing,
                bundled_version: "0.1.0",
                installed_version: None,
                running_version: None,
                detail: None,
                repairable: true,
            }),
        };
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            serde_json::json!({
                "id": "opencode-profile:abc",
                "product": "opencode",
                "label": "OpenCode · repo-a",
                "agentId": null,
                "profile": "repo-a",
                "clients": 0,
                "conflict": false,
                "status": "needsSetup",
                "remoteEnabled": false,
                "canToggle": true,
                "detail": null,
                "capabilities": [],
                "appServer": {
                    "state": "missing",
                    "bundledVersion": "0.1.0",
                    "installedVersion": null,
                    "runningVersion": null,
                    "detail": null,
                    "repairable": true,
                }
            })
        );

        // The generic health enum keeps the camelCase contract the UI already
        // consumes for DSH rows.
        for (state, expected) in [
            (whalerein_hub_app_server::AppServerState::Missing, "missing"),
            (whalerein_hub_app_server::AppServerState::Update, "update"),
            (whalerein_hub_app_server::AppServerState::Restart, "restart"),
            (
                whalerein_hub_app_server::AppServerState::Unhealthy,
                "unhealthy",
            ),
            (
                whalerein_hub_app_server::AppServerState::Conflict,
                "conflict",
            ),
            (whalerein_hub_app_server::AppServerState::Ready, "ready"),
        ] {
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::Value::String(expected.into()),
                "{state:?}"
            );
        }
    }

    #[test]
    fn candidate_status_maps_every_supported_product_state() {
        let dsh_ready = candidate_state("dsh", &InstallState::Installed, true);
        assert_eq!(dsh_ready.status, SourceStatus::Off);
        assert!(dsh_ready.can_toggle);
        assert_eq!(dsh_ready.detail, None);

        let dsh_restart = candidate_state("dsh", &InstallState::Installed, false);
        assert_eq!(dsh_restart.status, SourceStatus::NeedsRestart);
        assert!(!dsh_restart.can_toggle);
        assert_eq!(
            dsh_restart.detail,
            Some(
                "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough."
            )
        );

        let dsh_setup = candidate_state("dsh", &InstallState::InstalledWithoutPlugin, true);
        assert_eq!(dsh_setup.status, SourceStatus::NeedsSetup);
        assert!(dsh_setup.can_toggle);
        assert_eq!(
            dsh_setup.detail,
            Some("Set up @whalerein/dsh-app-server for this profile.")
        );

        let dsh_idle = candidate_state("dsh", &InstallState::InstalledWithoutPlugin, false);
        assert_eq!(dsh_idle.status, SourceStatus::NeedsSetup);
        assert!(dsh_idle.can_toggle);
        assert_eq!(
            dsh_idle.detail,
            Some("Set up @whalerein/dsh-app-server for this profile.")
        );

        let dsh_unsupported = candidate_state("dsh", &InstallState::Unsupported, true);
        assert_eq!(dsh_unsupported.status, SourceStatus::Unsupported);
        assert!(!dsh_unsupported.can_toggle);

        let opencode_setup =
            candidate_state("opencode", &InstallState::InstalledWithoutPlugin, false);
        assert_eq!(opencode_setup.status, SourceStatus::NeedsSetup);
        assert!(opencode_setup.can_toggle);
        assert_eq!(
            opencode_setup.detail,
            Some("Set up @whalerein/opencode-app-server for OpenCode.")
        );
        assert_eq!(
            candidate_state("opencode", &InstallState::Installed, false).status,
            SourceStatus::NeedsRestart
        );
        assert_eq!(
            candidate_state("opencode", &InstallState::NotInstalled, false).status,
            SourceStatus::Unsupported
        );

        assert_eq!(
            candidate_state("codex", &InstallState::Installed, true).status,
            SourceStatus::Off
        );
        assert_eq!(
            candidate_state("codex", &InstallState::Installed, false).status,
            SourceStatus::Off
        );
        assert_eq!(
            candidate_state("codex", &InstallState::NotInstalled, false).status,
            SourceStatus::NeedsSetup
        );
        assert_eq!(
            candidate_state("other", &InstallState::Installed, true).status,
            SourceStatus::Unsupported
        );

        // Only ready / off / needsSetup may be toggled. An installed Codex is
        // always a plain switch: its adapter starts the runtime on demand.
        assert!(dsh_idle.can_toggle);
        assert!(candidate_state("codex", &InstallState::Installed, false).can_toggle);
        for state in [
            dsh_restart,
            dsh_unsupported,
            candidate_state("opencode", &InstallState::Installed, false),
            candidate_state("opencode", &InstallState::NotInstalled, false),
            candidate_state("codex", &InstallState::NotInstalled, false),
            candidate_state("other", &InstallState::Installed, true),
        ] {
            assert!(!state.can_toggle);
        }
    }

    fn fixture_agent(source: &DiscoveredSource) -> Option<String> {
        (source.candidate.agent_key == "key-DSH · web · :3080").then(|| "public-dsh".into())
    }

    #[test]
    fn a_dormant_codex_is_a_plain_switchable_row() {
        let mut source = discovered("codex", "Codex", InstallState::Installed, false);
        let views = build_views(&[source.clone()], &[], |_| None);
        assert_eq!(views[0].status, "off");
        assert!(views[0].can_toggle);
        assert!(!views[0].remote_enabled);
        source.can_start = true;
        let views = build_views(&[source], &[], |_| None);
        assert_eq!(views[0].status, "off");
        assert!(views[0].can_toggle);
        assert!(!views[0].remote_enabled);
    }

    #[test]
    fn list_rows_use_public_ids_and_hide_duplicate_candidates() {
        let label = "DSH · web · :3080";
        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let candidates = vec![
            discovered("dsh", label, InstallState::Installed, true),
            discovered("codex", "Codex", InstallState::Installed, true),
            discovered(
                "dsh",
                "DSH · work · :3081",
                InstallState::InstalledWithoutPlugin,
                true,
            ),
        ];

        let views = build_views(&candidates, &catalog, fixture_agent);
        assert_eq!(views.len(), 3);

        // Catalog rows come first with the public id and registry capabilities.
        assert_eq!(views[0].id, "public-dsh");
        assert_eq!(views[0].status, "ready");
        assert!(views[0].remote_enabled);
        assert_eq!(views[0].capabilities, vec!["sessions".to_string()]);

        // DSH uses its profile key; the Codex control keeps its registration key.
        assert_eq!(views[1].id, "key-Codex");
        assert_eq!(views[1].product, "codex");
        assert_eq!(views[1].status, "off");
        assert!(!views[1].remote_enabled);
        assert!(views[1].can_toggle);

        assert_eq!(views[2].id, source_owner_id(&candidates[2]));
        let mut with_live_endpoint = candidates[2].clone();
        with_live_endpoint.candidate.registration_key = "dsh-app-server-registration".into();
        assert_eq!(views[2].id, source_owner_id(&with_live_endpoint));
        assert_eq!(views[2].status, "needsSetup");
        assert!(views[2].can_toggle);
    }

    #[test]
    fn product_owned_setup_rows_show_their_setup_state_without_an_agent_key() {
        let mut setup = discovered(
            "opencode",
            "OpenCode",
            InstallState::InstalledWithoutPlugin,
            false,
        );
        // The engine's installation-wide setup row carries no durable identity.
        setup.candidate.agent_key.clear();
        setup.candidate.registration_key = "opencode-setup".into();
        let views = build_views(std::slice::from_ref(&setup), &[], |_| None);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, source_owner_id(&setup));
        assert_eq!(views[0].id, "opencode-setup");
        assert_eq!(views[0].product, "opencode");
        assert_eq!(views[0].status, "needsSetup");
        assert!(views[0].can_toggle);
        assert!(!views[0].remote_enabled);
        assert_eq!(
            views[0].detail.as_deref(),
            Some("Set up @whalerein/opencode-app-server for OpenCode.")
        );

        let mut installed = setup.clone();
        installed.candidate.install = InstallState::Installed;
        let views = build_views(&[installed], &[], |_| None);
        assert_eq!(views[0].status, "needsRestart");
        assert!(!views[0].can_toggle);
        assert_eq!(
            views[0].detail.as_deref(),
            Some(
                "Quit and reopen OpenCode to finish setup. Restarting WhaleRein Hub is not enough."
            )
        );

        let mut missing = setup.clone();
        missing.candidate.install = InstallState::NotInstalled;
        let views = build_views(&[missing], &[], |_| None);
        assert_eq!(views[0].status, "unsupported");
        assert!(!views[0].can_toggle);
        assert_eq!(
            views[0].detail.as_deref(),
            Some("OpenCode is not installed on this device.")
        );

        // DSH keeps today's identity guard for a keyless live candidate.
        let mut dsh = discovered("dsh", "DSH · orphan", InstallState::Installed, true);
        dsh.candidate.agent_key.clear();
        let views = build_views(&[dsh], &[], |_| None);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].status, "identityUnstable");
        assert!(!views[0].can_toggle);
    }

    #[test]
    fn dsh_exit_updates_owner_rows_on_the_first_discovery() {
        let label = "DSH · web · :3080";
        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let offline = discovered("dsh", label, InstallState::Installed, false);

        for candidates in [Vec::new(), vec![offline]] {
            let rows = build_views(&candidates, &catalog, fixture_agent);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status, "notRunning");
            assert!(rows[0].remote_enabled);
            assert!(rows[0].can_toggle);
        }
    }

    #[test]
    fn connected_registration_with_missing_plugin_is_an_error_state() {
        let label = "DSH · web · :3080";
        let candidates = vec![discovered(
            "dsh",
            label,
            InstallState::InstalledWithoutPlugin,
            true,
        )];

        // Checked: the remote switch is still on, so it must stay toggleable
        // or the owner could never turn a broken agent off.
        let checked = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let views = build_views(&candidates, &checked, fixture_agent);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].status, "error");
        assert!(views[0].remote_enabled);
        assert!(views[0].can_toggle);
        assert_eq!(
            views[0].detail.as_deref(),
            Some("Remote control is still on. Turn it off, or restart this agent and retry.")
        );

        // Unchecked: there is nothing to turn off, so the switch stays disabled.
        let unchecked = vec![catalog_instance("public-dsh", "dsh", label, true, false)];
        let views = build_views(&candidates, &unchecked, fixture_agent);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].status, "error");
        assert!(!views[0].remote_enabled);
        assert!(!views[0].can_toggle);
        assert_eq!(
            views[0].detail.as_deref(),
            Some("This agent reported an inconsistent state. Restart it and retry.")
        );
    }

    #[test]
    fn restart_override_updates_or_keeps_the_row_visible() {
        let label = "DSH · web · :3080";
        let source = discovered("dsh", label, InstallState::Installed, false);

        let kept = mark_needs_restart(Vec::new(), &source, None);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "dsh-profile:key-DSH · web · :3080");
        assert_eq!(kept[0].status, "needsRestart");
        assert!(!kept[0].remote_enabled);
        assert!(!kept[0].can_toggle);
        assert_eq!(
            kept[0].detail.as_deref(),
            Some(
                "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough."
            )
        );

        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let updated = mark_needs_restart(
            build_views(&[], &catalog, fixture_agent),
            &source,
            Some("public-dsh"),
        );
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].id, "public-dsh");
        assert_eq!(updated[0].status, "needsRestart");
        assert!(!updated[0].remote_enabled);
    }

    #[test]
    fn unregistered_ids_resolve_to_nothing_so_disabling_is_idempotent() {
        let label = "DSH · web · :3080";
        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let source = discovered("dsh", label, InstallState::Installed, true);

        assert_eq!(
            registered_agent_id(&catalog, "public-dsh", None).as_deref(),
            Some("public-dsh")
        );
        assert_eq!(
            registered_agent_id(&catalog, &source_owner_id(&source), fixture_agent(&source))
                .as_deref(),
            Some("public-dsh")
        );
        // A never-registered id has no checked flag to clear, so
        // disable_source recomputes the unchanged list.
        assert_eq!(
            registered_agent_id(
                &catalog,
                "unknown",
                fixture_agent(&discovered(
                    "dsh",
                    "DSH · other",
                    InstallState::Installed,
                    true
                ))
            ),
            None
        );
        assert_eq!(registered_agent_id(&[], "unknown", None), None);
    }
}

#[cfg(test)]
mod command_tests {
    use super::source_view_tests::{catalog_instance, discovered};
    use super::*;
    use std::sync::Arc;

    use crate::service::Mode;
    use crate::test_support::{start_runtime_without_authority, MockApp};
    use tauri::Manager;
    use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
    use whalerein_hub::StoreKind;

    fn synthetic_hub(state: &AppState) -> Arc<whalerein_hub::Hub> {
        let hub = state.hub().expect("hub");
        hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
            SyntheticInstanceSpec::new(
                "synthetic-registration",
                "Synthetic · web",
                "synthetic-fingerprint",
                StoreKind::Isolated,
            ),
        ])))
        .expect("adapter registration");
        hub
    }

    #[test]
    fn every_hub_failure_maps_to_a_display_safe_code() {
        use whalerein_hub::{StoreError, ValueError};
        let cases: Vec<(HubError, &str)> = vec![
            (HubError::StateLocked, "busy"),
            (HubError::Busy, "busy"),
            (HubError::Closed, "unavailable"),
            (HubError::NoAuthority, "unavailable"),
            (HubError::Offline, "unavailable"),
            (HubError::IdentityUnstable, "unavailable"),
            (HubError::InstanceUnavailable, "unavailable"),
            (HubError::Unauthorized, "forbidden"),
            (HubError::RightDenied, "forbidden"),
            (HubError::UnclassifiedOperation, "forbidden"),
            (HubError::ScopeDenied, "forbidden"),
            (HubError::NotChecked, "forbidden"),
            (HubError::Revoked, "revoked"),
            (HubError::RecoveryRequired, "pairing_required"),
            (HubError::PairingRequired, "pairing_required"),
            (HubError::InvitationInvalid, "pairing_required"),
            (
                HubError::ProtocolMismatch {
                    offered: 1,
                    expected: 2,
                },
                "version_incompatible",
            ),
            (HubError::UnsupportedSchema, "version_incompatible"),
            (
                HubError::OperationConflict("request".to_string()),
                "conflict",
            ),
            (HubError::AgentConflict, "conflict"),
            (HubError::StaleTarget, "conflict"),
            (HubError::ApprovalGuardMismatch, "conflict"),
            (HubError::AlreadyDecided, "conflict"),
            (HubError::InstanceNotFound, "not_found"),
            (HubError::SessionNotFound, "not_found"),
            (HubError::AttachmentNotFound, "not_found"),
            (HubError::ApprovalNotFound, "not_found"),
            (HubError::QuestionNotFound, "not_found"),
            (HubError::Unsupported, "unsupported"),
            (HubError::Expired, "expired"),
            (HubError::AuthorityModeMismatch, "invalid_argument"),
            (HubError::SelectionRequired, "invalid_argument"),
            (
                HubError::InvalidRequest("request".to_string()),
                "invalid_argument",
            ),
            (
                HubError::ValueError(ValueError::new("value")),
                "invalid_argument",
            ),
            (
                HubError::AttachmentRejected("rejected".to_string()),
                "invalid_argument",
            ),
            (
                HubError::Store(StoreError::Corrupt("private details".to_string())),
                "internal",
            ),
            (HubError::Adapter("private details".to_string()), "internal"),
            (
                HubError::Io(std::io::Error::other("private details")),
                "internal",
            ),
            (HubError::SourceResponseTooLarge, "payload_too_large"),
            (HubError::SourceUnauthorized, "forbidden"),
        ];
        for (error, code) in cases {
            let view = CommandError::from(error);
            assert_eq!(view.code, code, "{}", view.message);
            assert!(!view.message.is_empty());
        }
        let busy = CommandError::from(HubError::Store(StoreError::Corrupt("private".into())));
        assert_eq!(busy.message, "The Hub could not complete the request.");
        assert_eq!(
            CommandError::from("plain failure".to_string()).code,
            "operation_failed"
        );
        assert_eq!(
            String::from(CommandError::from("plain failure")),
            "plain failure"
        );
    }

    #[tokio::test]
    async fn native_commands_project_the_runtime() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let snapshot = super::runtime_snapshot(state.clone()).expect("snapshot");
        assert!(snapshot.schema_version >= 1);
        assert!(snapshot.generated_at_unix_ms > 0);
        let owner = super::owner_snapshot(state.clone()).expect("owner snapshot");
        assert_eq!(owner.runtime.schema_version, snapshot.schema_version);
        assert!(owner.clients.is_empty());
        let error = super::owner_agent_incarnation(state.clone(), "missing".to_string())
            .expect_err("unknown incarnation");
        assert_eq!(error.code, "not_found");
        let hub = synthetic_hub(state.inner());
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        let incarnation =
            super::owner_agent_incarnation(state.clone(), registered.public_id.clone())
                .expect("incarnation lookup")
                .expect("attached incarnation");
        assert!(!incarnation.current_instance_id.is_empty());
        let endpoint = super::diagnostics_endpoint(state.clone()).expect("endpoint");
        if let Some(endpoint) = endpoint.endpoint {
            let address: std::net::SocketAddr = endpoint.parse().expect("address");
            assert!(address.ip().is_loopback());
        }
        assert_eq!(super::service_settings(state.clone()).mode, "standalone");
        assert_eq!(
            super::sign_in_status(state.clone()).state,
            crate::auth::SignInState::Idle
        );
        let _ = super::cancel_cloud_sign_in(app.handle(), state.clone());
        let rows = super::list_sources(state.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].product, "synthetic");
        assert_eq!(rows[0].status, "off");
        assert_eq!(
            super::open_logs_folder(state.clone()).unwrap_err().message,
            "The Hub logs folder is unavailable."
        );
        std::fs::create_dir_all(app.state_dir().join("logs")).unwrap();
        // The folder exists; opening it is delegated to the OS and not asserted.
        assert!(super::open_external_url("not a url".to_string()).is_err());
    }

    #[tokio::test]
    async fn source_listing_and_toggling_use_real_discovery_and_attachment() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        let hub = synthetic_hub(state.inner());
        let rows = super::list_sources(state.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "synthetic-registration");
        assert_eq!(rows[0].product, "synthetic");
        assert_eq!(rows[0].status, "unsupported");
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("This agent type is not supported yet.")
        );
        assert!(!hub
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));

        let enabled = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "synthetic-registration".to_string(),
            true,
        )
        .await
        .expect("enable");
        assert_eq!(enabled.len(), 1);
        let registered = hub.owner_catalog().unwrap();
        assert_eq!(registered.len(), 1);
        assert_eq!(enabled[0].id, registered[0].public_id);
        assert_eq!(
            enabled[0].agent_id.as_deref(),
            Some(registered[0].public_id.as_str())
        );
        assert!(hub
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));

        let disabled = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "synthetic-registration".to_string(),
            false,
        )
        .await
        .expect("disable");
        assert_eq!(disabled.len(), 1);
        assert!(!hub
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));

        // An unknown id cannot be enabled, but disabling it is idempotent.
        let error = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "missing".to_string(),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "This agent is not available. Refresh and try again."
        );
        super::set_source_remote_enabled(app.handle(), state.clone(), "missing".to_string(), false)
            .await
            .unwrap();
    }

    async fn access_server(
        status: &'static str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let body = body.to_owned();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            crate::test_support::http::read_http_request(&mut stream)
                .await
                .expect("complete request");
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        (format!("http://{address}"), task)
    }

    struct HeldAccessServer {
        origin: String,
        request_seen: tokio::sync::oneshot::Receiver<()>,
        release: Arc<tokio::sync::Notify>,
        server: tokio::task::JoinHandle<()>,
    }

    /// One Access invitation response that stays pending until the test
    /// releases it. Both the Access request and the response body carry
    /// distinct values so the installed attempt can be identified.
    async fn held_access_server(expires_at_unix_ms: i64, token: &str) -> HeldAccessServer {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (request_seen, seen) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let release_server = Arc::clone(&release);
        let token = token.to_owned();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            crate::test_support::http::read_http_request(&mut stream)
                .await
                .expect("pairing invitation request");
            request_seen.send(()).unwrap();
            release_server.notified().await;
            let body = format!(
                r#"{{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token={token}","expiresAtUnixMs":{expires_at_unix_ms}}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        HeldAccessServer {
            origin,
            request_seen: seen,
            release,
            server,
        }
    }

    async fn wait_for_pairing_epoch(state: &AppState, expected: u64) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.pairing_epoch() != expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for pairing epoch {expected}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    fn pending_pairing_expiry(state: &AppState) -> Option<i64> {
        state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|entry| entry.expires_at_unix_ms)
    }

    #[tokio::test]
    async fn access_pairing_uses_the_configured_access_service() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let pairing_uri = "whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token";
        let (origin, server) = access_server(
            "200 OK",
            &format!(
                r#"{{"token":"t","hostId":"access-host","pairingUri":"{pairing_uri}","expiresAtUnixMs":9999999999999}}"#
            ),
        )
        .await;
        let view = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("access-host".into()))),
        )
        .await
        .expect("access invitation");
        assert_eq!(
            view.invitation,
            format!(
                "{pairing_uri}&fp={}",
                state.identity().expect("identity").fingerprint()
            )
        );
        assert_eq!(view.expires_at_unix_ms, Some(9999999999999));
        assert_eq!(
            Some(view.fingerprint),
            state.identity().map(|identity| identity.fingerprint())
        );
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        server.await.unwrap();
        super::cancel_standalone_pairing(app.handle()).unwrap();
        assert_eq!(super::pairing_status(state).state, "idle");
    }

    #[tokio::test]
    async fn pairing_requires_a_connected_self_hosted_server() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        // No relay composed yet: refuse before minting anything.
        let relay_error = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some(("http://127.0.0.1:1".into(), Some("access-host".into()))),
        )
        .await
        .map(|_| ())
        .expect_err("relay is required");
        assert_eq!(relay_error.code, "unavailable");
        assert!(
            relay_error.message.contains("relay is not connected"),
            "{}",
            relay_error.message
        );
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        // A composed relay without a persisted server binding still refuses: the
        // enrollment is the only source of the Access origin and Host id.
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let missing_enrollment = super::begin_pairing(app.handle(), state.clone(), None)
            .await
            .map(|_| ())
            .expect_err("a self-hosted enrollment is required");
        assert_eq!(missing_enrollment.code, "unavailable");
        assert!(
            missing_enrollment
                .message
                .contains("Connect a self-hosted server"),
            "{}",
            missing_enrollment.message
        );
        assert!(
            !missing_enrollment.message.contains("WHALEREIN_HUB_ACCESS"),
            "the retired environment provisioning must not be named"
        );
        assert_eq!(super::pairing_status(state).state, "idle");
    }

    #[tokio::test]
    async fn access_pairing_falls_back_to_installation_id_and_reports_rejection() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        // When the host override is absent or whitespace-only, Access pairing
        // falls back to the runtime installation id (matching WebSocket
        // transport host-id resolution) instead of failing with a missing-id
        // error.
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"fallback","hostId":"test-installation","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1&token=fallback","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let view = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("   ".into()))),
        )
        .await
        .expect("fallback to installation id");
        assert!(view.invitation.contains("token=fallback"));
        server.await.unwrap();

        let (origin, server) = access_server("500 Internal Server Error", "{}").await;
        let error = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("  access-host  ".into()))),
        )
        .await
        .map(|_| ())
        .expect_err("access rejected");
        assert_eq!(error.code, "unavailable");
        assert_eq!(
            error.message,
            "Access could not create the pairing invitation. Check that the self-hosted server is online and this computer is enrolled."
        );
        assert_eq!(super::pairing_status(state).state, "idle");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn standalone_pairing_shows_the_host_identity_fingerprint() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"t","hostId":"test-installation","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=test-installation&token=fixture-token","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let expected = state.identity().expect("identity").fingerprint();
        let view = super::begin_pairing(app.handle(), state.clone(), Some((origin, None)))
            .await
            .expect("pairing invitation");
        server.await.unwrap();
        assert_eq!(
            view.fingerprint.to_ascii_lowercase(),
            expected.to_ascii_lowercase()
        );
        assert_eq!(view.fingerprint.len(), 64);
        assert!(view
            .fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()));
        super::cancel_standalone_pairing(app.handle()).unwrap();
    }

    #[tokio::test]
    async fn pairing_lifecycle_moves_from_idle_to_waiting_and_cancelled() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let view = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("access-host".into()))),
        )
        .await
        .expect("pairing invitation");
        server.await.unwrap();
        assert!(view.invitation.starts_with("whalerein://pair?v=1&"));
        assert_eq!(
            view.fingerprint,
            state.identity().expect("identity").fingerprint()
        );
        assert!(view.expires_at_unix_ms.unwrap() > whalerein_hub::util::now_unix_ms());
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");

        super::cancel_standalone_pairing(app.handle()).unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: 1,
                paired: None,
            });
        let expired = super::pairing_status(state.clone());
        assert_eq!(expired.state, "expired");
        assert_eq!(
            expired.detail.as_deref(),
            Some("The invitation expired; create a new one.")
        );
        state.clear_pending_pairing();
        assert_eq!(super::pairing_status(state).state, "idle");
    }

    #[tokio::test]
    async fn switching_modes_clears_pending_pairing() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("access-host".into()))),
        )
        .await
        .expect("access invitation");
        server.await.unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");

        super::switch_service_mode(
            app.handle(),
            state.clone(),
            "cloud".to_string(),
            "production".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        super::switch_service_mode(
            app.handle(),
            state.clone(),
            "standalone".to_string(),
            "production".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");
    }

    #[tokio::test]
    async fn switching_modes_during_invitation_mint_leaves_pairing_idle() {
        use tokio::io::AsyncWriteExt as _;

        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();

        // Hold the Access response until the mode switch has completed so the
        // in-flight `begin_pairing` call resumes on a Cloud-selected Hub.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (request_seen, seen) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let release_server = Arc::clone(&release);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            crate::test_support::http::read_http_request(&mut stream)
                .await
                .expect("pairing invitation request");
            request_seen.send(()).unwrap();
            release_server.notified().await;
            let body = r#"{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token","expiresAtUnixMs":4102444800000}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let begin_handle = app.handle();
        let begin = tokio::spawn(async move {
            let handle = begin_handle;
            let state = handle.state::<AppState>();
            super::begin_pairing(
                handle.clone(),
                state,
                Some((origin, Some("access-host".into()))),
            )
            .await
        });
        seen.await.expect("Access request started");
        super::switch_service_mode(
            app.handle(),
            state.clone(),
            "cloud".to_string(),
            "production".to_string(),
        )
        .await
        .expect("mode switch");
        release.notify_one();
        let invitation = begin.await.expect("pairing task");
        server.await.unwrap();

        assert!(
            invitation.is_err(),
            "an invitation minted for the previous selection must not be installed"
        );
        assert_eq!(
            super::pairing_status(state).state,
            "idle",
            "the mode switch must not leave a stale invitation observable"
        );
    }

    #[tokio::test]
    async fn server_rebind_during_invitation_mint_leaves_pairing_idle() {
        use tokio::io::AsyncWriteExt as _;

        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(&app, crate::test_support::local_profile())
            .await
            .unwrap();

        // Hold the Access response until the relay edit has completed so the
        // in-flight mint resumes with an invitation for the previous relay.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (request_seen, seen) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let release_server = Arc::clone(&release);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            crate::test_support::http::read_http_request(&mut stream)
                .await
                .expect("pairing invitation request");
            request_seen.send(()).unwrap();
            release_server.notified().await;
            let body = r#"{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token","expiresAtUnixMs":4102444800000}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let begin_handle = app.handle();
        let begin = tokio::spawn(async move {
            let handle = begin_handle;
            let state = handle.state::<AppState>();
            super::begin_pairing(
                handle.clone(),
                state,
                Some((origin, Some("access-host".into()))),
            )
            .await
        });
        seen.await.expect("Access request started");
        crate::test_support::connect_profile(
            &app,
            crate::test_support::standalone_profile("wss://relay.example.test/v1/ws"),
        )
        .await
        .expect("server rebind");
        release.notify_one();
        let invitation = begin.await.expect("pairing task");
        server.await.unwrap();

        assert!(
            invitation.is_err(),
            "an invitation minted for the previous server must not be installed"
        );
        assert_eq!(
            super::pairing_status(state).state,
            "idle",
            "a server rebind must not leave a stale invitation observable"
        );
    }

    /// Pause a mode switch after its pairing clear and before its runtime
    /// reconfigure, then mint an invitation inside that window. The mint owns
    /// the newer epoch, so only a selection revalidation can reject it once the
    /// switch completes.
    #[tokio::test]
    async fn mode_switch_inside_invitation_mint_window_keeps_pairing_idle() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(&app, crate::test_support::local_profile())
            .await
            .unwrap();
        let HeldAccessServer {
            origin,
            request_seen,
            release,
            server,
        } = held_access_server(4_102_444_800_000, "stale-mode").await;

        let transition = runtime.hold_transition_for_test().await;
        let switch_handle = app.handle();
        let switch = tokio::spawn(async move {
            let state = switch_handle.state::<AppState>();
            super::switch_service_mode(
                switch_handle.clone(),
                state,
                "cloud".to_string(),
                "production".to_string(),
            )
            .await
        });
        // Configuring the initial relay consumed epoch 1; the mode switch
        // clears to epoch 2 and the in-flight mint clears to epoch 3.
        wait_for_pairing_epoch(state.inner(), 2).await;

        let begin_handle = app.handle();
        let begin = tokio::spawn(async move {
            let state = begin_handle.state::<AppState>();
            super::begin_pairing(
                begin_handle.clone(),
                state,
                Some((origin, Some("access-host".into()))),
            )
            .await
        });
        request_seen.await.expect("Access request started");
        assert_eq!(
            state.pairing_epoch(),
            3,
            "the mint must own the epoch newer than the switch's clear"
        );

        drop(transition);
        switch.await.expect("switch task").expect("mode switch");
        assert_eq!(state.service_settings().mode, "cloud");

        release.notify_one();
        let invitation = begin.await.expect("pairing task");
        server.await.unwrap();

        assert_eq!(
            super::pairing_status(state.clone()).state,
            "idle",
            "a Cloud-selected Hub must not expose a Standalone invitation"
        );
        assert!(
            invitation.is_err(),
            "an invitation minted for the pre-switch selection must not be installed"
        );

        // A fresh mint for the current selection still installs after the
        // switch completes.
        super::switch_service_mode(
            app.handle(),
            state.clone(),
            "standalone".to_string(),
            "production".to_string(),
        )
        .await
        .expect("switch back to Standalone");
        let (fresh_origin, fresh_server) = access_server(
            "200 OK",
            r#"{"token":"fresh","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fresh","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let fresh = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((fresh_origin, Some("access-host".into()))),
        )
        .await
        .expect("a mint for the current selection must install");
        fresh_server.await.unwrap();
        assert!(fresh.invitation.contains("token=fresh"));
        assert_eq!(super::pairing_status(state).state, "waiting");
    }

    #[tokio::test]
    async fn server_rebind_inside_invitation_mint_window_keeps_pairing_idle() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(&app, crate::test_support::local_profile())
            .await
            .unwrap();
        let HeldAccessServer {
            origin,
            request_seen,
            release,
            server,
        } = held_access_server(4_102_444_800_000, "stale-relay").await;

        let transition = runtime.hold_transition_for_test().await;
        let switch_handle = app.handle();
        let switched_profile =
            crate::test_support::standalone_profile("wss://relay.example.test/v1/ws");
        let switch = tokio::spawn(async move {
            let state = switch_handle.state::<AppState>();
            state
                .connect_standalone_server(switch_handle.clone(), switched_profile, None)
                .await
        });
        // Configuring the initial server consumed epoch 1; the rebind to the new
        // server is epoch 2 and the in-flight mint clears to epoch 3.
        wait_for_pairing_epoch(state.inner(), 2).await;

        let begin_handle = app.handle();
        let begin = tokio::spawn(async move {
            let state = begin_handle.state::<AppState>();
            super::begin_pairing(
                begin_handle.clone(),
                state,
                Some((origin, Some("access-host".into()))),
            )
            .await
        });
        request_seen.await.expect("Access request started");
        assert_eq!(
            state.pairing_epoch(),
            3,
            "the mint must own the epoch newer than the server rebind's clear"
        );

        drop(transition);
        switch.await.expect("switch task").expect("server rebind");
        assert_eq!(
            state
                .service_settings()
                .standalone
                .as_ref()
                .map(|server| server.access_origin.as_str()),
            Some("https://relay.example.test")
        );

        release.notify_one();
        let invitation = begin.await.expect("pairing task");
        server.await.unwrap();

        assert_eq!(
            super::pairing_status(state.clone()).state,
            "idle",
            "a server rebind must not leave an invitation for the old server observable"
        );
        assert!(
            invitation.is_err(),
            "an invitation minted for the previous server must not be installed"
        );

        // A fresh mint bound to the newly selected server still installs.
        let (fresh_origin, fresh_server) = access_server(
            "200 OK",
            r#"{"token":"fresh","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fresh","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let fresh = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((fresh_origin, Some("access-host".into()))),
        )
        .await
        .expect("a mint for the current selection must install");
        fresh_server.await.unwrap();
        assert!(fresh.invitation.contains("token=fresh"));
        assert_eq!(super::pairing_status(state).state, "waiting");
    }

    #[tokio::test]
    async fn cancel_during_invitation_mint_keeps_pairing_idle() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(&app, crate::test_support::local_profile())
            .await
            .unwrap();
        let HeldAccessServer {
            origin,
            request_seen,
            release,
            server,
        } = held_access_server(4_102_444_800_000, "cancelled").await;

        let begin_handle = app.handle();
        let begin = tokio::spawn(async move {
            let state = begin_handle.state::<AppState>();
            super::begin_pairing(
                begin_handle.clone(),
                state,
                Some((origin, Some("access-host".into()))),
            )
            .await
        });
        request_seen.await.expect("Access request started");
        // Cancel while the Access response is still in flight.
        super::cancel_standalone_pairing(app.handle()).unwrap();
        release.notify_one();
        let invitation = begin.await.expect("pairing task");
        server.await.unwrap();

        assert_eq!(
            super::pairing_status(state.clone()).state,
            "idle",
            "a cancelled mint must not leave an invitation observable"
        );
        assert!(
            invitation.is_err(),
            "a cancelled invitation must not be installed"
        );
    }

    // Two attempts park inside `clear_pending_pairing` on the held pending
    // mutex; extra workers keep the test and its timer runnable while they do.
    // Holding the std mutex across the awaits is the interleaving under test.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_pairing_mints_keep_the_newer_attempt() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();

        let HeldAccessServer {
            origin: older_origin,
            request_seen: older_seen,
            release: older_release,
            server: older_server,
        } = held_access_server(4_102_444_800_000, "older").await;
        let HeldAccessServer {
            origin: newer_origin,
            request_seen: newer_seen,
            release: newer_release,
            server: newer_server,
        } = held_access_server(4_102_444_801_000, "newer").await;

        // Hold the pending-entry lock while both attempts clear. Each then
        // reaches the epoch read while the other has already advanced it, so
        // both capture the same epoch unless the clear returns its own epoch.
        let pending = state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let older_handle = app.handle();
        let older_task = tokio::spawn(async move {
            let state = older_handle.state::<AppState>();
            super::begin_pairing(
                older_handle.clone(),
                state,
                Some((older_origin, Some("access-host".into()))),
            )
            .await
        });
        wait_for_pairing_epoch(state.inner(), 1).await;
        let newer_handle = app.handle();
        let newer_task = tokio::spawn(async move {
            let state = newer_handle.state::<AppState>();
            super::begin_pairing(
                newer_handle.clone(),
                state,
                Some((newer_origin, Some("access-host".into()))),
            )
            .await
        });
        wait_for_pairing_epoch(state.inner(), 2).await;
        drop(pending);

        older_seen.await.expect("older Access request");
        newer_seen.await.expect("newer Access request");

        // The newer mint completes first; the older mint responds last and must
        // not replace the newer invitation.
        newer_release.notify_one();
        let newer_result = newer_task.await.expect("newer pairing task");
        assert!(newer_result.is_ok(), "the newer attempt must install");
        assert_eq!(
            pending_pairing_expiry(state.inner()),
            Some(4_102_444_801_000),
            "the newer invitation must be the pending attempt"
        );

        older_release.notify_one();
        let older_result = older_task.await.expect("older pairing task");
        assert!(
            older_result.is_err(),
            "the superseded mint must not overwrite the newer invitation"
        );
        assert_eq!(
            pending_pairing_expiry(state.inner()),
            Some(4_102_444_801_000),
            "the older invitation must not replace the newer attempt"
        );
        older_server.await.unwrap();
        newer_server.await.unwrap();
    }

    #[tokio::test]
    async fn signing_out_clears_pending_pairing() {
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 60_000,
                paired: Some(crate::state::PairedOutcome {
                    display_name: "New phone".to_string(),
                }),
            });
        assert_eq!(super::pairing_status(state.clone()).state, "paired");
        super::sign_out_cloud(app.handle(), state.clone())
            .await
            .unwrap();
        assert_eq!(super::pairing_status(state).state, "idle");
    }

    #[test]
    fn paired_outcome_is_epoch_guarded_and_reports_the_device_name() {
        let app = MockApp::new();
        let state = app.state();
        let now = whalerein_hub::util::now_unix_ms();
        // A completion with no current invitation has nothing to annotate.
        let epoch = state.clear_pending_pairing();
        assert!(!state.record_paired_outcome_for_epoch(
            epoch,
            crate::state::PairedOutcome {
                display_name: "New phone".to_string(),
            },
        ));

        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: now + 60_000,
                paired: None,
            });
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        assert!(state.record_paired_outcome_for_epoch(
            epoch,
            crate::state::PairedOutcome {
                display_name: "New phone".to_string(),
            },
        ));
        let paired = super::pairing_status(state.clone());
        assert_eq!(paired.state, "paired");
        assert_eq!(paired.detail.as_deref(), Some("Paired with New phone."));
        // Reading the status does not consume the terminal outcome.
        assert_eq!(super::pairing_status(state.clone()).state, "paired");

        // A committed pairing outlives the invitation deadline.
        state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_mut()
            .expect("pending pairing")
            .expires_at_unix_ms = 1;
        assert_eq!(super::pairing_status(state.clone()).state, "paired");

        // A completion for an invitation that a close has already invalidated
        // is inert: it must not annotate the next attempt either.
        state.clear_pending_pairing();
        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: now + 60_000,
                paired: None,
            });
        assert!(!state.record_paired_outcome_for_epoch(
            epoch,
            crate::state::PairedOutcome {
                display_name: "Stale phone".to_string(),
            },
        ));
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");

        // An empty device-reported name keeps the detail user-safe.
        let current = state.pairing_epoch();
        assert!(state.record_paired_outcome_for_epoch(
            current,
            crate::state::PairedOutcome {
                display_name: "  ".to_string(),
            },
        ));
        assert_eq!(
            super::pairing_status(state.clone()).detail.as_deref(),
            Some("Paired with this device.")
        );

        // Clear is the explicit acknowledgement that ends the attempt.
        state.clear_pending_pairing();
        assert_eq!(super::pairing_status(state).state, "idle");
    }

    async fn pending_access_invitation(
        app: &MockApp,
        state: &tauri::State<'_, AppState>,
    ) -> (super::PairingView, tokio::task::JoinHandle<()>) {
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let view = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("access-host".into()))),
        )
        .await
        .expect("access invitation");
        (view, server)
    }

    fn registered_token(state: &tauri::State<'_, AppState>) -> Option<String> {
        state
            .registered_pairing_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[tokio::test]
    async fn a_completion_only_records_the_paired_status_for_its_own_invitation() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let (_view, server) = pending_access_invitation(&app, &state).await;
        server.await.unwrap();
        let first_epoch = state.pairing_epoch();
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");

        // The Host calls the completion hook with the epoch captured at mint
        // time; that is the only completion that may terminate this attempt.
        assert!(state.record_paired_outcome_for_epoch(
            first_epoch,
            crate::state::PairedOutcome {
                display_name: "New phone".to_string(),
            },
        ));
        let paired = super::pairing_status(state.clone());
        assert_eq!(paired.state, "paired");
        assert_eq!(paired.detail.as_deref(), Some("Paired with New phone."));

        // A new invitation starts a fresh attempt without the old outcome, and
        // the previous invitation's completion can no longer annotate it.
        let (_view, server) = pending_access_invitation(&app, &state).await;
        server.await.unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        assert!(!state.record_paired_outcome_for_epoch(
            first_epoch,
            crate::state::PairedOutcome {
                display_name: "Old phone".to_string(),
            },
        ));
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        assert!(state.record_paired_outcome_for_epoch(
            state.pairing_epoch(),
            crate::state::PairedOutcome {
                display_name: "Other phone".to_string(),
            },
        ));
        assert_eq!(
            super::pairing_status(state).detail.as_deref(),
            Some("Paired with Other phone.")
        );
    }

    #[tokio::test]
    async fn begin_pairing_returns_an_fp_signed_uri_and_binds_the_claim_token() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let fingerprint = state.identity().expect("identity").fingerprint();
        let (view, server) = pending_access_invitation(&app, &state).await;
        server.await.unwrap();

        // The URI handed to the Pairing window carries the Host fingerprint so
        // Core can verify the Noise responder against the out-of-band QR.
        assert_eq!(view.fingerprint, fingerprint);
        assert_eq!(
            view.invitation,
            format!(
                "whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A18080&host=access-host&token=fixture-token&fp={fingerprint}"
            )
        );
        // The router is bound to the lowercase hex SHA-256 of the Access
        // invitation token, which is exactly the claim's `token_hash`.
        assert_eq!(
            registered_token(&state).as_deref(),
            Some("e3b98a4da31a127d4bde6e43033f66ba274cab0eb7eb1c70ec41402bf6273dd8")
        );
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");

        // Cancelling is an explicit close path: it drops the pending invitation
        // and invalidates the token so no late scan can be auto-approved.
        super::cancel_standalone_pairing(app.handle()).unwrap();
        assert!(pending_pairing_expiry(state.inner()).is_none());
        assert!(registered_token(&state).is_none());
        assert_eq!(super::pairing_status(state).state, "idle");
    }

    #[tokio::test]
    async fn closing_the_pairing_window_invalidates_the_displayed_invitation() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        let (_view, server) = pending_access_invitation(&app, &state).await;
        server.await.unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        assert!(registered_token(&state).is_some());

        // Closing another window must not touch the displayed invitation.
        super::close_window(app.handle(), "missing".to_string()).unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        assert!(registered_token(&state).is_some());

        // Closing the Pairing window invalidates it before the WebView is gone.
        super::close_window(app.handle(), "pairing".to_string()).unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");
        assert!(pending_pairing_expiry(state.inner()).is_none());
        assert!(registered_token(&state).is_none());

        // A completion for the closed invitation can no longer annotate the
        // next attempt even if the Host had already admitted it.
        let stale_epoch = state.pairing_epoch();
        let (_view, server) = pending_access_invitation(&app, &state).await;
        server.await.unwrap();
        assert!(!state.record_paired_outcome_for_epoch(
            stale_epoch,
            crate::state::PairedOutcome {
                display_name: "Late phone".to_string(),
            },
        ));
        assert_eq!(super::pairing_status(state).state, "waiting");
    }

    #[tokio::test]
    async fn window_commands_open_and_close_real_mock_windows() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        super::open_pairing_window(app.handle()).unwrap();
        assert!(app.handle().get_webview_window("pairing").is_some());
        super::open_advanced_window(app.handle()).unwrap();
        assert!(app.handle().get_webview_window("advanced").is_some());
        super::close_window(app.handle(), "pairing".to_string()).unwrap();
        super::close_window(app.handle(), "missing".to_string()).unwrap();
    }

    #[tokio::test]
    async fn dsh_setup_reports_unavailable_profiles() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let error = super::apply_dsh_app_server(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("DSH adapter unavailable");
        assert_eq!(error.message, "The DSH App Server is unavailable.");

        let bundle = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let adapter = Arc::new(
            whalerein_hub_dsh::DshAdapter::new(
                whalerein_hub_dsh::DshConfig::new(bundle.path()).with_dsh_home(home.path()),
            )
            .unwrap(),
        );
        state.products().set_dsh(Some(adapter));
        let error = super::apply_dsh_app_server(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("DSH profile unavailable");
        assert_eq!(error.message, "This DSH profile is no longer available.");
    }

    fn opencode_adapter() -> Arc<whalerein_hub_opencode::OpencodeAdapter> {
        let home = tempfile::tempdir().unwrap().keep();
        let bundle = tempfile::tempdir().unwrap().keep();
        std::fs::write(
            bundle.join("whalerein-opencode-app-server.mjs"),
            crate::test_support::opencode_plugin_source(),
        )
        .unwrap();
        Arc::new(
            whalerein_hub_opencode::OpencodeAdapter::new(
                whalerein_hub_opencode::config(bundle).with_product_home(home),
            )
            .expect("opencode adapter"),
        )
    }

    #[tokio::test]
    async fn opencode_setup_reports_unavailable_profiles() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let error = super::apply_opencode_app_server(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("OpenCode adapter unavailable");
        assert_eq!(error.message, "The OpenCode App Server is unavailable.");

        state.products().set_opencode(Some(opencode_adapter()));
        let error = super::apply_opencode_app_server(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("OpenCode profile unavailable");
        assert_eq!(
            error.message,
            "This OpenCode profile is no longer available."
        );
    }

    #[tokio::test]
    async fn opencode_setup_runs_against_the_discovered_profile() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state.products().set_opencode(Some(opencode_adapter()));
        register_fixture(state.inner(), "opencode", false, None, "opencode:endpoint");
        let error = super::apply_opencode_app_server(
            state.clone(),
            "opencode-profile:opencode-agent".to_string(),
        )
        .await
        .map(|_| ())
        .expect_err("profile without a locator");
        assert_eq!(error.message, "The OpenCode profile is unavailable.");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn opencode_setup_installs_the_bundled_plugin_for_the_offline_setup_row() {
        let _guard = crate::test_support::env_lock();
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let hub = state.hub().unwrap();
        let bundle = tempfile::tempdir().unwrap().keep();
        std::fs::write(
            bundle.join("whalerein-opencode-app-server.mjs"),
            crate::test_support::opencode_plugin_source(),
        )
        .unwrap();
        let home = tempfile::tempdir().unwrap().keep();
        // The binary probe only needs a file at the overridden path.
        let binary = tempfile::tempdir().unwrap().keep().join("opencode");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        std::env::set_var(whalerein_hub_opencode::spec::OPENCODE_BIN_ENV, &binary);

        let adapter = Arc::new(
            whalerein_hub_opencode::OpencodeAdapter::new(
                whalerein_hub_opencode::config(bundle).with_product_home(home),
            )
            .expect("opencode adapter"),
        );
        hub.register_adapter(adapter.clone())
            .expect("opencode adapter registration");
        state.products().set_opencode(Some(adapter));

        let result =
            super::apply_opencode_app_server(state.clone(), "opencode-setup".to_string()).await;
        std::env::remove_var(whalerein_hub_opencode::spec::OPENCODE_BIN_ENV);
        let reply = serde_json::to_value(result.expect("install the bundled plugin"))
            .expect("setup reply json");
        assert_eq!(reply["restartRequired"], true);
        let row = reply["sources"]
            .as_array()
            .expect("setup reply sources")
            .iter()
            .find(|row| row["id"] == "opencode-setup")
            .expect("the setup row stays visible after installation");
        assert_eq!(row["product"], "opencode");
        assert_eq!(row["status"], "needsRestart");
        assert_eq!(row["canToggle"], false);
        assert_eq!(row["appServer"]["state"], "restart");
    }

    #[tokio::test]
    async fn device_commands_fail_cleanly_without_a_relay_and_run_with_one() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        // No relay means no router, so owner device commands are unavailable.
        for error in [
            super::disconnect_device(app.handle(), state.clone(), "device".to_string())
                .unwrap_err()
                .message,
            super::revoke_device(app.handle(), state.clone(), "device".to_string())
                .unwrap_err()
                .message,
        ] {
            assert_eq!(error, "The Host relay is unavailable.");
        }

        state
            .runtime()
            .unwrap()
            .reconfigure(
                crate::test_support::INSTALLATION,
                None,
                Some(&crate::test_support::local_profile()),
            )
            .await
            .unwrap();
        super::disconnect_device(app.handle(), state.clone(), "device".to_string())
            .expect("disconnect unknown device");
        super::revoke_device(app.handle(), state.clone(), "device".to_string())
            .expect("revoking an unknown device is idempotent");
        let owner = super::owner_snapshot(state.clone()).unwrap();
        assert!(owner.clients.is_empty());
    }

    #[test]
    fn build_views_marks_unstable_identity_conflicts_and_switchable_rows() {
        let mut unstable = discovered("dsh", "DSH · web · :3080", InstallState::Installed, true);
        unstable.candidate.agent_key.clear();
        let rows = build_views(&[unstable], &[], |_| None);
        assert_eq!(rows[0].status, "identityUnstable");
        assert!(!rows[0].can_toggle);
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("Open the Agent with a durable profile before enabling remote control.")
        );

        // Codex does not require live discovery, so a conflict on a connected
        // registration is surfaced verbatim.
        let label = "Codex · shared";
        let mut catalog = catalog_instance("public-codex", "codex", label, true, true);
        catalog.conflict = true;
        let rows = build_views(&[], &[catalog], |_| None);
        assert!(rows[0].conflict);
        assert_eq!(rows[0].status, "ready");

        // A restartable Codex registration whose child was reaped stays a
        // plain switch, so the owner can turn it back on.
        let mut restartable = discovered("codex", label, InstallState::Installed, false);
        restartable.can_start = true;
        let offline = catalog_instance("public-codex", "codex", label, false, false);
        let rows = build_views(&[restartable], &[offline], |_| Some("public-codex".into()));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "off");
        assert!(rows[0].can_toggle);
        assert!(!rows[0].remote_enabled);

        // Once the owner has checked that same restartable Codex, an offline
        // child is a registered-but-not-running agent, not an unchecked switch.
        // Otherwise Settings and the tray offer to share it again and strand
        // the persisted checked state behind a switch that tries to enable it.
        let mut checked_restartable = discovered("codex", label, InstallState::Installed, false);
        checked_restartable.can_start = true;
        let offline_checked = catalog_instance("public-codex", "codex", label, false, true);
        let rows = build_views(&[checked_restartable], &[offline_checked], |_| {
            Some("public-codex".into())
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "notRunning");
        assert!(rows[0].can_toggle);
        assert!(rows[0].remote_enabled);
        assert_eq!(rows[0].detail.as_deref(), Some("Start this agent first."));

        // A passive registration (the adapter cannot start it) keeps the
        // existing "start this agent first" projection.
        let passive = discovered("dsh", label, InstallState::Installed, false);
        let offline = catalog_instance("public-dsh", "dsh", label, false, false);
        let rows = build_views(&[passive], &[offline], |_| Some("public-dsh".into()));
        assert_eq!(rows[0].status, "notRunning");
        assert!(!rows[0].can_toggle);
        assert_eq!(rows[0].detail.as_deref(), Some("Start this agent first."));
    }

    #[tokio::test]
    async fn configuration_commands_round_trip_through_the_service_state() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        assert_eq!(super::service_settings(state.clone()).mode, "standalone");
        assert_eq!(
            super::set_standalone_relay("relay.example:8443".to_string())
                .unwrap_err()
                .code,
            "unsupported"
        );
        assert_eq!(state.service_settings().standalone_relay, None);
        let cloud = super::switch_service_mode(
            app.handle(),
            state.clone(),
            "cloud".to_string(),
            "production".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(cloud.mode, "cloud");
        assert_eq!(super::service_settings(state.clone()).mode, "cloud");

        // A waiting attempt is not restarted and can be cancelled.
        state.set_sign_in_view(
            crate::auth::SignInView::new(crate::auth::SignInState::Waiting),
            5,
        );
        let waiting = super::begin_cloud_sign_in(app.handle(), state.clone())
            .await
            .unwrap();
        assert_eq!(waiting.state, crate::auth::SignInState::Waiting);
        let idle = super::cancel_cloud_sign_in(app.handle(), state.clone());
        assert_eq!(idle.state, crate::auth::SignInState::Idle);

        // A signed-out account makes retry and sign-out purely local.
        super::retry_cloud(app.handle(), state.clone())
            .await
            .unwrap();
        super::sign_out_cloud(app.handle(), state.clone())
            .await
            .unwrap();
        assert_eq!(
            super::sign_in_status(state.clone()).state,
            crate::auth::SignInState::Idle
        );
    }

    /// Discovery and attachment fixture for product-specific command branches.
    struct FixtureAdapter {
        product: &'static str,
        live: bool,
        locator: Option<std::path::PathBuf>,
        descriptor: String,
        store: whalerein_hub::StoreKind,
        install: InstallState,
        attachable: bool,
        can_start: bool,
    }

    struct FixtureConnection {
        identity: whalerein_hub::InstanceIdentity,
        capabilities: whalerein_hub::CapabilitySet,
    }

    #[async_trait::async_trait]
    impl whalerein_hub::AgentConnection for FixtureConnection {
        fn identity(&self) -> &whalerein_hub::InstanceIdentity {
            &self.identity
        }

        fn capabilities(&self) -> &whalerein_hub::CapabilitySet {
            &self.capabilities
        }

        async fn list_sessions(
            &self,
            _cursor: Option<String>,
        ) -> Result<whalerein_hub::SessionPage, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Internal(
                "fixture has no session inventory".to_string(),
            ))
        }

        async fn read_history(
            &self,
            _session: &whalerein_hub::NativeSessionId,
            _cursor: Option<whalerein_hub::HistoryCursor>,
            _limit: usize,
        ) -> Result<whalerein_hub::HistoryPage, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Internal(
                "fixture has no history".to_string(),
            ))
        }

        async fn read_state(
            &self,
            _session: &whalerein_hub::NativeSessionId,
        ) -> Result<whalerein_hub::RuntimeState, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Internal(
                "fixture has no runtime state".to_string(),
            ))
        }

        async fn watch(
            &self,
            _session: &whalerein_hub::NativeSessionId,
            _interests: whalerein_hub::Interests,
        ) -> Result<whalerein_hub::WatchStream, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Unsupported)
        }

        async fn execute(
            &self,
            _command: whalerein_hub::NativeCommand,
        ) -> Result<whalerein_hub::ExecutionOutcome, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Unsupported)
        }
    }

    #[async_trait::async_trait]
    impl whalerein_hub::AgentAdapter for FixtureAdapter {
        fn product_key(&self) -> &'static str {
            self.product
        }

        fn can_start(&self, _candidate: &whalerein_hub::AgentCandidate) -> bool {
            self.can_start
        }

        async fn discover(
            &self,
        ) -> Result<Vec<whalerein_hub::AgentCandidate>, whalerein_hub::AdapterError> {
            Ok(vec![whalerein_hub::AgentCandidate {
                product: self.product.to_string(),
                agent_key: format!("{}-agent", self.product),
                profile: "web".to_string(),
                locator: self
                    .locator
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                display_hint: self.product.to_string(),
                instance_id: None,
                registration_key: format!("{}-registration", self.product),
                label: format!("{} · web", self.product),
                endpoint: whalerein_hub::EndpointRef {
                    fingerprint: format!("{}-fingerprint", self.product),
                    descriptor: self.descriptor.clone(),
                },
                store: self.store.clone(),
                install: self.install.clone(),
                live: self.live,
            }])
        }

        async fn attach(
            &self,
            candidate: &whalerein_hub::AgentCandidate,
        ) -> Result<whalerein_hub::AttachedInstance, whalerein_hub::AdapterError> {
            if !self.attachable {
                return Err(whalerein_hub::AdapterError::AttachmentRejected(
                    "fixture is discovery-only".to_string(),
                ));
            }
            let capabilities = whalerein_hub::CapabilitySet::default();
            let identity = whalerein_hub::InstanceIdentity {
                product_key: candidate.product.clone(),
                registration: candidate.registration_key.clone(),
                incarnation: "fixture-incarnation".to_string(),
                label: candidate.label.clone(),
                store: candidate.store.clone(),
            };
            Ok(whalerein_hub::AttachedInstance {
                identity: identity.clone(),
                capabilities: capabilities.clone(),
                features: whalerein_hub::SourceFeatures::default(),
                connection: Arc::new(FixtureConnection {
                    identity,
                    capabilities,
                }),
            })
        }
    }

    fn register_fixture(
        state: &AppState,
        product: &'static str,
        live: bool,
        locator: Option<std::path::PathBuf>,
        descriptor: &str,
    ) {
        register_install_fixture(
            state,
            product,
            live,
            locator,
            descriptor,
            InstallState::Installed,
            false,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn register_install_fixture(
        state: &AppState,
        product: &'static str,
        live: bool,
        locator: Option<std::path::PathBuf>,
        descriptor: &str,
        install: InstallState,
        attachable: bool,
        can_start: bool,
    ) {
        state
            .hub()
            .unwrap()
            .register_adapter(Arc::new(FixtureAdapter {
                product,
                live,
                locator,
                descriptor: descriptor.to_string(),
                store: whalerein_hub::StoreKind::Shared {
                    store_id: "store".to_string(),
                    opt_in: true,
                },
                install,
                attachable,
                can_start,
            }))
            .unwrap();
    }

    #[tokio::test]
    async fn dsh_setup_runs_against_the_discovered_profile() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let bundle = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        state.products().set_dsh(Some(Arc::new(
            whalerein_hub_dsh::DshAdapter::new(
                whalerein_hub_dsh::DshConfig::new(bundle.path()).with_dsh_home(home.path()),
            )
            .unwrap(),
        )));
        register_fixture(state.inner(), "dsh", false, None, "dsh:endpoint");
        let error = super::apply_dsh_app_server(state.clone(), "dsh-profile:dsh-agent".to_string())
            .await
            .map(|_| ())
            .expect_err("profile without a locator");
        assert_eq!(error.message, "The DSH profile is unavailable.");
    }

    #[test]
    fn quit_and_sign_out_dialog_decisions_are_pure() {
        assert!(quit_confirmation(0).is_none());
        let (title, message) = quit_confirmation(1).expect("one device");
        assert_eq!(title, crate::build_info::quit_dialog_title());
        assert!(message.ends_with("1 connected device will be disconnected."));
        let (_, message) = quit_confirmation(3).expect("three devices");
        assert!(message.ends_with("3 connected devices will be disconnected."));

        assert!(sign_out_notice(true).is_none());
        let (message, title) = sign_out_notice(false).expect("remote warning");
        assert_eq!(title, "Cloud Host status");
        assert!(message.contains("could not confirm"));
    }

    #[test]
    fn diagnostics_documents_round_trip_and_failures_are_safe() {
        let app = MockApp::new();
        let state = app.state();
        let error = diagnostics_document(&state).expect_err("no runtime yet");
        assert_eq!(error.code, "operation_failed");

        let dir = tempfile::tempdir().unwrap();
        let error = save_diagnostics(dir.path(), b"{}").expect_err("directory target");
        assert_eq!(error.message, "Could not save Hub diagnostics.");
    }

    #[tokio::test]
    async fn diagnostics_documents_serialize_the_runtime_snapshot() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let bytes = diagnostics_document(&state).expect("diagnostics bytes");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let schema = value["schemaVersion"]
            .as_u64()
            .or_else(|| value["schema_version"].as_u64())
            .expect("schema version");
        assert!(schema >= 1);
        assert!(value["cloud"]["state"].is_string());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diagnostics.json");
        save_diagnostics(&path, &bytes).expect("saved");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn logs_directory_requires_an_existing_folder() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let error = logs_directory(&state).expect_err("missing logs folder");
        assert_eq!(error.message, "The Hub logs folder is unavailable.");
        let logs = app.state_dir().join("host").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        assert_eq!(logs_directory(&state).unwrap(), logs);
    }

    #[test]
    fn startup_errors_can_still_open_prior_logs_without_a_runtime() {
        let _guard = crate::test_support::env_lock();
        for case in ["corrupt-installation-id", "corrupt-identity-seed"] {
            let app = MockApp::new();
            let dir = app.state_dir();
            std::fs::create_dir_all(&dir).unwrap();
            // A previous successful run left logs under <data_dir>/host/logs.
            let logs = dir.join("host").join("logs");
            std::fs::create_dir_all(&logs).unwrap();
            match case {
                "corrupt-installation-id" => {
                    std::fs::write(dir.join("installation-id"), b"   \n").unwrap();
                }
                _ => {
                    std::fs::write(dir.join("installation-id"), b"seed-error-installation\n")
                        .unwrap();
                    std::fs::write(dir.join("host-identity-seed-v1"), b"short").unwrap();
                }
            }
            std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
            crate::state::initialize(&app.handle()).expect("startup reports the damage");
            std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

            let state = app.state();
            assert!(state.runtime().is_err(), "{case}: runtime stays absent");
            assert!(
                state.service_settings().error.is_some(),
                "{case}: the startup error still reaches Settings"
            );
            assert_eq!(
                logs_directory(&state).expect("startup failure can still open prior logs"),
                logs,
                "{case}: the logs folder resolves from the recorded data dir"
            );
            std::fs::remove_dir_all(&logs).unwrap();
            assert_eq!(
                logs_directory(&state).unwrap_err().message,
                "The Hub logs folder is unavailable.",
                "{case}: a missing folder is unavailable, not the startup error"
            );
            tauri::async_runtime::block_on(state.shutdown_gracefully());
        }
    }

    #[tokio::test]
    async fn quit_with_no_devices_runs_the_bounded_shutdown_then_exits() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&exited);
        super::quit_hub_with(app.handle(), state.clone(), move |_| {
            flag.store(true, std::sync::atomic::Ordering::Release);
        })
        .await
        .expect("quit");
        assert!(exited.load(std::sync::atomic::Ordering::Acquire));
        assert!(state.runtime().is_err());
    }

    #[tokio::test]
    async fn enabling_a_live_dsh_profile_attaches_it_after_setup() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "dsh",
            true,
            None,
            "dsh:endpoint",
            InstallState::Installed,
            true,
            false,
        );
        super::list_sources(state.clone())
            .await
            .expect("cached discovery");
        let rows = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "dsh-profile:dsh-agent".to_string(),
            true,
        )
        .await
        .expect("dsh enabled");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].product, "dsh");
        assert!(rows[0].remote_enabled);
    }

    #[tokio::test]
    async fn enabling_a_dsh_profile_without_its_plugin_reports_setup_failure() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "dsh",
            false,
            None,
            "dsh:endpoint",
            InstallState::InstalledWithoutPlugin,
            true,
            false,
        );
        super::list_sources(state.clone())
            .await
            .expect("cached discovery");
        let error = super::set_source_remote_enabled(
            app.handle(),
            state,
            "dsh-profile:dsh-agent".to_string(),
            true,
        )
        .await
        .expect_err("setup failure");
        assert_eq!(
            error.message,
            "the DSH adapter is not available in this build"
        );
    }

    #[tokio::test]
    async fn enabling_requires_a_live_source_and_a_durable_profile() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "codex",
            false,
            None,
            "unix:/tmp/codex.sock",
            InstallState::Installed,
            true,
            false,
        );
        super::list_sources(state.clone())
            .await
            .expect("cached discovery");
        let error = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "codex-registration".to_string(),
            true,
        )
        .await
        .expect_err("dormant source");
        assert_eq!(error.message, "Connect this agent before enabling sharing.");

        // A cached candidate without a durable agent key cannot be enabled.
        let mut unstable = discovered("dsh", "DSH · unstable", InstallState::Installed, true);
        unstable.candidate.agent_key.clear();
        super::cache_sources(state.inner(), std::slice::from_ref(&unstable));
        let id = super::source_owner_id(&unstable);
        let error = super::enable_source(state.inner(), &id)
            .await
            .expect_err("unstable identity");
        assert_eq!(
            error.message,
            "Open the Agent with a durable profile before enabling remote control."
        );
    }

    #[tokio::test]
    async fn discovered_source_finders_match_ids() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let hub = state.hub().unwrap();
        register_fixture(state.inner(), "dsh", false, None, "dsh:endpoint");
        register_fixture(state.inner(), "opencode", false, None, "opencode:endpoint");
        let discovered = hub.discover().await.unwrap();

        let dsh =
            dsh_source(&hub, discovered.clone(), "dsh-profile:dsh-agent").expect("dsh source");
        assert_eq!(dsh.product_key, "dsh");
        let opencode = product_source(
            &hub,
            discovered.clone(),
            "opencode-profile:opencode-agent",
            "opencode",
        )
        .expect("opencode source");
        assert_eq!(opencode.product_key, "opencode");
        // A product-scoped lookup never matches another product's row.
        assert!(product_source(
            &hub,
            discovered.clone(),
            "dsh-profile:dsh-agent",
            "opencode"
        )
        .is_none());
        assert!(dsh_source(&hub, discovered, "missing").is_none());
    }

    #[test]
    fn external_opener_only_reports_spawn_failures() {
        let _guard = crate::test_support::env_lock();
        // The OS opener is spawned with one argument; a missing target is the
        // opener's error, not a spawn failure here.
        assert!(
            super::open_with_system(std::ffi::OsStr::new("/definitely/not/a/whalerein-path"))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn commands_report_an_uninitialized_service_selection() {
        let app = MockApp::new();
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        assert_eq!(
            super::switch_service_mode(
                app.handle(),
                state.clone(),
                "cloud".to_string(),
                "production".to_string(),
            )
            .await
            .unwrap_err()
            .message,
            "The Hub service is not initialized."
        );
        assert_eq!(
            super::set_standalone_relay("relay.example:8443".to_string())
                .unwrap_err()
                .message,
            "Relay addresses are no longer supported. Re-enroll this Hub with a new enrollment code from your self-hosted server."
        );
        assert_eq!(
            super::retry_cloud(app.handle(), state.clone())
                .await
                .unwrap_err()
                .message,
            "The Hub service is not initialized."
        );
        assert_eq!(
            super::sign_out_cloud(app.handle(), state.clone())
                .await
                .unwrap_err()
                .message,
            "The Hub service is not initialized."
        );
    }

    #[tokio::test]
    async fn enabling_an_already_registered_source_skips_attachment() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        let hub = synthetic_hub(state.inner());
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        let rows = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            registered.public_id.clone(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, registered.public_id);
        assert!(rows[0].remote_enabled);
    }

    #[tokio::test]
    async fn standalone_pairing_requires_a_bound_standalone_authority() {
        // A Hub without a bound Standalone authority cannot begin pairing.
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = start_runtime_without_authority(&app).await;
        let state = app.state();
        let error = super::begin_standalone_pairing(app.handle(), state)
            .await
            .map(|_| ())
            .expect_err("no standalone authority");
        assert_eq!(error.message, "Standalone pairing requires Standalone mode");
    }

    #[tokio::test]
    async fn signed_out_cloud_hub_with_local_standalone_authority_rejects_standalone_pairing() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        app.configure(Mode::Cloud, None);
        let state = app.state();
        let error = super::begin_standalone_pairing(app.handle(), state)
            .await
            .map(|_| ())
            .expect_err("signed-out Cloud Hub must not issue Standalone pairing invitations");
        assert_eq!(error.message, "Standalone pairing requires Standalone mode");
    }

    #[tokio::test]
    async fn enable_source_finds_unregistered_candidate_with_cold_discovery_cache() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        let hub = synthetic_hub(state.inner());
        let source = hub.discover().await.unwrap().remove(0);
        let owner_id = super::source_owner_id(&source);
        // Discovery cache in state is intentionally cold (list_sources was not called).
        let rows = super::enable_source(state.inner(), &owner_id)
            .await
            .expect("enable_source must discover unregistered candidate by source_owner_id");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].remote_enabled);
    }

    #[tokio::test]
    async fn enabling_a_startable_codex_profile_starts_and_shares_it() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        let home = tempfile::tempdir().unwrap();
        register_install_fixture(
            state.inner(),
            "codex",
            false,
            Some(home.path().to_path_buf()),
            "local-stdio",
            InstallState::Installed,
            true,
            true,
        );

        let rows = super::enable_source(state.inner(), "codex-registration")
            .await
            .expect("a source whose adapter can start the runtime may be enabled");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].product, "codex");
        assert!(rows[0].remote_enabled);

        let hub = state.hub().unwrap();
        let public_id = hub.owner_catalog().unwrap()[0].public_id.clone();
        let source = hub.discover().await.unwrap().remove(0);
        assert!(
            hub.has_source_incarnation(&public_id, &source),
            "enable must attach the lazily started runtime"
        );
    }

    #[tokio::test]
    async fn disabling_a_startable_source_releases_its_live_incarnation() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        let home = tempfile::tempdir().unwrap();
        register_install_fixture(
            state.inner(),
            "codex",
            false,
            Some(home.path().to_path_buf()),
            "local-stdio",
            InstallState::Installed,
            true,
            true,
        );
        let rows = super::enable_source(state.inner(), "codex-registration")
            .await
            .expect("enable startable source");
        assert!(rows[0].remote_enabled);

        let hub = state.hub().unwrap();
        let public_id = hub.owner_catalog().unwrap()[0].public_id.clone();
        let source = hub.discover().await.unwrap().remove(0);
        assert!(hub.has_source_incarnation(&public_id, &source));

        // Cold cache: disable must rediscover the owner row by public id.
        state
            .discovery
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        let rows = super::disable_source(state.inner(), &public_id)
            .await
            .expect("disable startable source");
        assert!(rows.iter().all(|row| !row.remote_enabled));
        assert_eq!(rows[0].id, public_id);
        assert_eq!(rows[0].status, "off");
        assert!(
            rows[0].can_toggle,
            "the owner can switch a released Codex runtime back on"
        );
        assert!(
            !hub.has_source_incarnation(&public_id, &source),
            "disabling a restartable source must drop the live incarnation"
        );
        assert_eq!(
            hub.owner_catalog().unwrap()[0].availability,
            whalerein_hub::Availability::Offline
        );
        // An unknown id is already off and must stay idempotent.
        super::disable_source(state.inner(), "missing-source")
            .await
            .expect("disabling an unknown id is idempotent");
    }

    #[tokio::test]
    async fn disabling_a_passive_source_keeps_its_live_connection() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "codex",
            true,
            None,
            "unix:/tmp/codex.sock",
            InstallState::Installed,
            true,
            false,
        );
        let rows = super::enable_source(state.inner(), "codex-registration")
            .await
            .expect("enable live passive source");
        assert!(rows[0].remote_enabled);

        let hub = state.hub().unwrap();
        let public_id = hub.owner_catalog().unwrap()[0].public_id.clone();
        let source = hub.discover().await.unwrap().remove(0);
        assert!(hub.has_source_incarnation(&public_id, &source));

        let rows = super::disable_source(state.inner(), &public_id)
            .await
            .expect("disable passive source");
        assert!(rows.iter().all(|row| !row.remote_enabled));
        assert!(
            hub.has_source_incarnation(&public_id, &source),
            "a non-restartable source keeps its connection when sharing is turned off"
        );
    }

    #[test]
    fn codex_login_hint_appears_for_a_missing_locator_directory() {
        let root = tempfile::tempdir().unwrap();

        let mut missing = discovered("codex", "Codex", InstallState::Installed, false);
        missing.candidate.locator = Some(
            root.path()
                .join("uninitialized-codex-home")
                .to_string_lossy()
                .into_owned(),
        );
        let rows = build_views(&[missing], &[], |_| None);
        assert_eq!(rows[0].status, "off");
        assert!(rows[0].can_toggle);
        assert_eq!(
            rows[0].detail.as_deref(),
            Some(
                "Sign in to Codex before turning on remote control: run `codex login` in a terminal or sign in to Codex Desktop."
            )
        );

        // An initialized Codex home needs no login hint.
        let mut initialized = discovered("codex", "Codex", InstallState::Installed, false);
        initialized.candidate.locator = Some(root.path().to_string_lossy().into_owned());
        let rows = build_views(&[initialized], &[], |_| None);
        assert_eq!(rows[0].detail, None);
    }
}
