//! Durable Agent identity, incarnation metadata and sharing consent.

use std::collections::BTreeSet;
use std::fmt;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::{Store, StoreError, StoreResult};
use crate::adapter::{AgentCandidate, AttachedInstance};
use crate::types::{CapabilitySet, StoreKind};
use crate::util::now_unix_ms;

#[cfg(test)]
use crate::types::InstanceIdentity;

/// Availability of an enrolled instance as last observed by this Hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Availability {
    #[serde(rename = "ready")]
    Online,
    #[serde(rename = "offline")]
    Offline,
    #[serde(rename = "stale")]
    Stale,
    #[serde(rename = "conflict")]
    Conflict,
    #[serde(rename = "identity_unstable")]
    IdentityUnstable,
}

impl Availability {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Online => "ready",
            Self::Conflict => "conflict",
            Self::IdentityUnstable => "identity_unstable",
            Self::Offline => "offline",
            Self::Stale => "stale",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "ready" | "online" => Self::Online,
            "conflict" => Self::Conflict,
            "identity_unstable" => Self::IdentityUnstable,
            "stale" => Self::Stale,
            _ => Self::Offline,
        }
    }
}

const CATALOG_GENERATION_PREFIX: &str = "source_catalog_generation:";

fn catalog_generation_key(authority: &str) -> String {
    format!("{CATALOG_GENERATION_PREFIX}{authority}")
}

/// Highest source-catalog generation issued for one authority.
///
/// The stored high-water mark is combined with the highest per-Agent
/// generation so a database migrated from per-Agent generations resumes at a
/// value at least as high as anything already issued. An empty authority
/// starts at zero.
fn read_catalog_generation(conn: &rusqlite::Connection, authority: &str) -> StoreResult<u64> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![catalog_generation_key(authority)],
            |row| row.get(0),
        )
        .optional()?;
    let stored = stored
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let instance: u64 = conn.query_row(
        "SELECT COALESCE(MAX(visibility_generation), 0) FROM agents WHERE authority_id = ?1",
        params![authority],
        |row| row.get(0),
    )?;
    Ok(stored.max(instance))
}

/// Allocate one new authority-scoped catalog generation inside a write
/// transaction.
///
/// Every checked-set or checked-incarnation change advances this one value,
/// so two Agents whose per-Agent fences advance independently cannot mask each
/// other's catalog changes.
fn bump_catalog_generation(conn: &rusqlite::Connection, authority: &str) -> StoreResult<u64> {
    let next = read_catalog_generation(conn, authority)?.saturating_add(1);
    persist_catalog_generation(conn, authority, next)?;
    Ok(next)
}

/// Raise the stored high-water mark without ever lowering it.
///
/// Forgetting an unchecked Agent persists the generation in force before its
/// row disappears, so a later catalog never appears older than one a client
/// already observed.
fn persist_catalog_generation(
    conn: &rusqlite::Connection,
    authority: &str,
    generation: u64,
) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value
         WHERE CAST(meta.value AS INTEGER) < CAST(excluded.value AS INTEGER)",
        params![catalog_generation_key(authority), generation.to_string()],
    )?;
    Ok(())
}

/// Durable registration plus its current runtime incarnation.
#[derive(Clone)]
pub struct InstanceRow {
    pub public_id: String,
    pub registration: String,
    pub product_key: String,
    pub incarnation: String,
    pub label: String,
    pub endpoint_fingerprint: String,
    pub profile: String,
    pub current_endpoint: Option<String>,
    pub started_at_unix_ms: Option<i64>,
    pub last_seen_unix_ms: i64,
    pub store: StoreKind,
    pub capabilities: CapabilitySet,
    pub availability: Availability,
    pub checked: bool,
    pub visibility_generation: u64,
}

