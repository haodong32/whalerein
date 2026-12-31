use super::model::effective_effort;
use super::session_list::{
    common_parent_path, display_name, project_agent_chips, project_project_sections,
    project_recent_workspaces, resolve_create_seed, select_next_attention_session,
    session_connection_presentation, session_list_empty_reason, AGENT_CHIP_ALL_ID,
    PROJECTS_ALL_SECTION_ID, PROJECTS_OTHER_SECTION_ID, RECENT_WORKSPACE_LIMIT,
};
use super::*;
use crate::api::{
    ModelCatalog, ModelChoice, ModelEffort, ModelEntry, ModelProvider, ModelProviderFailure,
    SessionCapabilities, SessionModel,
};
use crate::app_state::snapshot::PairingFailure;
use crate::app_state::snapshot::{
    HostConnectionState, HostRow, SessionListAgentSummary, SessionListEmptyReason, SessionRef,
    SessionRow, SessionStatus, WorkspaceSummaryView,
};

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

fn model(id: &str, name: &str, efforts: &[(&str, &str)], default_effort: &str) -> ModelEntry {
    ModelEntry {
        id: id.into(),
        name: name.into(),
        efforts: efforts
            .iter()
            .map(|(id, name)| ModelEffort {
                id: (*id).into(),
                name: (*name).into(),
            })
            .collect(),
        default_effort: default_effort.into(),
    }
}

fn provider(id: &str, name: &str, models: Vec<ModelEntry>) -> ModelProvider {
    ModelProvider {
        id: id.into(),
        name: name.into(),
        models,
    }
}

fn multi_provider_catalog() -> ModelCatalog {
    ModelCatalog {
        default_selection: Some(ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("high".into()),
        }),
        groups: vec![
            provider(
                "openai",
                "OpenAI",
                vec![model(
                    "gpt",
                    "GPT",
                    &[("low", "Low"), ("high", "High")],
                    "high",
                )],
            ),
            provider(
                "anthropic",
                "Anthropic",
                vec![model(
                    "claude",
                    "Claude",
                    &[("balanced", "Balanced")],
                    "balanced",
                )],
            ),
        ],
        failures: vec![],
        effect_scope: "session".into(),
        complete: true,
    }
}

fn row(id: &str, cwd: &str, updated: i64, archived: bool) -> SessionRow {
    SessionRow {
        host_id: "host".into(),
        session_id: id.into(),
        route_key: crate::app_state::session_route_key("host", "", id),
        host_label: "host".into(),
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
        agent_name: None,
        agent_origin: None,
        workspace_name: None,
        can_fork: true,
        status: SessionStatus::Idle,
        pinned: false,
        has_failed_send: false,
    }
}

fn confirming(id: &str, updated: i64) -> SessionRow {
    let mut row = row(id, "/work", updated, false);
    row.status = SessionStatus::NeedsConfirmation;
    row.pinned = true;
    row
}

#[test]
fn select_next_attention_session_returns_none_for_an_empty_inventory() {
    let current = SessionRef::new("host", "current");
    let inventory: Vec<SessionRow> = Vec::new();
    assert_eq!(
        select_next_attention_session(&current, inventory.iter()),
        None
    );
}

#[test]
fn select_next_attention_session_skips_the_current_session() {
    let current = SessionRef::new("host", "current");
    let only_current = confirming("current", 10);
    assert_eq!(
        select_next_attention_session(&current, std::iter::once(&only_current)),
        None,
        "the open session is never its own next attention target"
    );

    // The exclusion is pair-scoped: a row with the same session id on another
    // Host is a different session and still qualifies.
    let mut other_host = confirming("current", 20);
    other_host.host_id = "other-host".into();
    let selected = select_next_attention_session(&current, std::iter::once(&other_host))
        .expect("another Host's session is not the current session");
    assert_eq!(selected.session, SessionRef::new("other-host", "current"));
}

#[test]
fn select_next_attention_session_prefers_the_most_recently_updated_pending_row() {
    let current = SessionRef::new("host", "current");
    let older = confirming("older", 100);
    let newer = confirming("newer", 300);
    // A row updated more recently but not waiting for the user never wins.
    let idle = row("idle", "/work", 900, false);
    let selected = select_next_attention_session(&current, [&older, &newer, &idle].into_iter())
        .expect("a pending row");
    assert_eq!(selected.session, SessionRef::new("host", "newer"));
    assert_eq!(selected.title, "title newer");
}

#[test]
fn select_next_attention_session_breaks_updated_ties_by_session_id() {
    let current = SessionRef::new("host", "current");
    let zed = confirming("zed", 200);
    let alpha = confirming("alpha", 200);
    let selected =
        select_next_attention_session(&current, [&zed, &alpha].into_iter()).expect("a pending row");
    assert_eq!(
        selected.session.session_id, "alpha",
        "equal update times break on ascending session id"
    );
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
    let selection = projection.delivery_selection(
        false,
        Some(AppDeliveryChoice::Steer),
        AppDeliveryChoice::Queue,
    );
    assert_eq!(selection.selected, Some(AppDeliveryChoice::Queue));
    assert_eq!(selection.choices, vec![AppDeliveryChoice::Queue]);
}

#[test]
fn effective_running_delivery_is_a_table() {
    use AppDeliveryChoice::{Queue, Send, Steer};
    // (preference, advertised running modes, expected)
    let cases: &[(AppDeliveryChoice, &[AppDeliveryChoice], AppDeliveryChoice)] = &[
        // The configured preference wins when the source advertises it.
        (Queue, &[Queue, Steer], Queue),
        (Steer, &[Queue, Steer], Steer),
        // A preference the source does not advertise falls back to the
        // projected default (queue first), never to an unavailable mode.
        (Steer, &[Queue], Queue),
        (Send, &[Queue, Steer], Queue),
        // Only steer advertised: the default is steer.
        (Queue, &[Steer], Steer),
        (Steer, &[Steer], Steer),
        // Nothing advertised: the native queue is the last resort.
        (Steer, &[], Queue),
        (Queue, &[], Queue),
    ];
    for (preference, choices, expected) in cases {
        assert_eq!(
            effective_running_delivery(*preference, choices),
            *expected,
            "preference {preference:?} with choices {choices:?}"
        );
    }
}

