//! Shared fixtures for cache unit tests.

use super::*;

pub(crate) fn summary(title: &str) -> SessionSummary {
    SessionSummary::from(whalerein_proto::SessionSummary {
        session_id: "same".into(),
        title: title.into(),
        ..Default::default()
    })
}

pub(crate) fn session(session_id: &str, updated_at_unix_ms: i64) -> SessionSummary {
    SessionSummary::from(whalerein_proto::SessionSummary {
        session_id: session_id.into(),
        title: session_id.into(),
        updated_at_unix_ms,
        ..Default::default()
    })
}

pub(crate) fn agent_session(
    session_id: &str,
    updated_at_unix_ms: i64,
    agent_id: &str,
) -> SessionSummary {
    let mut summary = session(session_id, updated_at_unix_ms);
    summary.instance_id = agent_id.to_owned();
    summary
}

pub(crate) fn model_catalog(provider: &str) -> crate::api::ModelCatalog {
    crate::api::ModelCatalog {
        default_selection: None,
        groups: vec![crate::api::ModelProvider {
            id: provider.to_owned(),
            name: provider.to_owned(),
            models: Vec::new(),
        }],
        failures: Vec::new(),
        effect_scope: "session".into(),
        complete: true,
    }
}

pub(crate) fn backfill_marker(cache: &Cache) -> Option<String> {
    cache
        .conn
        .lock()
        .expect("cache mutex")
        .query_row(
            "SELECT value FROM meta WHERE key='session_agents_backfilled'",
            [],
            |row| row.get(0),
        )
        .ok()
}

pub(crate) fn raw_session_agent(cache: &Cache, host_id: &str, session_id: &str) -> String {
    cache
        .conn
        .lock()
        .expect("cache mutex")
        .query_row(
            "SELECT agent_id FROM sessions WHERE host_id=?1 AND session_id=?2",
            params![host_id, session_id],
            |row| row.get(0),
        )
        .unwrap()
}

pub(crate) fn tamper_session_agent(cache: &Cache, host_id: &str, session_id: &str, agent_id: &str) {
    cache
        .conn
        .lock()
        .expect("cache mutex")
        .execute(
            "UPDATE sessions SET agent_id=?1 WHERE host_id=?2 AND session_id=?3",
            params![agent_id, host_id, session_id],
        )
        .unwrap();
}
