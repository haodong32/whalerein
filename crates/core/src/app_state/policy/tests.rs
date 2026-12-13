use super::model::effective_effort;
use super::session_list::{common_parent_path, display_name};
use super::*;
use crate::api::{
    ModelCatalog, ModelChoice, ModelEffort, ModelEntry, ModelProvider, SessionCapabilities,
    SessionModel,
};
use crate::app_state::snapshot::SessionRow;

fn capabilities(modes: &[&str], _running: bool) -> SessionCapabilities {
    SessionCapabilities {
        delivery_modes: modes.iter().map(|mode| (*mode).to_owned()).collect(),
        interrupt: true,
        approvals: true,
        pending_queue_read: true,
        pending_queue_edit: true,
        pending_queue_remove: true,
        pending_queue_steer: true,
        history_page: true,
        attachments: true,
        live_text: true,
        live_reasoning: true,
        tool_activity: true,
        model_selection: true,
        session_fork: true,
        questions_read: true,
        questions_answer_open: true,
        ..SessionCapabilities::default()
    }
}

fn catalog() -> ModelCatalog {
    ModelCatalog {
        default_selection: Some(ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("high".into()),
        }),
        groups: vec![ModelProvider {
            id: "openai".into(),
            name: "OpenAI".into(),
            models: vec![
                ModelEntry {
                    id: "gpt".into(),
                    name: "GPT".into(),
                    efforts: vec![
                        ModelEffort {
                            id: "low".into(),
                            name: "Low".into(),
                        },
                        ModelEffort {
                            id: "high".into(),
                            name: "High".into(),
                        },
                    ],
                    default_effort: "high".into(),
                },
                ModelEntry {
                    id: "plain".into(),
                    name: "Plain".into(),
                    efforts: vec![],
                    default_effort: String::new(),
                },
            ],
        }],
        failures: vec![],
        effect_scope: "session".into(),
        complete: true,
    }
}

fn row(id: &str, cwd: &str, updated: i64, archived: bool) -> SessionRow {
    SessionRow {
        host_id: "host".into(),
        session_id: id.into(),
        title: format!("title {id}"),
        cwd: cwd.into(),
        created_at_unix_ms: 1,
        updated_at_unix_ms: updated,
        running: false,
        agent_available: true,
        blank: false,
        archived,
        queued_prompts: 0,
        instance_id: "agent".into(),
        can_fork: true,
        status: crate::app_state::snapshot::SessionStatus::Idle,
    }
}

#[test]
fn delivery_choices_honor_running_and_advertised_modes() {
    let idle = capabilities(&["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"], false);
    let projection = CapabilityProjection::from_session(Some(&idle));
    assert_eq!(
        projection.delivery_choices(false),
        vec![
            AppDeliveryChoice::Queue,
            AppDeliveryChoice::Send,
            AppDeliveryChoice::Steer
        ]
    );
    assert_eq!(
        projection.delivery_choices(true),
        vec![AppDeliveryChoice::Queue, AppDeliveryChoice::Steer]
    );
    let queue_only = capabilities(&["ENQUEUE_AFTER_RUN"], true);
    let projection = CapabilityProjection::from_session(Some(&queue_only));
    assert_eq!(
        projection.delivery_choices(true),
        vec![AppDeliveryChoice::Queue]
    );
}

#[test]
fn legacy_peers_accept_queue_and_idle_send_but_never_steer() {
    let projection = CapabilityProjection::from_session(None);
    assert_eq!(
        projection.delivery_choices(false),
        vec![AppDeliveryChoice::Queue, AppDeliveryChoice::Send]
    );
    assert_eq!(
        projection.delivery_choices(true),
        vec![AppDeliveryChoice::Queue]
    );
    assert!(projection.interrupt);
    assert!(!projection.fork);
}