impl fmt::Debug for InstanceRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstanceRow")
            .field("public_id", &self.public_id)
            .field("product_key", &self.product_key)
            .field("label", &self.label)
            .field("store", &self.store)
            .field("availability", &self.availability)
            .field("checked", &self.checked)
            .field("visibility_generation", &self.visibility_generation)
            .finish_non_exhaustive()
    }
}

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn agent_by_key(
        &self,
        authority: &str,
        product: &str,
        agent_key: &str,
    ) -> StoreResult<Option<InstanceRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "{INSTANCE_SELECT} WHERE authority_id = ?1 AND product = ?2 AND agent_key = ?3"
                ),
                params![authority, product, agent_key],
                instance_from_row,
            )
            .optional()?)
    }

    pub(crate) fn resolve_agent(
        &self,
        authority: &str,
        display_name: &str,
        candidate: &AgentCandidate,
        attached: &AttachedInstance,
    ) -> StoreResult<InstanceRow> {
        if candidate.agent_key.is_empty() {
            return Err(StoreError::Corrupt("agent key is empty".into()));
        }
        let product = &attached.identity.product_key;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let select = format!(
            "{INSTANCE_SELECT} WHERE authority_id = ?1 AND product = ?2 AND agent_key = ?3"
        );
        let find = |key: &str| -> StoreResult<Option<InstanceRow>> {
            Ok(tx
                .query_row(&select, params![authority, product, key], instance_from_row)
                .optional()?)
        };
        if let Some(row) = find(&candidate.agent_key)? {
            tx.commit()?;
            return Ok(row);
        }

        // A verified attachment can recover its exact migrated registration.
        // Labels and endpoint fingerprints cannot establish continuity.
        let legacy_key = format!("legacy:{}", attached.identity.registration);
        if let Some(row) = find(&legacy_key)? {
            tx.execute(
                "UPDATE agents SET agent_key = ?3, profile = ?4, locator = ?5
                 WHERE authority_id = ?1 AND agent_id = ?2",
                params![
                    authority,
                    row.public_id,
                    candidate.agent_key,
                    display_segment(&candidate.profile),
                    candidate.locator
                ],
            )?;
        } else {
            let id = uuid::Uuid::now_v7().to_string();
            let name = allocate_agent_name(&tx, authority, display_name, &candidate.display_hint)?;
            let (kind, store_id, opt_in) = store_kind_columns(&attached.identity.store);
            tx.execute(
                "INSERT INTO agents(authority_id, agent_id, product, agent_key, name, profile,
                     locator, state, created_at, registration, store_kind, store_id,
                     store_opt_in, capabilities, checked, visibility_generation)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'offline', ?8, ?2, ?9, ?10, ?11, '[]', 0, 0)",
                params![
                    authority,
                    id,
                    product,
                    candidate.agent_key,
                    name,
                    display_segment(&candidate.profile),
                    candidate.locator,
                    now_unix_ms(),
                    kind,
                    store_id,
                    opt_in
                ],
            )?;
        }
        let row = find(&candidate.agent_key)?
            .ok_or_else(|| StoreError::Corrupt("resolved agent vanished".into()))?;
        tx.commit()?;
        Ok(row)
    }

    pub(crate) fn forget_agent(&self, authority: &str, row: &InstanceRow) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Keep the catalog high-water mark when the last row carrying it is
        // deleted; forget only removes unchecked Agents, so the checked set
        // itself does not change.
        let catalog_generation = read_catalog_generation(&tx, authority)?;
        let deleted = tx.execute(
            "DELETE FROM agents WHERE authority_id = ?1 AND agent_id = ?2 AND checked = 0",
            params![authority, row.public_id],
        )? == 1;
        if deleted {
            persist_catalog_generation(&tx, authority, catalog_generation)?;
            for table in ["sessions", "approvals", "questions", "attachments"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE authority = ?1 AND registration = ?2"),
                    params![authority, row.registration],
                )?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub(crate) fn transition_agent(
        &self,
        authority: &str,
        row: &InstanceRow,
        active: Option<(&AttachedInstance, &crate::adapter::EndpointRef)>,
        state: Availability,
    ) -> StoreResult<InstanceRow> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<(i64, String)> = tx
            .query_row(
                "SELECT checked, state FROM agents WHERE authority_id = ?1 AND agent_id = ?2",
                params![authority, row.public_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let incarnation = active.map(|(source, _)| source.identity.incarnation.as_str());
        let revoke_visibility = row.incarnation != incarnation.unwrap_or_default()
            || (state == Availability::Conflict && row.availability != state);
        let now = now_unix_ms();
        if revoke_visibility {
            if state == Availability::Conflict {
                // Inventory reported by a different live process may reuse a
                // native ID. Retire aliases before accepting either inventory.
                tx.execute(
                    "DELETE FROM sessions WHERE authority = ?1 AND registration = ?2",
                    params![authority, row.registration],
                )?;
            } else {
                tx.execute(
                    "UPDATE sessions SET stale = 1, active = 0
                     WHERE authority = ?1 AND registration = ?2",
                    params![authority, row.registration],
                )?;
            }
            // The Host clears its live instance on restart. A fresh attach
            // can re-prove the same native incarnation without replacing
            // the approval guard that was shown to the device.
            tx.execute(
                "UPDATE approvals SET retired = 1, active = 0
                 WHERE authority = ?1 AND registration = ?2
                   AND (?3 IS NULL OR incarnation <> ?3 OR ?4 = 'conflict')",
                params![authority, row.registration, incarnation, state.as_str()],
            )?;
            tx.execute(
                "UPDATE questions SET retired = 1, active = 0
                 WHERE authority = ?1 AND registration = ?2",
                params![authority, row.registration],
            )?;
        }
        tx.execute(
            "UPDATE agents SET state = ?3, current_instance_id = ?4, current_endpoint = ?5,
                 endpoint_fingerprint = ?6,
                 started_at = CASE WHEN ?4 IS NULL THEN NULL
                                   WHEN current_instance_id IS NOT ?4 THEN ?7 ELSE started_at END,
                 last_seen_at = ?7, visibility_generation = visibility_generation + ?8
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![
                authority,
                row.public_id,
                state.as_str(),
                incarnation,
                active.map(|(_, endpoint)| endpoint.descriptor.as_str()),
                active.map(|(_, endpoint)| endpoint.fingerprint.as_str()),
                now,
                revoke_visibility as i64
            ],
        )?;
        if let Some((attached, _)) = active {
            let (kind, store_id, opt_in) = store_kind_columns(&attached.identity.store);
            tx.execute(
                "UPDATE agents SET capabilities = ?3, store_kind = ?4, store_id = ?5, store_opt_in = ?6
                 WHERE authority_id = ?1 AND agent_id = ?2",
                params![authority, row.public_id, capabilities_json(&attached.capabilities)?, kind, store_id, opt_in],
            )?;
        }
        // Availability is catalog-visible for checked Agents. A checked state
        // change must advance the authority generation even when the
        // incarnation did not change (for example Conflict -> Offline after
        // resolve_conflict, or Stale -> Online on same-incarnation
        // re-registration), so Core can reject an older catalog instead of
        // accepting an equal-generation one.
        let previous_checked = previous.as_ref().is_some_and(|(checked, _)| *checked != 0);
        let state_changed = previous
            .as_ref()
            .is_some_and(|(_, previous_state)| previous_state != state.as_str());
        if previous_checked && (revoke_visibility || state_changed) {
            bump_catalog_generation(&tx, authority)?;
        }
        let row = tx.query_row(
            &format!("{INSTANCE_SELECT} WHERE authority_id = ?1 AND agent_id = ?2"),
            params![authority, row.public_id],
            instance_from_row,
        )?;
        tx.commit()?;
        Ok(row)
    }

    #[cfg(test)]
    pub fn insert_instance(
        &self,
        authority: &str,
        identity: &InstanceIdentity,
        public_id: &str,
        endpoint_fingerprint: &str,
        capabilities: &CapabilitySet,
        availability: Availability,
    ) -> StoreResult<()> {
        let (kind, store_id, opt_in) = store_kind_columns(&identity.store);
        self.lock().execute(
            "INSERT INTO agents(authority_id, agent_id, registration, product, agent_key, current_instance_id,
                                   name, profile, endpoint_fingerprint, store_kind, store_id, store_opt_in,
                                   capabilities, state, checked, visibility_generation,
                                   created_at, last_seen_at)
             VALUES(?1, ?2, ?3, ?4, ?3, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, ?13, ?13)",
            params![
                authority,
                public_id,
                identity.registration,
                identity.product_key,
                identity.incarnation,
                identity.label,
                endpoint_fingerprint,
                kind,
                store_id,
                opt_in,
                capabilities_json(capabilities)?,
                availability.as_str(),
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn instance_by_public(
        &self,
        authority: &str,
        public_id: &str,
    ) -> StoreResult<Option<InstanceRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{INSTANCE_SELECT} WHERE authority_id = ?1 AND agent_id = ?2"),
                params![authority, public_id],
                instance_from_row,
            )
            .optional()?)
    }

    pub fn instance_by_registration(
        &self,
        authority: &str,
        registration: &str,
    ) -> StoreResult<Option<InstanceRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{INSTANCE_SELECT} WHERE authority_id = ?1 AND registration = ?2"),
                params![authority, registration],
                instance_from_row,
            )
            .optional()?)
    }

    pub(crate) fn shared_agent_count(&self, authority: &str) -> StoreResult<u64> {
        Ok(self.lock().query_row(
            "SELECT count(*) FROM agents WHERE authority_id = ?1 AND checked = 1",
            [authority],
            |row| row.get(0),
        )?)
    }

    pub fn instances(&self, authority: &str) -> StoreResult<Vec<InstanceRow>> {
        let conn = self.lock();
        let mut statement = conn.prepare(&format!(
            "{INSTANCE_SELECT} WHERE authority_id = ?1 ORDER BY created_at ASC"
        ))?;
        let rows = statement.query_map(params![authority], instance_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[cfg(test)]
    pub fn update_instance_metadata(
        &self,
        authority: &str,
        public_id: &str,
        label: &str,
        capabilities: &CapabilitySet,
        availability: Availability,
        now: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE agents SET name = ?3, capabilities = ?4, state = ?5, last_seen_at = ?6
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![
                authority,
                public_id,
                label,
                capabilities_json(capabilities)?,
                availability.as_str(),
                now,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn set_inventory_state(
        &self,
        authority: &str,
        agent: &InstanceRow,
        availability: Availability,
    ) -> StoreResult<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<(i64, String)> = tx
            .query_row(
                "SELECT checked, state FROM agents WHERE authority_id = ?1 AND agent_id = ?2",
                params![authority, agent.public_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let changed = tx.execute(
            "UPDATE agents SET state = ?5,
                 last_seen_at = CASE WHEN ?5 = 'ready' THEN ?6 ELSE last_seen_at END
             WHERE authority_id = ?1 AND agent_id = ?2 AND visibility_generation = ?3
                 AND current_instance_id = ?4 AND checked = 1
                 AND state IN ('ready', 'stale')",
            params![
                authority,
                agent.public_id,
                agent.visibility_generation,
                agent.incarnation,
                availability.as_str(),
                now_unix_ms()
            ],
        )?;
        // Online/Stale is catalog-visible presence, so a checked change moves
        // the authority-scoped generation like any other availability change.
        if changed > 0 {
            if let Some((checked, state)) = previous {
                if checked != 0 && state != availability.as_str() {
                    bump_catalog_generation(&tx, authority)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_instance_availability(
        &self,
        authority: &str,
        public_id: &str,
        availability: Availability,
        now: i64,
    ) -> StoreResult<()> {
        let mut conn = self.lock();
        // This mutator reads the committed `(checked, state)` before writing.
        // A deferred transaction would take a read snapshot at the SELECT and
        // then upgrade to a writer; if another embedded writer (a second
        // connection to the same state file) commits in that window, SQLite
        // rejects the upgrade with `SQLITE_BUSY_SNAPSHOT`. Taking the write
        // lock at BEGIN makes competing writers serialize instead, matching
        // `transition_agent` and `set_inventory_state`.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<(i64, String)> = tx
            .query_row(
                "SELECT checked, state FROM agents WHERE authority_id = ?1 AND agent_id = ?2",
                params![authority, public_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        self.run_availability_write_hook();
        tx.execute(
            "UPDATE agents SET state = ?3,
                    last_seen_at = CASE WHEN ?3 = 'ready' THEN ?4 ELSE last_seen_at END,
                    current_instance_id = CASE WHEN ?3 = 'offline' THEN NULL ELSE current_instance_id END,
                    current_endpoint = CASE WHEN ?3 = 'offline' THEN NULL ELSE current_endpoint END,
                    started_at = CASE WHEN ?3 = 'offline' THEN NULL ELSE started_at END
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id, availability.as_str(), now],
        )?;
        if let Some((checked, state)) = previous {
            if checked != 0 && state != availability.as_str() {
                bump_catalog_generation(&tx, authority)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_all_offline(&self, authority: &str) -> StoreResult<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE agents SET state = 'offline', current_instance_id = NULL, current_endpoint = NULL, started_at = NULL
             WHERE authority_id = ?1",
            params![authority],
        )?;
        if changed > 0 {
            bump_catalog_generation(&tx, authority)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Current authority-scoped source catalog generation.
    pub fn catalog_generation(&self, authority: &str) -> StoreResult<u64> {
        read_catalog_generation(&self.lock(), authority)
    }

    /// Read the checked rows and the authority generation they belong to as
    /// one consistent snapshot.
    ///
    /// The rows and generation are read inside one deferred read transaction,
    /// so a commit from another connection either appears in both or neither.
    /// A catalog can never pair rows from generation `G` with generation
    /// `G + 1`.
    pub fn catalog_snapshot(&self, authority: &str) -> StoreResult<(u64, Vec<InstanceRow>)> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let rows = {
            let mut statement = tx.prepare(&format!(
                "{INSTANCE_SELECT} WHERE authority_id = ?1 AND checked = 1 ORDER BY created_at ASC"
            ))?;
            let mapped = statement.query_map(params![authority], instance_from_row)?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            out
        };
        self.run_catalog_read_hook();
        let generation = read_catalog_generation(&tx, authority)?;
        tx.commit()?;
        Ok((generation, rows))
    }

    /// Atomically read every registered instance (checked and disabled) with
    /// the authority's catalog generation.
    pub fn all_instances_snapshot(&self, authority: &str) -> StoreResult<(u64, Vec<InstanceRow>)> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let rows = {
            let mut statement = tx.prepare(&format!(
                "{INSTANCE_SELECT} WHERE authority_id = ?1 ORDER BY created_at ASC"
            ))?;
            let mapped = statement.query_map(params![authority], instance_from_row)?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            out
        };
        let generation = read_catalog_generation(&tx, authority)?;
        tx.commit()?;
        Ok((generation, rows))
    }

    /// Change the checked flag and advance the visibility generations.
    ///
    /// A redundant request is a no-op: the generation only moves when the
    /// checked set actually changes, so it cannot fence live readers.
    pub fn set_instance_checked(
        &self,
        authority: &str,
        public_id: &str,
        checked: bool,
        _now: i64,
    ) -> StoreResult<u64> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current, was_checked): (u64, i64) = tx.query_row(
            "SELECT visibility_generation, checked FROM agents
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if (was_checked != 0) == checked {
            return Ok(current);
        }
        let next = current.saturating_add(1);
        tx.execute(
            "UPDATE agents SET checked = ?3, visibility_generation = ?4
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id, checked as i64, next as i64],
        )?;
        bump_catalog_generation(&tx, authority)?;
        tx.commit()?;
        Ok(next)
    }

    pub fn bump_instance_generation(&self, authority: &str, public_id: &str) -> StoreResult<u64> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: u64 = tx.query_row(
            "SELECT visibility_generation FROM agents WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id],
            |row| row.get(0),
        )?;
        let next = current.saturating_add(1);
        tx.execute(
            "UPDATE agents SET visibility_generation = ?3 WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id, next as i64],
        )?;
        bump_catalog_generation(&tx, authority)?;
        tx.commit()?;
        Ok(next)
    }

    /// Advance every instance that exposes `store_id`.
    pub fn bump_generations_for_store(&self, authority: &str, store_id: &str) -> StoreResult<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE agents SET visibility_generation = visibility_generation + 1
             WHERE authority_id = ?1 AND store_id = ?2",
            params![authority, store_id],
        )?;
        if changed > 0 {
            bump_catalog_generation(&tx, authority)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_store_consent(
        &self,
        authority: &str,
        store_id: &str,
        granted: bool,
        now: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO store_consent(authority, store_id, granted, updated_at)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(authority, store_id) DO UPDATE SET
                 granted = excluded.granted, updated_at = excluded.updated_at",
            params![authority, store_id, granted as i64, now],
        )?;
        Ok(())
    }

    pub fn store_consent(&self, authority: &str, store_id: &str) -> StoreResult<bool> {
        let granted: Option<i64> = self
            .lock()
            .query_row(
                "SELECT granted FROM store_consent WHERE authority = ?1 AND store_id = ?2",
                params![authority, store_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(granted.unwrap_or(0) != 0)
    }
}

const INSTANCE_SELECT: &str = "SELECT agent_id, registration, product,
    COALESCE(current_instance_id, ''), name, COALESCE(endpoint_fingerprint, ''), store_kind,
    store_id, store_opt_in, capabilities, state, checked, visibility_generation, profile,
    COALESCE(last_seen_at, 0), current_endpoint, started_at FROM agents";

fn instance_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InstanceRow> {
    let kind: String = row.get(6)?;
    let store_id: Option<String> = row.get(7)?;
    let opt_in: i64 = row.get(8)?;
    Ok(InstanceRow {
        public_id: row.get(0)?,
        registration: row.get(1)?,
        product_key: row.get(2)?,
        incarnation: row.get(3)?,
        label: row.get(4)?,
        endpoint_fingerprint: row.get(5)?,
        store: store_kind_from_columns(&kind, store_id, opt_in != 0),
        capabilities: capabilities_from_json(&row.get::<_, String>(9)?),
        availability: Availability::parse(&row.get::<_, String>(10)?),
        checked: row.get::<_, i64>(11)? != 0,
        visibility_generation: row.get(12)?,
        profile: row.get(13)?,
        last_seen_unix_ms: row.get(14)?,
        current_endpoint: row.get(15)?,
        started_at_unix_ms: row.get(16)?,
    })
}

pub(crate) fn display_segment(value: &str) -> String {
    let clean = value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    let result: String = clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(64)
        .collect();
    let bounded = result.trim_end();
    if bounded.is_empty() {
        "default".into()
    } else {
        bounded.into()
    }
}

pub(super) fn allocate_agent_name(
    tx: &Transaction<'_>,
    authority: &str,
    display_name: &str,
    hint: &str,
) -> StoreResult<String> {
    let base = format!(
        "{} · {}",
        display_segment(display_name),
        display_segment(hint)
    );
    let mut name = base.clone();
    let mut suffix = 2;
    while tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE authority_id = ?1 AND name = ?2)",
        params![authority, name],
        |row| row.get::<_, bool>(0),
    )? {
        name = format!("{base} ({suffix})");
        suffix += 1;
    }
    Ok(name)
}

fn store_kind_columns(store: &StoreKind) -> (&'static str, Option<&str>, i64) {
    match store {
        StoreKind::Isolated => ("isolated", None, 0),
        StoreKind::Shared { store_id, opt_in } => {
            ("shared", Some(store_id.as_str()), *opt_in as i64)
        }
    }
}

fn store_kind_from_columns(kind: &str, store_id: Option<String>, opt_in: bool) -> StoreKind {
    match kind {
        "shared" => StoreKind::Shared {
            store_id: store_id.unwrap_or_default(),
            opt_in,
        },
        _ => StoreKind::Isolated,
    }
}

fn capabilities_json(capabilities: &CapabilitySet) -> StoreResult<String> {
    serde_json::to_string(capabilities).map_err(|error| StoreError::Corrupt(error.to_string()))
}

fn capabilities_from_json(value: &str) -> CapabilitySet {
    serde_json::from_str::<CapabilitySet>(value).unwrap_or_else(|_| BTreeSet::new())
}
