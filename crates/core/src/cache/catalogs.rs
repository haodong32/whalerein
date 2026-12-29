//! Sealed per-Agent model catalog cache helpers.

use super::*;
use crate::session::SessionKey;
use rusqlite::{params, Connection, OptionalExtension};

impl Cache {
    fn model_catalog_aad(host_id: &str, agent_id: &str) -> String {
        format!("model_catalog:{host_id}:{agent_id}")
    }

    fn sealed_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> Result<Vec<u8>, CacheError> {
        let bytes = serde_json::to_vec(catalog).map_err(|_| CacheError::Corrupt)?;
        let aad = Self::model_catalog_aad(host_id, agent_id);
        self.seal(aad.as_bytes(), &bytes)
    }

    fn write_model_catalog(
        conn: &Connection,
        host_id: &str,
        agent_id: &str,
        sealed: &[u8],
    ) -> Result<(), CacheError> {
        conn.execute(
            "INSERT INTO model_catalogs(host_id, agent_id, catalog, updated_at_unix_ms)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(host_id,agent_id) DO UPDATE SET
                 catalog = excluded.catalog,
                 updated_at_unix_ms = excluded.updated_at_unix_ms",
            params![host_id, agent_id, sealed, crate::util::now_unix_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn put_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> Result<(), CacheError> {
        let sealed = self.sealed_model_catalog(host_id, agent_id, catalog)?;
        let conn = self.conn.lock().expect("cache mutex");
        Self::write_model_catalog(&conn, host_id, agent_id, &sealed)
    }

    /// Persist a per-Agent model catalog only while the cached session row
    /// still maps that session to the same Agent.
    ///
    /// The mapping check and catalog write share one write transaction, so an
    /// in-flight reassignment A→B can never let a late A load poison Agent A's
    /// shared catalog. A non-empty sealed summary attribution is authoritative
    /// and a divergent derived column is repaired from it; when the summary
    /// names no Agent, only the cache-first column hint can authorize a write.
    /// Returns `Ok(false)` when the mapping is absent or has moved; corrupt
    /// ciphertext is surfaced as `CacheError::Corrupt`. Callers treat a skipped
    /// write as optional cache persistence, not as an error.
    pub(crate) fn put_model_catalog_for_session(
        &self,
        host_id: &str,
        session_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> Result<bool, CacheError> {
        if host_id.is_empty() || session_id.is_empty() || agent_id.is_empty() {
            return Ok(false);
        }
        let sealed = self.sealed_model_catalog(host_id, agent_id, catalog)?;
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, Vec<u8>)> = tx
            .query_row(
                "SELECT agent_id, summary FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((column_agent, blob)) = current else {
            return Ok(false);
        };
        let key = SessionKey {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
        };
        let summary = self.session_summary(&key, &blob)?;
        if !summary.instance_id.is_empty() {
            if column_agent != summary.instance_id {
                Self::heal_session_agent_column(
                    &tx,
                    host_id,
                    session_id,
                    &blob,
                    &summary.instance_id,
                )?;
            }
            if summary.instance_id != agent_id {
                // Commit only the ciphertext-derived index repair; never write
                // a catalog under a different Agent than the sealed summary.
                tx.commit()?;
                return Ok(false);
            }
        } else if column_agent != agent_id {
            // The sealed summary names no Agent; the derived column is only a
            // cache-first resolution hint, never attribution.
            return Ok(false);
        }
        Self::write_model_catalog(&tx, host_id, agent_id, &sealed)?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn get_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
    ) -> Result<Option<crate::api::ModelCatalog>, CacheError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT catalog FROM model_catalogs WHERE host_id=?1 AND agent_id=?2",
                params![host_id, agent_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(blob) = blob else {
            return Ok(None);
        };
        let aad = Self::model_catalog_aad(host_id, agent_id);
        let bytes = self.open_blob(aad.as_bytes(), &blob)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| CacheError::Corrupt)
    }

    fn session_model_aad(host_id: &str, session_id: &str) -> String {
        format!("session_model:{host_id}:{session_id}")
    }

    pub(crate) fn put_session_model(
        &self,
        host_id: &str,
        session_id: &str,
        model: &crate::api::SessionModel,
    ) -> Result<(), CacheError> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(model).map_err(|_| CacheError::Corrupt)?;
        let aad = Self::session_model_aad(host_id, session_id);
        let sealed = self.seal(aad.as_bytes(), &bytes)?;
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute(
            "INSERT INTO session_models(host_id, session_id, model, updated_at_unix_ms)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(host_id,session_id) DO UPDATE SET
                 model = excluded.model,
                 updated_at_unix_ms = excluded.updated_at_unix_ms",
            params![host_id, session_id, sealed, crate::util::now_unix_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn get_session_model(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Result<Option<crate::api::SessionModel>, CacheError> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(None);
        }
        let blob: Option<Vec<u8>> = self
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT model FROM session_models WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(blob) = blob else {
            return Ok(None);
        };
        let aad = Self::session_model_aad(host_id, session_id);
        let bytes = self.open_blob(aad.as_bytes(), &blob)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| CacheError::Corrupt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::test_support::*;

    #[test]
    fn conditional_catalog_write_uses_sealed_attribution_not_a_tampered_index() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 1, "agent-a")],
                "remote",
                true,
            )
            .unwrap();
        let catalog_a = model_catalog("provider-a");
        let catalog_b = model_catalog("provider-b");

        tamper_session_agent(&cache, "host-1", "session-1", "agent-b");
        assert!(
            !cache
                .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
                .unwrap(),
            "a tampered column must not authorize a catalog write under the wrong Agent"
        );
        assert_eq!(raw_session_agent(&cache, "host-1", "session-1"), "agent-a");
        assert_eq!(cache.get_model_catalog("host-1", "agent-b").unwrap(), None);

        assert!(cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_a)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-a").unwrap(),
            Some(catalog_a.clone())
        );