#[test]
fn effective_idle_delivery_is_a_table() {
    use AppDeliveryChoice::{Queue, Send, Steer};
    let cases: &[(&[AppDeliveryChoice], AppDeliveryChoice)] = &[
        (&[Queue, Send, Steer], Send),
        (&[Queue, Send], Send),
        // Start-if-idle is not advertised: the projected default wins.
        (&[Queue, Steer], Queue),
        (&[Queue], Queue),
        (&[Steer], Steer),
        (&[Send], Send),
        // Nothing advertised: the native queue is the last resort.
        (&[], Queue),
    ];
    for (choices, expected) in cases {
        assert_eq!(
            effective_idle_delivery(choices),
            *expected,
            "choices {choices:?}"
        );
    }
}

#[test]
fn delivery_selection_projects_the_effective_running_and_idle_modes() {
    let caps = capabilities(&["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"], true);
    let projection = CapabilityProjection::from_session(Some(&caps));
    let idle = projection.delivery_selection(false, None, AppDeliveryChoice::Steer);
    assert_eq!(idle.running, Some(AppDeliveryChoice::Steer));
    assert_eq!(idle.idle, Some(AppDeliveryChoice::Send));
    let running = projection.delivery_selection(true, None, AppDeliveryChoice::Steer);
    assert_eq!(running.running, Some(AppDeliveryChoice::Steer));
    assert_eq!(
        running.choices,
        vec![AppDeliveryChoice::Queue, AppDeliveryChoice::Steer]
    );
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
fn picker_groups_models_once_and_marks_the_effective_model() {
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
    assert!(!picker.show_groups);
    assert!(!picker.stale);
    assert!(picker.failures.is_empty());
    assert_eq!(picker.groups.len(), 1);
    let group = &picker.groups[0];
    assert_eq!(group.id, "openai");
    assert_eq!(group.name, "OpenAI");
    assert!(group.is_effective);
    assert_eq!(group.models.len(), 2);
    assert_eq!(
        group
            .models
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["gpt", "plain"]
    );
    let gpt = &group.models[0];
    assert_eq!(gpt.provider, "openai");
    assert_eq!(gpt.provider_name, "OpenAI");
    assert_eq!(gpt.model_name, "GPT");
    assert_eq!(gpt.default_effort, "high");
    assert_eq!(gpt.efforts.len(), 2);
    assert_eq!(gpt.efforts[0].id, "low");
    assert_eq!(gpt.efforts[1].name, "High");
    assert!(gpt.is_effective);
    assert!(gpt.is_default);
    assert!(!gpt.disambiguate_provider);
    let plain = &group.models[1];
    assert!(plain.efforts.is_empty());
    assert!(!plain.is_effective);
    assert!(!plain.is_default);
    assert_eq!(
        group
            .models
            .iter()
            .filter(|model| model.is_effective)
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["gpt"]
    );
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.provider, "openai");
    assert_eq!(effective.provider_name.as_deref(), Some("OpenAI"));
    assert_eq!(effective.model, "gpt");
    assert_eq!(effective.effort.as_deref(), Some("low"));
    assert_eq!(effective.effort_name.as_deref(), Some("Low"));
    assert_eq!(effective.model_name, "GPT");
    assert!(!effective.disambiguate_provider);
    assert!(!effective.is_fallback);
    assert!(!effective.pending);
    assert_eq!(picker.default_note.as_deref(), Some("GPT · Low"));
}

#[test]
fn picker_marks_the_catalog_default_model_with_an_implicit_effort() {
    let mut catalog = catalog();
    catalog.default_selection = Some(ModelChoice {
        provider: "openai".into(),
        model: "gpt".into(),
        effort: None,
    });
    let picker = picker_view(&catalog, None, false);
    assert_eq!(picker.groups.len(), 1);
    assert_eq!(picker.groups[0].models.len(), 2);
    assert!(picker.groups[0].models[0].is_default);
    assert!(picker.groups[0].models[0].is_effective);
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.model, "gpt");
    assert_eq!(effective.effort.as_deref(), Some("high"));
    assert_eq!(effective.effort_name.as_deref(), Some("High"));
    assert_eq!(picker.default_note.as_deref(), Some("GPT · High"));
}

#[test]
fn picker_marks_a_default_model_without_an_effort() {
    let mut catalog = catalog();
    catalog.default_selection = Some(ModelChoice {
        provider: "openai".into(),
        model: "plain".into(),
        effort: None,
    });
    let picker = picker_view(&catalog, None, false);
    let group = &picker.groups[0];
    assert_eq!(
        group
            .models
            .iter()
            .filter(|model| model.is_default)
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["plain"]
    );
    assert_eq!(
        group
            .models
            .iter()
            .filter(|model| model.is_effective)
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["plain"]
    );
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.effort, None);
    assert_eq!(effective.effort_name, None);
    assert_eq!(effective.model_name, "Plain");
    assert_eq!(picker.default_note, None);
}

#[test]
fn picker_marks_default_and_effective_models_independently() {
    let mut catalog = catalog();
    catalog.default_selection = Some(ModelChoice {
        provider: "openai".into(),
        model: "plain".into(),
        effort: None,
    });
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
    let models = &picker.groups[0].models;
    assert!(models[0].is_effective);
    assert!(!models[0].is_default);
    assert!(!models[1].is_effective);
    assert!(models[1].is_default);
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.model, "gpt");
    assert_eq!(effective.effort.as_deref(), Some("low"));
    assert_eq!(picker.default_note.as_deref(), Some("GPT · Low"));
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
    assert_eq!(effective.effort.as_deref(), Some("high"));
    assert_eq!(effective.effort_name.as_deref(), Some("High"));
    assert!(picker.stale);
    assert!(picker.groups[0].is_effective);
    assert!(picker.groups[0].models[0].is_effective);
}