#[test]
fn resolve_delivery_rejects_a_mode_the_source_does_not_offer() {
    let caps = capabilities(&["ENQUEUE_AFTER_RUN"], false);
    assert_eq!(
        resolve_delivery(AppDeliveryChoice::Queue, Some(&caps), false).unwrap(),
        AppDeliveryChoice::Queue
    );
    let error = resolve_delivery(AppDeliveryChoice::Steer, Some(&caps), false).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
}

#[test]
fn composer_projection_reflects_every_capability() {
    let caps = capabilities(&["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"], true);
    let composer = CapabilityProjection::from_session(Some(&caps)).composer(true);
    assert!(composer.can_send);
    assert!(composer.can_interrupt);
    assert!(composer.can_approve);
    assert!(composer.can_answer_questions);
    assert!(composer.can_read_queue);
    assert!(composer.can_fork);
    assert!(composer.can_select_model);
    assert!(composer.live_reasoning);
}

#[test]
fn delivery_selection_falls_back_when_the_old_choice_disappears() {
    let caps = capabilities(&["ENQUEUE_AFTER_RUN"], false);
    let projection = CapabilityProjection::from_session(Some(&caps));
    let selection = projection.delivery_selection(false, Some(AppDeliveryChoice::Steer));
    assert_eq!(selection.selected, Some(AppDeliveryChoice::Queue));
    assert_eq!(selection.choices, vec![AppDeliveryChoice::Queue]);
}

#[test]
fn catalog_fingerprint_tracks_structure_not_names() {
    let base = catalog();
    let fingerprint = catalog_fingerprint(&base);
    assert!(fingerprint.contains("openai:gpt[low,high]=high"));
    let mut renamed = base.clone();
    renamed.groups[0].models[0].name = "Renamed".into();
    assert_eq!(catalog_fingerprint(&renamed), fingerprint);
    let mut changed = base.clone();
    changed.groups[0].models[0].default_effort = "low".into();
    assert_ne!(catalog_fingerprint(&changed), fingerprint);
}

#[test]
fn effective_effort_uses_override_then_default() {
    let catalog = catalog();
    let explicit = ModelChoice {
        provider: "openai".into(),
        model: "gpt".into(),
        effort: Some("low".into()),
    };
    assert_eq!(effective_effort(&catalog, &explicit), Some("low"));
    let inherited = ModelChoice {
        provider: "openai".into(),
        model: "gpt".into(),
        effort: None,
    };
    assert_eq!(effective_effort(&catalog, &inherited), Some("high"));
    let unknown = ModelChoice {
        provider: "openai".into(),
        model: "missing".into(),
        effort: None,
    };
    assert_eq!(effective_effort(&catalog, &unknown), None);
}

#[test]
fn choice_containment_checks_model_and_effort() {
    let catalog = catalog();
    assert!(is_choice_contained(
        &catalog,
        &ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("low".into()),
        }
    ));
    assert!(!is_choice_contained(
        &catalog,
        &ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("max".into()),
        }
    ));
    assert!(!is_choice_contained(
        &catalog,
        &ModelChoice {
            provider: "other".into(),
            model: "gpt".into(),
            effort: None,
        }
    ));
    assert!(is_choice_contained(
        &catalog,
        &ModelChoice {
            provider: "openai".into(),
            model: "plain".into(),
            effort: None,
        }
    ));
}

#[test]
fn picker_flattens_models_and_marks_the_effective_choice() {
    let catalog = catalog();
    let session = SessionModel {
        pending: None,
        last_used: None,
        default_selection: catalog.default_selection.clone(),
        default_is_fallback: true,
        next: Some(ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("low".into()),
        }),
        pending_known: true,
    };
    let picker = picker_view(&catalog, Some(&session), false);
    assert_eq!(picker.choices.len(), 3);
    assert_eq!(
        picker
            .choices
            .iter()
            .filter(|choice| choice.is_effective)
            .map(|choice| choice.effort.clone())
            .collect::<Vec<_>>(),
        vec![Some("low".to_owned())]
    );
    assert_eq!(
        picker
            .choices
            .iter()
            .filter(|choice| choice.is_default)
            .count(),
        1
    );
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.effort.as_deref(), Some("low"));
    assert_eq!(effective.effort_name.as_deref(), Some("Low"));
    assert_eq!(effective.model_name, "GPT");
    assert!(!effective.is_fallback);
    assert_eq!(picker.default_note.as_deref(), Some("GPT · Low"));
}