        tamper_session_agent(&cache, "host-1", "session-1", "agent-b");
        assert!(cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_a)
            .unwrap());
        assert_eq!(raw_session_agent(&cache, "host-1", "session-1"), "agent-a");

        // Corrupt ciphertext cannot authorize a write through the index.
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute(
                "UPDATE sessions SET summary=X'000102', agent_id='agent-a'
                  WHERE host_id='host-1' AND session_id='session-1'",
                [],
            )
            .unwrap();
        }
        assert!(matches!(
            cache.put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_b),
            Err(CacheError::Corrupt)
        ));
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-a").unwrap(),
            Some(catalog_a),
            "a corrupt-summary reset must not overwrite the previously persisted catalog"
        );

        // When the sealed summary names no Agent, the derived column remains a
        // cache-first resolution hint; read attribution stays unmapped while
        // the hint can authorize optional per-Agent catalog persistence.
        cache
            .put_sessions("host-1", &[session("session-empty", 2)], "remote", true)
            .unwrap();
        tamper_session_agent(&cache, "host-1", "session-empty", "agent-hint");
        assert!(cache
            .put_model_catalog_for_session("host-1", "session-empty", "agent-hint", &catalog_b)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-hint").unwrap(),
            Some(catalog_b)
        );
        assert!(cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-empty".into(),
            })
            .unwrap()
            .unwrap()
            .instance_id
            .is_empty());
    }

    #[test]
    fn conditional_model_catalog_write_does_not_poison_a_reassigned_agent() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 1, "agent-a")],
                "remote",
                true,
            )
            .unwrap();
        let catalog_a = model_catalog("provider-a");
        let catalog_b = model_catalog("provider-b");

        assert!(!cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
            .unwrap());
        assert_eq!(cache.get_model_catalog("host-1", "agent-b").unwrap(), None);
        assert!(cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_a)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-a").unwrap(),
            Some(catalog_a.clone())
        );

        // Reassign the session while a stale Agent-A write is still in flight.
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 2, "agent-b")],
                "remote",
                true,
            )
            .unwrap();
        assert!(!cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_b)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-a").unwrap(),
            Some(catalog_a.clone()),
            "Agent A's shared catalog must not be poisoned by a late write"
        );
        assert!(cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-b").unwrap(),
            Some(catalog_b.clone())
        );
        assert!(!cache
            .put_model_catalog_for_session("host-1", "missing", "agent-a", &catalog_a)
            .unwrap());

        cache
            .replace_sessions("host-1", &[], "remote", true)
            .unwrap();
        assert!(!cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
            .unwrap());
    }

    #[test]
    fn model_catalog_round_trips_encrypted_per_agent() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("cache.sqlite3"), [7u8; 32]).unwrap();
        assert_eq!(cache.get_model_catalog("h1", "agent-a").unwrap(), None);
        let catalog = crate::api::ModelCatalog {
            default_selection: None,
            groups: vec![crate::api::ModelProvider {
                id: "deepseek".into(),
                name: "DeepSeek".into(),
                models: vec![crate::api::ModelEntry {
                    id: "v4".into(),
                    name: "DeepSeek-V4".into(),
                    efforts: vec![],
                    default_effort: String::new(),
                }],
            }],
            failures: vec![],
            effect_scope: "session".into(),
            complete: true,
        };
        cache.put_model_catalog("h1", "agent-a", &catalog).unwrap();
        assert_eq!(
            cache.get_model_catalog("h1", "agent-a").unwrap(),
            Some(catalog)
        );
        assert_eq!(cache.get_model_catalog("h1", "agent-b").unwrap(), None);
        cache.clear().unwrap();
        assert_eq!(cache.get_model_catalog("h1", "agent-a").unwrap(), None);
    }

    #[test]
    fn session_model_round_trips_encrypted_per_session_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("cache.sqlite3"), [9u8; 32]).unwrap();
        assert_eq!(cache.get_session_model("h1", "s1").unwrap(), None);
        assert_eq!(cache.get_session_model("", "s1").unwrap(), None);
        let model = crate::api::SessionModel {
            pending: None,
            last_used: None,
            default_selection: None,
            default_is_fallback: false,
            next: Some(crate::api::ModelChoice {
                provider: "openai".into(),
                model: "gpt-5".into(),
                effort: Some("high".into()),
            }),
            pending_known: true,
        };
        cache.put_session_model("", "s1", &model).unwrap();
        cache.put_session_model("h1", "s1", &model).unwrap();
        cache.put_session_model("h2", "s1", &model).unwrap();
        assert_eq!(
            cache.get_session_model("h1", "s1").unwrap(),
            Some(model.clone())
        );
        assert_eq!(cache.get_session_model("h1", "s2").unwrap(), None);

        cache.delete_host("h1").unwrap();
        assert_eq!(cache.get_session_model("h1", "s1").unwrap(), None);
        assert_eq!(cache.get_session_model("h2", "s1").unwrap(), Some(model));

        cache.clear().unwrap();
        assert_eq!(cache.get_session_model("h2", "s1").unwrap(), None);
    }

    #[test]
    fn replace_sessions_prunes_deleted_and_reassigned_session_models() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("cache.sqlite3"), [10u8; 32]).unwrap();
        let model = crate::api::SessionModel {
            pending: None,
            last_used: None,
            default_selection: None,
            default_is_fallback: false,
            next: Some(crate::api::ModelChoice {
                provider: "openai".into(),
                model: "gpt-5".into(),
                effort: None,
            }),
            pending_known: true,
        };
        cache
            .replace_sessions(
                "host-1",
                &[
                    agent_session("s-keep", 1, "agent-a"),
                    agent_session("s-move", 1, "agent-a"),
                    agent_session("s-drop", 1, "agent-a"),
                ],
                "remote",
                true,
            )
            .unwrap();
        cache.put_session_model("host-1", "s-keep", &model).unwrap();
        cache.put_session_model("host-1", "s-move", &model).unwrap();
        cache.put_session_model("host-1", "s-drop", &model).unwrap();

        // Replace with s-keep unchanged, s-move reassigned to agent-b, s-drop removed.
        cache
            .replace_sessions(
                "host-1",
                &[
                    agent_session("s-keep", 2, "agent-a"),
                    agent_session("s-move", 2, "agent-b"),
                ],
                "remote",
                true,
            )
            .unwrap();

        assert_eq!(
            cache.get_session_model("host-1", "s-keep").unwrap(),
            Some(model)
        );
        assert_eq!(cache.get_session_model("host-1", "s-move").unwrap(), None);
        assert_eq!(cache.get_session_model("host-1", "s-drop").unwrap(), None);
    }
}