#[test]
fn session_list_sorts_active_rows_before_recency_and_filters_locally() {
    let mut rows = vec![
        row("a", "/work/alpha", 30, false),
        row("b", "/work/alpha", 50, false),
        row("c", "/work/beta", 10, false),
        row("e", "", 20, false),
        row("archived", "/work/beta", 100, true),
    ];
    let mut active = row("active", "", 1, false);
    active.status = SessionStatus::Running;
    active.pinned = true;
    rows.push(active);

    sort_session_rows(&mut rows);
    assert_eq!(
        rows.iter()
            .map(|row| row.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["active", "archived", "b", "a", "e", "c"]
    );

    let visible = rows
        .iter()
        .filter(|row| row.matches_filters(None, None, "", false))
        .map(|row| row.session_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(visible, vec!["active", "b", "a", "e", "c"]);

    let beta = rows
        .iter()
        .filter(|row| row.matches_filters(None, None, "BETA", false))
        .collect::<Vec<_>>();
    assert_eq!(beta.len(), 1);
    assert_eq!(beta[0].session_id, "c");

    // Whitespace-separated terms use AND semantics across title and cwd.
    let multiword = rows
        .iter()
        .filter(|row| row.matches_filters(None, None, "TITLE alpha", false))
        .map(|row| row.session_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(multiword, vec!["b", "a"]);
    let no_cross_row_and = rows
        .iter()
        .filter(|row| row.matches_filters(None, None, "title alpha beta", false))
        .count();
    assert_eq!(no_cross_row_and, 0);

    let alpha = rows
        .iter()
        .filter(|row| row.matches_filters(None, Some("/work/alpha"), "", false))
        .map(|row| row.session_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(alpha, vec!["b", "a"]);

    let all = rows
        .iter()
        .filter(|row| row.matches_filters(None, None, "", true))
        .count();
    assert_eq!(all, rows.len());
}

#[test]
fn workspace_summaries_group_by_instance_and_exact_cwd() {
    let mut rows = vec![
        row("a", "/work/alpha", 30, false),
        row("b", "/work/alpha", 50, false),
        row("c", "/work/beta", 10, false),
        row("empty", "", 90, false),
    ];
    let mut active = row("active", "/work/alpha", 20, false);
    active.status = SessionStatus::Running;
    rows.push(active);
    let mut other_agent = row("other", "/work/alpha", 5, false);
    other_agent.instance_id = "agent-2".into();
    rows.push(other_agent);

    let summaries = project_workspace_summaries(&rows);
    assert_eq!(summaries.len(), 3);
    let alpha = &summaries[0];
    assert_eq!(alpha.cwd, "/work/alpha");
    assert_eq!(alpha.name, "alpha");
    assert_eq!(alpha.instance_id, "agent");
    assert_eq!(alpha.session_count, 3);
    assert_eq!(alpha.active_count, 1);
    assert_eq!(alpha.latest_updated_at_unix_ms, 50);
    assert_eq!(summaries[1].cwd, "/work/beta");
    assert_eq!(summaries[1].session_count, 1);
    assert_eq!(summaries[2].instance_id, "agent-2");
    assert_eq!(summaries[2].session_count, 1);
    assert!(summaries.iter().all(|summary| !summary.cwd.is_empty()));
}

#[test]
fn paths_name_their_last_component() {
    assert_eq!(display_name("/work/alpha/"), "alpha");
    assert_eq!(display_name("/"), "/");
    assert_eq!(display_name(r"C:\Users\me\project"), "project");
    assert_eq!(display_name(r"C:\Users\me\project\"), "project");
    assert_eq!(display_name(r"\\server\share"), "share");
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
fn picker_keeps_catalog_group_order_with_one_group_per_provider() {
    let catalog = multi_provider_catalog();
    let picker = picker_view(&catalog, None, false);
    assert!(picker.show_groups);
    assert_eq!(
        picker
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect::<Vec<_>>(),
        vec!["openai", "anthropic"]
    );
    assert!(picker.groups[0].is_effective);
    assert!(!picker.groups[1].is_effective);
    assert_eq!(picker.groups[1].name, "Anthropic");
    assert_eq!(picker.groups[1].models.len(), 1);
    assert!(!picker.groups[1].models[0].is_default);
    assert_eq!(
        picker
            .groups
            .iter()
            .flat_map(|group| group.models.iter())
            .filter(|model| model.is_effective)
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["gpt"]
    );
}

#[test]
fn picker_shows_groups_only_for_multiple_providers_or_failures() {
    let single = picker_view(&catalog(), None, false);
    assert!(!single.show_groups);

    let multi = picker_view(&multi_provider_catalog(), None, false);
    assert!(multi.show_groups);

    let mut failed = catalog();
    failed.failures = vec![ModelProviderFailure {
        id: "anthropic".into(),
        name: "Anthropic".into(),
        code: "unsupported_capability".into(),
    }];
    let view = picker_view(&failed, None, false);
    assert!(view.show_groups);
    assert_eq!(view.groups.len(), 1);
    assert_eq!(view.failures.len(), 1);
    assert_eq!(view.failures[0].id, "anthropic");
    assert_eq!(view.failures[0].name, "Anthropic");
    assert_eq!(view.failures[0].code, "unsupported_capability");
}

#[test]
fn picker_shows_groups_when_only_a_failure_is_visible() {
    let catalog = ModelCatalog {
        default_selection: None,
        groups: vec![],
        failures: vec![ModelProviderFailure {
            id: "anthropic".into(),
            name: "Anthropic".into(),
            code: "timeout".into(),
        }],
        effect_scope: "session".into(),
        complete: false,
    };
    let picker = picker_view(&catalog, None, false);
    assert!(picker.groups.is_empty());
    assert!(picker.effective.is_none());
    assert_eq!(picker.failures.len(), 1);
    assert!(picker.show_groups);
}

#[test]
fn picker_disambiguates_model_names_shared_across_providers() {
    let catalog = ModelCatalog {
        default_selection: Some(ModelChoice {
            provider: "openai".into(),
            model: "shared".into(),
            effort: None,
        }),
        groups: vec![
            provider("openai", "OpenAI", vec![model("shared", "Shared", &[], "")]),
            provider(
                "azure",
                "Azure",
                vec![model("shared-azure", "Shared", &[], "")],
            ),
            provider("local", "Local", vec![model("unique", "Unique", &[], "")]),
            provider(
                "solo",
                "Solo",
                vec![
                    model("twin-a", "Twin", &[], ""),
                    model("twin-b", "Twin", &[], ""),
                ],
            ),
        ],
        failures: vec![],
        effect_scope: "session".into(),
        complete: true,
    };
    let picker = picker_view(&catalog, None, false);
    assert_eq!(picker.groups.len(), 4);
    assert!(picker.groups[0].models[0].disambiguate_provider);
    assert!(picker.groups[1].models[0].disambiguate_provider);
    assert!(!picker.groups[2].models[0].disambiguate_provider);
    // Two models with the same display name inside one provider are not a
    // cross-provider clash.
    assert!(picker.groups[3]
        .models
        .iter()
        .all(|model| !model.disambiguate_provider));
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.model, "shared");
    assert!(effective.disambiguate_provider);
    assert_eq!(effective.provider_name.as_deref(), Some("OpenAI"));
    assert!(picker.show_groups);
}

#[test]
fn effective_model_view_resolves_without_a_catalog() {
    let session = SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: false,
        next: Some(ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("low".into()),
        }),
        pending_known: true,
    };
    let view = effective_model_view(None, Some(&session)).expect("effective");
    assert_eq!(view.provider, "openai");
    assert_eq!(view.provider_name, None);
    assert_eq!(view.model, "gpt");
    assert_eq!(view.model_name, "gpt");
    assert_eq!(view.effort.as_deref(), Some("low"));
    assert_eq!(view.effort_name.as_deref(), Some("low"));
    assert!(!view.disambiguate_provider);
    assert!(!view.is_fallback);
    assert!(!view.pending);
    assert!(effective_model_view(None, None).is_none());
}

#[test]
fn picker_group_is_effective_only_when_it_contains_the_effective_model() {
    let catalog = catalog();
    let session = SessionModel {
        pending: None,
        last_used: None,
        default_selection: catalog.default_selection.clone(),
        default_is_fallback: false,
        next: Some(ModelChoice {
            provider: "openai".into(),
            model: "missing".into(),
            effort: None,
        }),
        pending_known: true,
    };
    let picker = picker_view(&catalog, Some(&session), true);
    assert!(picker.stale);
    assert!(!picker.groups[0].is_effective);
    assert!(picker.groups[0]
        .models
        .iter()
        .all(|model| !model.is_effective));
    let effective = picker.effective.expect("effective");
    assert_eq!(effective.model, "missing");
    assert_eq!(effective.model_name, "missing");
    assert_eq!(effective.effort, None);
    assert_eq!(picker.default_note, None);
}

#[test]
fn effective_model_view_falls_back_to_the_catalog_default() {
    let catalog = catalog();
    let view = effective_model_view(Some(&catalog), None).expect("effective");
    assert_eq!(view.provider, "openai");
    assert_eq!(view.provider_name.as_deref(), Some("OpenAI"));
    assert_eq!(view.model_name, "GPT");
    assert_eq!(view.effort.as_deref(), Some("high"));
    assert_eq!(view.effort_name.as_deref(), Some("High"));
}

#[test]
fn effective_model_view_tolerates_an_unknown_provider_or_model() {
    let catalog = catalog();
    let session = SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: false,
        next: Some(ModelChoice {
            provider: "other".into(),
            model: "missing".into(),
            effort: Some("max".into()),
        }),
        pending_known: true,
    };
    let view = effective_model_view(Some(&catalog), Some(&session)).expect("effective");
    assert_eq!(view.provider, "other");
    assert_eq!(view.provider_name, None);
    assert_eq!(view.model_name, "missing");
    // The explicit effort id survives even when the catalog cannot name it.
    assert_eq!(view.effort.as_deref(), Some("max"));
    assert_eq!(view.effort_name, None);
    assert!(!view.disambiguate_provider);
}

#[test]
fn empty_reason_requires_a_completed_row_less_page() {
    // An in-flight or still-loading page is not a confirmed empty result.
    assert_eq!(session_list_empty_reason(false, 0, true, false, 3), None);
    // Rows are visible, so nothing needs explaining.
    assert_eq!(session_list_empty_reason(true, 2, true, false, 3), None);
}

#[test]
fn empty_reason_prefers_archived_only_over_a_filtered_result() {
    assert_eq!(
        session_list_empty_reason(true, 0, false, false, 2),
        Some(SessionListEmptyReason::ArchivedOnly)
    );
    // The archive toggle already reveals those rows; the filter still explains
    // the rest.
    assert_eq!(
        session_list_empty_reason(true, 0, true, false, 2),
        Some(SessionListEmptyReason::ArchivedOnly)
    );
}

#[test]
fn empty_reason_reports_a_filter_only_when_no_archived_rows_are_hidden() {
    assert_eq!(
        session_list_empty_reason(true, 0, true, false, 0),
        Some(SessionListEmptyReason::Filtered)
    );
    // With archived rows visible, a zero-row page is genuinely filtered.
    assert_eq!(
        session_list_empty_reason(true, 0, true, true, 4),
        Some(SessionListEmptyReason::Filtered)
    );
    // No filter and no hidden archive: the Host really has no sessions.
    assert_eq!(session_list_empty_reason(true, 0, false, true, 0), None);
    assert_eq!(session_list_empty_reason(true, 0, false, false, 0), None);
}

// ---------------------------------------------------------------------------
// Invitation grammar (ported from the deleted iOS `InvitationParser`)
// ---------------------------------------------------------------------------

/// Unix milliseconds the invitation tests evaluate against.
const INVITATION_NOW_MS: i64 = 1_800_000_000_000;

fn app_link(access: &str, token: &str, host: &str) -> String {
    format!("whalerein://pair?access={access}&token={token}&host={host}")
}

#[test]
fn parses_an_application_invitation_link() {
    let invitation = parse_invitation(
        "whalerein://pair?access=https%3A%2F%2Fstudio-mac.access.whalerein.test&token=fixturetoken1234&host=studio-mac",
        INVITATION_NOW_MS,
    )
    .expect("valid application link");
    assert_eq!(invitation.token, "fixturetoken1234");
    assert_eq!(invitation.host_hint.as_deref(), Some("studio-mac"));
    assert_eq!(
        invitation.access_url,
        "https://studio-mac.access.whalerein.test/"
    );
}

#[test]
fn decodes_a_percent_encoded_access_url() {
    let invitation = parse_invitation(
        "whalerein://pair?access=https%3A%2F%2Fhost.example%2Fbase&token=abcdefgh12345&host=office",
        INVITATION_NOW_MS,
    )
    .expect("valid application link");
    assert_eq!(invitation.access_url, "https://host.example/base");
    assert_eq!(invitation.host_hint.as_deref(), Some("office"));
}

#[test]
fn parses_a_web_invitation_link() {
    let invitation = parse_invitation(
        "https://access.example/pair/start?token=abcdefgh12345&host=web-host",
        INVITATION_NOW_MS,
    )
    .expect("valid web link");
    assert_eq!(invitation.access_url, "https://access.example/pair/start");
    assert_eq!(invitation.host_hint.as_deref(), Some("web-host"));
    assert_eq!(invitation.token, "abcdefgh12345");
}

#[test]
fn trims_surrounding_whitespace() {
    let raw = "  \nwhalerein://pair?access=https%3A%2F%2Fstudio-mac.access.whalerein.test&token=fixturetoken1234&host=studio-mac\n ";
    assert!(parse_invitation(raw, INVITATION_NOW_MS).is_ok());
}

#[test]
fn rejects_an_empty_invitation() {
    assert_eq!(
        parse_invitation("   \n", INVITATION_NOW_MS),
        Err(PairingFailure::Empty)
    );
}

#[test]
fn rejects_a_non_url_string() {
    assert_eq!(
        parse_invitation("not a link", INVITATION_NOW_MS),
        Err(PairingFailure::Malformed)
    );
}

#[test]
fn rejects_an_unsupported_scheme() {
    assert_eq!(
        parse_invitation("ftp://pair?token=abcdefgh123", INVITATION_NOW_MS),
        Err(PairingFailure::UnsupportedScheme)
    );
}

#[test]
fn rejects_a_missing_token() {
    assert_eq!(
        parse_invitation(
            "whalerein://pair?access=https%3A%2F%2Fhost.example",
            INVITATION_NOW_MS
        ),
        Err(PairingFailure::MissingToken)
    );
    assert_eq!(
        parse_invitation("https://access.example/pair", INVITATION_NOW_MS),
        Err(PairingFailure::MissingToken)
    );
}

#[test]
fn rejects_an_invalid_access_url() {
    assert_eq!(
        parse_invitation(
            "whalerein://pair?access=not-a-url&token=abcdefgh123",
            INVITATION_NOW_MS
        ),
        Err(PairingFailure::InvalidAccessUrl)
    );
    assert_eq!(
        parse_invitation(
            "whalerein://pair?access=ftp%3A%2F%2Fhost.example&token=abcdefgh123",
            INVITATION_NOW_MS
        ),
        Err(PairingFailure::InvalidAccessUrl)
    );
}

#[test]
fn rejects_an_expired_invitation() {
    let link = format!(
        "whalerein://pair?access=https%3A%2F%2Fhost.example&token=abcdefgh12345&exp={}",
        (INVITATION_NOW_MS / 1000) - 60
    );
    assert_eq!(
        parse_invitation(&link, INVITATION_NOW_MS),
        Err(PairingFailure::Expired)
    );
}

#[test]
fn rejects_an_implausibly_short_token() {
    assert_eq!(
        parse_invitation(
            "whalerein://pair?access=https%3A%2F%2Fhost.example&token=short",
            INVITATION_NOW_MS
        ),
        Err(PairingFailure::Malformed)
    );
}

#[test]
fn rejects_a_token_outside_the_allowed_charset() {
    for token in ["abcdefgh+123", "abcdefgh 123", "abcdefgh/123", "abcdefghé"] {
        assert_eq!(
            parse_invitation(
                &app_link("https%3A%2F%2Fhost.example", token, "h"),
                INVITATION_NOW_MS
            ),
            Err(PairingFailure::Malformed),
            "token {token:?} must be rejected"
        );
    }
    // Every allowed punctuation byte is accepted.
    assert!(parse_invitation(
        &app_link("https%3A%2F%2Fhost.example", "abc-._~12", "h"),
        INVITATION_NOW_MS
    )
    .is_ok());
}

#[test]
fn round_trips_the_invitation_expiry() {
    let expiry_seconds = 1_900_000_000_i64;
    let link = format!(
        "whalerein://pair?access=https%3A%2F%2Fhost.example%2Faccess&token=abcdefgh12345&host=studio-mac&exp={expiry_seconds}"
    );
    let invitation = parse_invitation(&link, INVITATION_NOW_MS).expect("unexpired invitation");
    assert_eq!(invitation.expires_at_unix_ms, Some(expiry_seconds * 1000));
    assert_eq!(invitation.host_hint.as_deref(), Some("studio-mac"));
}

#[test]
fn rejects_an_unparseable_expiry() {
    assert_eq!(
        parse_invitation(
            "whalerein://pair?access=https%3A%2F%2Fhost.example&token=abcdefgh12345&exp=soon",
            INVITATION_NOW_MS
        ),
        Err(PairingFailure::Malformed)
    );
}

#[test]
fn rejects_non_finite_fractional_or_overflowing_expiry() {
    // `exp` is an integer Unix-seconds deadline. A float parser would accept
    // non-finite values (`inf` saturates to `i64::MAX`, never expiring) and
    // silently truncate fractions, turning malformed invitations into live or
    // misclassified ones.
    for expiry in ["inf", "infinity", "NaN", "1e309", "1800000000.5", "+-1"] {
        let link = format!(
            "whalerein://pair?access=https%3A%2F%2Fhost.example&token=abcdefgh12345&exp={expiry}"
        );
        assert_eq!(
            parse_invitation(&link, INVITATION_NOW_MS),
            Err(PairingFailure::Malformed),
            "exp={expiry:?} must be rejected as malformed"
        );
    }
}

#[test]
fn query_lookup_is_first_wins() {
    let invitation = parse_invitation(
        "whalerein://pair?access=https%3A%2F%2Ffirst.example&access=https%3A%2F%2Fsecond.example&token=firsttoken123&token=secondtoken456&host=first-host&host=second-host",
        INVITATION_NOW_MS,
    )
    .expect("valid link");
    assert_eq!(invitation.access_url, "https://first.example/");
    assert_eq!(invitation.token, "firsttoken123");
    assert_eq!(invitation.host_hint.as_deref(), Some("first-host"));
}

#[test]
fn an_empty_host_hint_is_absent() {
    let invitation = parse_invitation(
        "whalerein://pair?access=https%3A%2F%2Fhost.example&token=abcdefgh12345&host=",
        INVITATION_NOW_MS,
    )
    .expect("valid link");
    assert!(invitation.host_hint.is_none());
}

#[test]
fn rejects_an_oversized_invitation_before_parsing() {
    let oversized = format!(
        "whalerein://pair?access=https%3A%2F%2Fhost.example&token={}",
        "a".repeat(MAX_INVITATION_BYTES)
    );
    assert_eq!(
        parse_invitation(&oversized, INVITATION_NOW_MS),
        Err(PairingFailure::InvalidInput)
    );
}

#[test]
fn invitation_debug_output_never_prints_the_token() {
    let invitation = parse_invitation(
        "whalerein://pair?access=https%3A%2F%2Fhost.example&token=supersecrettoken",
        INVITATION_NOW_MS,
    )
    .expect("valid link");
    let debug = format!("{invitation:?}");
    assert!(!debug.contains("supersecrettoken"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

fn create_agent(id: &str) -> SessionListAgentSummary {
    SessionListAgentSummary {
        agent_id: id.to_owned(),
        name: id.to_owned(),
        origin: Some("dsh".to_owned()),
        is_online: true,
        availability: crate::app_state::snapshot::AgentAvailability::Online,
        needs_confirmation_count: 0,
    }
}

fn create_workspace(cwd: &str, instance_id: &str) -> WorkspaceSummaryView {
    WorkspaceSummaryView {
        cwd: cwd.to_owned(),
        name: display_name(cwd),
        instance_id: instance_id.to_owned(),
        session_count: 1,
        active_count: 0,
        latest_updated_at_unix_ms: 1,
    }
}

#[test]
fn create_seed_resolution_table() {
    let agents = [create_agent("agent-1"), create_agent("agent-2")];
    let workspaces = [
        create_workspace("/work/alpha/a", "agent-1"),
        create_workspace("/work/alpha/b", "agent-2"),
    ];
    let suggested = suggested_create_cwd(&workspaces);
    assert_eq!(suggested, "/work/alpha/");

    // (remembered (agent, cwd), projected agent, projected cwd, explicit default)
    type SeedCase<'a> = (
        Option<(&'a str, &'a str)>,
        Option<&'a str>,
        Option<&'a str>,
        bool,
    );
    let cases: Vec<SeedCase<'_>> = vec![
        // A remembered Agent still in the projected rows wins.
        (
            Some(("agent-1", "/work/alpha/a")),
            Some("agent-1"),
            Some("/work/alpha/a"),
            false,
        ),
        // A remembered Agent the Host no longer projects is dropped.
        (
            Some(("agent-retired", "/work/alpha/a")),
            None,
            Some("/work/alpha/a"),
            false,
        ),
        // The remembered directory wins over the recent-workspace suggestion.
        (
            Some(("agent-2", "/elsewhere/project")),
            Some("agent-2"),
            Some("/elsewhere/project"),
            false,
        ),
        // An explicit "Use Agent default" keeps its distinct flag while the cwd
        // still suggests the recent-workspace parent for the custom path row.
        (
            Some(("agent-1", "")),
            Some("agent-1"),
            Some(suggested.as_str()),
            true,
        ),
        // No remembered entry: the recent-workspace fallback applies.
        (None, None, Some(suggested.as_str()), false),
    ];
    for (remembered, agent, cwd, explicit) in cases {
        let seed = resolve_create_seed(remembered, &agents, Some(suggested.as_str()));
        assert_eq!(seed.agent_id.as_deref(), agent, "remembered {remembered:?}");
        assert_eq!(seed.cwd.as_deref(), cwd, "remembered {remembered:?}");
        assert_eq!(seed.explicit_default, explicit, "remembered {remembered:?}");
    }
}

#[test]
fn create_seed_has_no_cwd_without_a_remembered_or_suggested_directory() {
    let seed = resolve_create_seed(None, &[], None);
    assert_eq!(seed.agent_id, None);
    assert_eq!(seed.cwd, None);
    assert!(!seed.explicit_default);

    // An explicit default is still distinct from "no memory" when the Host has
    // no recent workspace to fall back to.
    let seed = resolve_create_seed(Some(("agent-1", "")), &[create_agent("agent-1")], None);
    assert_eq!(seed.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(seed.cwd, None);
    assert!(seed.explicit_default);
}

// ---------------------------------------------------------------------------
// Session-list display projection (moved out of the iOS shell)
// ---------------------------------------------------------------------------

fn agent_with(id: &str, online: bool, needs_confirmation: u32) -> SessionListAgentSummary {
    SessionListAgentSummary {
        agent_id: id.to_owned(),
        name: id.to_uppercase(),
        origin: Some("dsh".to_owned()),
        is_online: online,
        availability: if online {
            crate::app_state::snapshot::AgentAvailability::Online
        } else {
            crate::app_state::snapshot::AgentAvailability::Offline
        },
        needs_confirmation_count: needs_confirmation,
    }
}

fn host_row(state: HostConnectionState, code: Option<&str>, online: bool) -> HostRow {
    HostRow {
        host_id: "host".to_owned(),
        display_name: "Host".to_owned(),
        fingerprint: String::new(),
        access_origin: None,
        online,
        protocol_version: 1,
        agent_count: 1,
        summary_stale: false,
        connection_state: Some(state.as_wire().to_owned()).filter(|wire| !wire.is_empty()),
        connection: state,
        connection_code: code.map(str::to_owned),
        authority_lost: false,
        connection_since_unix_ms: 0,
        paired_locally: true,
        in_cloud_directory: false,
    }
}

#[test]
fn agent_chips_table() {
    // A single-Agent Host exposes no chip row, and neither does an empty
    // catalog: there is nothing to filter between.
    assert!(project_agent_chips(&[agent_with("dsh", true, 2)], None, false).is_empty());
    assert!(project_agent_chips(&[], None, true).is_empty());

    let agents = [agent_with("dsh", true, 2), agent_with("codex", false, 1)];
    let chips = project_agent_chips(&agents, None, true);
    assert_eq!(chips.len(), 3);
    assert_eq!(chips[0].id, AGENT_CHIP_ALL_ID);
    assert_eq!(chips[0].title, None);
    assert!(chips[0].is_all);
    assert!(chips[0].is_selected);
    // The All chip reports the Host as online while any Agent is online.
    assert!(chips[0].is_online);
    assert!(!chips[0].needs_attention);
    assert_eq!(chips[1].id, "dsh");
    assert_eq!(chips[1].title.as_deref(), Some("DSH"));
    assert!(!chips[1].is_selected);
    assert!(chips[1].needs_attention);
    assert_eq!(chips[2].id, "codex");
    assert!(!chips[2].is_online);
    assert!(chips[2].needs_attention);

    // An active Agent filter selects its chip, suppresses the All chip's
    // attention and hides the selected Agent's own pending-confirmation dot.
    let filtered = project_agent_chips(&agents, Some("dsh"), true);
    assert!(!filtered[0].is_selected);
    assert!(filtered[1].is_selected);
    assert!(!filtered[1].needs_attention);
    assert!(filtered[2].needs_attention);
}

fn section_workspace(cwd: &str, instance_id: &str) -> WorkspaceSummaryView {
    create_workspace(cwd, instance_id)
}

#[test]
fn project_sections_table() {
    use crate::app_state::snapshot::SessionProjectSectionView;

    let workspaces = [
        section_workspace("/work/a", "dsh"),
        section_workspace("/work/b", "codex"),
        section_workspace("/work/c", "dsh"),
        section_workspace("/work/retired", "agent-retired"),
    ];
    let agents = [agent_with("dsh", true, 0), agent_with("codex", false, 0)];

    // Single-Agent Host: one flat section in Core's workspace order.
    let flat = project_project_sections(&workspaces, &agents, false, None);
    assert_eq!(
        flat,
        vec![SessionProjectSectionView {
            id: PROJECTS_ALL_SECTION_ID.to_owned(),
            agent: None,
            projects: workspaces.to_vec(),
        }]
    );

    // An active Agent filter also keeps the flat order.
    let flat = project_project_sections(&workspaces, &agents, true, Some("dsh"));
    assert_eq!(flat.len(), 1);
    assert_eq!(flat[0].id, PROJECTS_ALL_SECTION_ID);
    assert_eq!(flat[0].projects.len(), workspaces.len());

    // A Multi-Agent Host with no filter groups per checked Agent in Agent order
    // and collects unknown Agents into the "other" section.
    let grouped = project_project_sections(&workspaces, &agents, true, None);
    assert_eq!(
        grouped
            .iter()
            .map(|section| section.id.as_str())
            .collect::<Vec<_>>(),
        vec!["dsh", "codex", PROJECTS_OTHER_SECTION_ID]
    );
    assert_eq!(
        grouped[0]
            .projects
            .iter()
            .map(|project| project.cwd.as_str())
            .collect::<Vec<_>>(),
        vec!["/work/a", "/work/c"]
    );
    assert_eq!(
        grouped[0]
            .agent
            .as_ref()
            .map(|agent| agent.agent_id.as_str()),
        Some("dsh")
    );
    assert!(grouped[2].agent.is_none());
    assert_eq!(grouped[2].projects[0].cwd, "/work/retired");

    // Agents with no workspace are not rendered as empty sections.
    let dsh_only = [section_workspace("/work/a", "dsh")];
    let grouped = project_project_sections(&dsh_only, &agents, true, None);
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].id, "dsh");

    // Without a checked catalog there is nothing to group by.
    let flat = project_project_sections(&workspaces, &[], true, None);
    assert_eq!(flat.len(), 1);
    assert_eq!(flat[0].id, PROJECTS_ALL_SECTION_ID);
}

#[test]
fn recent_workspaces_table() {
    let workspaces = [
        section_workspace("/work/alpha", "dsh"),
        section_workspace("/work/beta", "codex"),
        section_workspace("/work/alpha", "codex"),
        section_workspace("/work/gamma", "dsh"),
    ];
    let agents = [agent_with("dsh", true, 0), agent_with("codex", true, 0)];

    let variants = project_recent_workspaces(&workspaces, &agents);
    // One unprioritized variant plus one per checked Agent.
    assert_eq!(
        variants
            .iter()
            .map(|variant| variant.agent_id.as_deref())
            .collect::<Vec<_>>(),
        vec![None, Some("dsh"), Some("codex")]
    );
    // Core's order is preserved for the unprioritized variant and directories
    // are deduplicated by cwd.
    assert_eq!(
        variants[0]
            .workspaces
            .iter()
            .map(|workspace| workspace.cwd.as_str())
            .collect::<Vec<_>>(),
        vec!["/work/alpha", "/work/beta", "/work/gamma"]
    );
    // A prioritizing Agent's workspaces come first; the shared directory keeps
    // that Agent's row.
    assert_eq!(
        variants[1]
            .workspaces
            .iter()
            .map(|workspace| (workspace.cwd.as_str(), workspace.instance_id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("/work/alpha", "dsh"),
            ("/work/gamma", "dsh"),
            ("/work/beta", "codex"),
        ]
    );
    assert_eq!(
        variants[2].workspaces[0].cwd, "/work/beta",
        "codex's own workspace is ordered first"
    );

    // A Host without a checked Agent catalog still gets one variant per
    // workspace instance so the create sheet can prioritize any Agent it knows.
    let variants = project_recent_workspaces(&workspaces, &[]);
    assert_eq!(
        variants
            .iter()
            .map(|variant| variant.agent_id.as_deref())
            .collect::<Vec<_>>(),
        vec![None, Some("dsh"), Some("codex")]
    );
    assert_eq!(variants[0].agent_id, None);
    assert_eq!(variants[0].workspaces.len(), 3);

    // The list is capped so a long inventory cannot flood the create sheet.
    let many: Vec<WorkspaceSummaryView> = (0..RECENT_WORKSPACE_LIMIT + 4)
        .map(|index| section_workspace(&format!("/work/w{index}"), "dsh"))
        .collect();
    let variants = project_recent_workspaces(&many, &[agent_with("dsh", true, 0)]);
    assert_eq!(variants[0].workspaces.len(), RECENT_WORKSPACE_LIMIT);
    assert_eq!(
        variants[1].workspaces.len(),
        RECENT_WORKSPACE_LIMIT,
        "every Agent ordering is capped"
    );

    // No workspaces projects one empty unprioritized variant.
    let variants = project_recent_workspaces(&[], &[]);
    assert_eq!(variants.len(), 1);
    assert!(variants[0].workspaces.is_empty());
}

#[test]
fn disabled_agents_are_not_create_targets_or_project_variants() {
    use crate::app_state::snapshot::AgentAvailability;

    let mut retired = agent_with("retired", false, 0);
    retired.availability = AgentAvailability::Disabled;
    let active = agent_with("active", true, 0);
    let other = agent_with("other", true, 0);
    let agents = [retired.clone(), active, other];

    let seed = resolve_create_seed(Some(("retired", "/work/retired")), &agents, None);
    assert_eq!(
        seed.agent_id, None,
        "a remembered Agent that is disabled must not seed a create request"
    );

    let workspaces = [
        section_workspace("/work/retired", "retired"),
        section_workspace("/work/active", "active"),
        section_workspace("/work/other", "other"),
    ];
    let variants = project_recent_workspaces(&workspaces, &agents);
    assert_eq!(
        variants
            .iter()
            .map(|variant| variant.agent_id.as_deref())
            .collect::<Vec<_>>(),
        vec![None, Some("active"), Some("other")],
        "only enabled Agents get a recent-workspace ordering"
    );

    let sections = project_project_sections(&workspaces, &agents, true, None);
    assert!(
        sections.iter().all(|section| section.id != "retired"),
        "a disabled Agent must not own a project section"
    );
    assert_eq!(
        sections
            .iter()
            .flat_map(|section| section.projects.iter())
            .count(),
        3,
        "workspaces belonging only to a disabled Agent remain reachable under Other"
    );
}

#[test]
fn connection_presentation_table() {
    use crate::app_state::snapshot::HostConnectionState as State;
    use crate::app_state::snapshot::SessionConnectionPresentation as Badge;
    use crate::app_state::snapshot::SessionListDisplayState as Display;

    let online = agent_with("dsh", true, 0);
    let offline = agent_with("codex", false, 0);
    let connected = host_row(State::Connected, None, true);

    // Without a Host row there is nothing to describe but the opening attempt.
    assert_eq!(
        session_connection_presentation(None, false, Display::Loading, false, &[]),
        Badge::Connecting
    );

    // Cloud directory says online, but the monitor has not opened a connection
    // and no live inventory exists yet: the link is up, the page is syncing.
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::NeverOpened, None, true)),
            false,
            Display::Loading,
            false,
            &[],
        ),
        Badge::Syncing
    );

    // The same Host with a live inventory reports the online Agent count.
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::NeverOpened, None, true)),
            false,
            Display::Content,
            false,
            &[online.clone(), offline.clone()],
        ),
        Badge::Healthy {
            agent_count: Some(1)
        }
    );

    // Cached rows are never a live inventory: keep syncing instead of
    // claiming "Online".
    assert_eq!(
        session_connection_presentation(
            Some(&connected),
            true,
            Display::Content,
            false,
            std::slice::from_ref(&online),
        ),
        Badge::Syncing
    );

    // A failed refresh over cached rows keeps the Host report, never "0 Agents".
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::NeverOpened, None, true)),
            true,
            Display::Content,
            true,
            &[],
        ),
        Badge::Healthy { agent_count: None }
    );

    // Confirmed offline with cached rows keeps the offline-cached copy.
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::Offline, None, false)),
            true,
            Display::Content,
            false,
            &[],
        ),
        Badge::HostOffline { cached: true }
    );
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::Disconnected, None, false)),
            false,
            Display::Content,
            false,
            &[],
        ),
        Badge::HostOffline { cached: false }
    );

    // Reconnect and the terminal failure code each keep their own tier.
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::Reconnecting, None, true)),
            false,
            Display::Content,
            false,
            &[],
        ),
        Badge::Reconnecting
    );
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::Disconnected, Some("REVOKED"), true)),
            false,
            Display::Content,
            false,
            std::slice::from_ref(&online),
        ),
        Badge::Terminal {
            code: "revoked".to_owned()
        }
    );
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::Revoked, None, true)),
            false,
            Display::Content,
            false,
            &[],
        ),
        Badge::Terminal {
            code: "revoked".to_owned()
        }
    );

    // A reachable Hub stays Healthy even when its Agents are offline; per-Agent
    // availability is surfaced in the Agents status list instead of making the
    // computer look disconnected.
    assert_eq!(
        session_connection_presentation(
            Some(&connected),
            false,
            Display::Content,
            false,
            std::slice::from_ref(&offline),
        ),
        Badge::Healthy {
            agent_count: Some(0)
        }
    );
    assert_eq!(
        session_connection_presentation(
            Some(&connected),
            false,
            Display::Content,
            false,
            &[offline.clone(), agent_with("other", false, 0)],
        ),
        Badge::Healthy {
            agent_count: Some(0)
        }
    );

    // A loaded inventory with no Agent rows is a real, zero-Agent report.
    assert_eq!(
        session_connection_presentation(Some(&connected), false, Display::Empty, false, &[],),
        Badge::Healthy {
            agent_count: Some(0)
        }
    );

    // A failed initial load is not an authoritative inventory, so the badge
    // reports the Host only.
    assert_eq!(
        session_connection_presentation(
            Some(&host_row(State::Connecting, None, true)),
            false,
            Display::Failed,
            true,
            &[],
        ),
        Badge::Connecting
    );
    assert_eq!(
        session_connection_presentation(Some(&connected), false, Display::Failed, false, &[],),
        Badge::Healthy { agent_count: None }
    );
}