#[test]
fn picker_marks_the_catalog_default_effort_for_an_implicit_choice() {
    let mut catalog = catalog();
    catalog.default_selection = Some(ModelChoice {
        provider: "openai".into(),
        model: "gpt".into(),
        effort: None,
    });
    let picker = picker_view(&catalog, None, false);
    let effective = picker
        .choices
        .iter()
        .filter(|choice| choice.is_effective)
        .collect::<Vec<_>>();
    assert_eq!(effective.len(), 1);
    assert_eq!(effective[0].effort.as_deref(), Some("high"));
    assert_eq!(
        picker.effective.expect("effective").effort.as_deref(),
        Some("high")
    );
}

#[test]
fn picker_marks_a_fallback_default() {
    let catalog = catalog();
    let session = SessionModel {
        pending: Some(ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("low".into()),
        }),
        last_used: None,
        default_selection: catalog.default_selection.clone(),
        default_is_fallback: true,
        next: None,
        pending_known: true,
    };
    let picker = picker_view(&catalog, Some(&session), true);
    let effective = picker.effective.expect("effective");
    assert!(effective.is_fallback);
    assert!(effective.pending);
    assert!(picker.stale);
}

#[test]
fn session_list_sorts_filters_and_groups() {
    let rows = vec![
        row("a", "/work/alpha", 30, false),
        row("b", "/work/alpha", 50, false),
        row("c", "/work/beta", 10, false),
        row("d", "", 99, true),
        row("e", "", 20, false),
    ];
    let (visible, groups, archived) = project_session_list(&rows, "", false);
    assert_eq!(archived, 1);
    assert_eq!(
        visible
            .iter()
            .map(|row| row.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b", "a", "e", "c"]
    );
    assert_eq!(groups.last().expect("other").id, "workspace.other");
    assert_eq!(
        groups
            .iter()
            .map(|group| group.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta", "Other"]
    );

    let (filtered, _, _) = project_session_list(&rows, "BETA", false);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].session_id, "c");
    let (all, _, _) = project_session_list(&rows, "", true);
    assert_eq!(all.len(), 5);
    let (by_id, _, _) = project_session_list(&rows, "d", true);
    assert_eq!(by_id.len(), 1);
}

#[test]
fn ties_break_on_session_id_and_paths_name_their_last_component() {
    let rows = vec![row("z", "/w", 10, false), row("a", "/w", 10, false)];
    let (visible, _, _) = project_session_list(&rows, "", false);
    assert_eq!(visible[0].session_id, "a");
    assert_eq!(display_name("/work/alpha/"), "alpha");
    assert_eq!(display_name("/"), "/");
    assert_eq!(display_name(r"C:\Users\me\project"), "project");
    assert_eq!(display_name(r"C:\Users\me\project\"), "project");
    assert_eq!(display_name(r"\\server\share"), "share");
}

#[test]
fn a_trailing_separator_does_not_split_one_workspace_into_two_groups() {
    let rows = vec![
        row("plain", "/work/alpha", 10, false),
        row("trailing", "/work/alpha/", 9, false),
    ];
    let (_, groups, _) = project_session_list(&rows, "", false);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "alpha");
    assert_eq!(groups[0].session_ids.len(), 2);
}

#[test]
fn root_directories_preserve_their_separator_when_grouped() {
    let rows = vec![
        row("win-back", r"C:\", 10, false),
        row("win-slash", "C:/", 9, false),
        row("posix-root", "/", 8, false),
    ];
    let (_, groups, _) = project_session_list(&rows, "", false);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].path.as_deref(), Some(r"C:\"));
    assert_eq!(groups[0].session_ids.len(), 2);
    assert_eq!(groups[1].path.as_deref(), Some("/"));
}

#[test]
fn common_parent_path_handles_posix_windows_drive_and_unc_roots() {
    assert_eq!(common_parent_path(&[]), "/");
    assert_eq!(common_parent_path(&["/"]), "/");
    assert_eq!(common_parent_path(&["/work/alpha"]), "/work/");
    assert_eq!(common_parent_path(&["/work/alpha", "/work/beta"]), "/work/");
    assert_eq!(
        common_parent_path(&["/work/alpha", "/work/alpha"]),
        "/work/"
    );
    assert_eq!(
        common_parent_path(&[r"C:\Users\me\project"]),
        r"C:\Users\me\"
    );
    assert_eq!(
        common_parent_path(&[r"C:\Users\me\project", r"C:\Users\me\other"]),
        r"C:\Users\me\"
    );
    assert_eq!(common_parent_path(&[r"C:\project"]), r"C:\");
    assert_eq!(common_parent_path(&[r"C:\"]), r"C:\");
    assert_eq!(
        common_parent_path(&[r"C:\Users\me\a", r"D:\work\b"]),
        r"C:\Users\me\"
    );
    assert_eq!(
        common_parent_path(&[r"\\server\share\project"]),
        r"\\server\share\"
    );
    assert_eq!(
        common_parent_path(&[r"\\server\share\org\a", r"\\server\share\org\b"]),
        r"\\server\share\org\"
    );
    assert_eq!(
        common_parent_path(&[r"\\s1\share\a", r"\\s2\share\b"]),
        r"\\s1\share\"
    );
}

#[test]
fn resolved_effort_prefers_explicit_then_default() {
    assert_eq!(
        resolved_effort_id("high", Some("low")).as_deref(),
        Some("low")
    );
    assert_eq!(resolved_effort_id("high", None).as_deref(), Some("high"));
    assert_eq!(resolved_effort_id("", None), None);
    assert_eq!(resolved_effort_id("", Some("")), None);
}

#[test]
fn resolved_effort_name_falls_back_to_the_id() {
    let ids = vec!["low".to_owned(), "high".to_owned()];
    let names = vec!["Low".to_owned(), "High".to_owned()];
    assert_eq!(
        resolved_effort_name(&ids, &names, "high", None).as_deref(),
        Some("High")
    );
    assert_eq!(
        resolved_effort_name(&ids, &names, "high", Some("low")).as_deref(),
        Some("Low")
    );
    assert_eq!(
        resolved_effort_name(&ids, &names, "high", Some("max")).as_deref(),
        Some("max")
    );
    assert_eq!(resolved_effort_name(&ids, &names, "", None), None);
}

#[test]
fn delivery_modes_follow_capabilities_and_run_state() {
    assert_eq!(
        delivery_modes(true, true, true, false),
        vec!["queue", "send", "steer"]
    );
    assert_eq!(
        delivery_modes(true, true, true, true),
        vec!["queue", "steer"]
    );
    assert_eq!(delivery_modes(false, false, true, false), vec!["steer"]);
    assert!(delivery_modes(false, false, false, false).is_empty());
}

#[test]
fn picker_marks_default_choice_using_model_default_effort_when_effort_omitted() {
    let mut catalog = catalog();
    catalog.default_selection = Some(ModelChoice {
        provider: "openai".into(),
        model: "gpt".into(),
        effort: None,
    });
    let view = picker_view(&catalog, None, false);
    let default_rows: Vec<_> = view
        .choices
        .iter()
        .filter(|choice| choice.is_default)
        .collect();
    assert_eq!(default_rows.len(), 1);
    assert_eq!(default_rows[0].provider, "openai");
    assert_eq!(default_rows[0].model, "gpt");
    assert_eq!(default_rows[0].effort.as_deref(), Some("high"));
}
