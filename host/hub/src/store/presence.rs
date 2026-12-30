//! Authority-scoped device metadata, approval intents and revocation delivery.

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use whalerein_proto::PairingClaimStatus;

use super::grants::{mode_key, rights_to_i64};
use super::{display_segment, Store, StoreError, StoreResult};
use crate::{PublicKeyRef, Rights, ServiceMode};

pub(super) fn migrate(tx: &Transaction<'_>) -> StoreResult<()> {
    tx.execute_batch(
        "
        ALTER TABLE grants ADD COLUMN display_name TEXT NOT NULL DEFAULT '';
        ALTER TABLE grants ADD COLUMN platform TEXT NOT NULL DEFAULT '';
        ALTER TABLE grants ADD COLUMN last_activity INTEGER;
        UPDATE grants
           SET display_name = 'Device · ' || substr(device_id, -4)
         WHERE display_name = '';
        CREATE TABLE standalone_claims (
            authority TEXT NOT NULL,
            claim_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            public_key BLOB NOT NULL CHECK(length(public_key) = 32),
            auth_hash BLOB NOT NULL CHECK(length(auth_hash) = 32),
            finish_hash BLOB NOT NULL CHECK(length(finish_hash) = 32),
            token_hash TEXT NOT NULL,
            display_name TEXT NOT NULL,
            platform TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            state INTEGER NOT NULL,
            grant_id TEXT NOT NULL DEFAULT '',
            grant_generation INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (authority, claim_id),
            UNIQUE (authority, token_hash)
        );
        CREATE INDEX standalone_claim_expiry ON standalone_claims(authority, expires_at);
        CREATE TABLE host_ready_summary (
            authority TEXT PRIMARY KEY,
            route_generation INTEGER NOT NULL,
            agent_count INTEGER NOT NULL,
            connected_clients INTEGER NOT NULL,
            summary_at_unix_ms INTEGER NOT NULL
        );
        CREATE TABLE owner_revocations (
            authority TEXT NOT NULL,
            device_id TEXT NOT NULL,
            grant_id TEXT NOT NULL,
            generation INTEGER NOT NULL,
            PRIMARY KEY (authority, grant_id)
        );
    ",
    )?;
    Ok(())
}

pub(super) fn migrate_hybrid_claims(tx: &Transaction<'_>) -> StoreResult<()> {
    tx.execute_batch(
        "
        CREATE TABLE standalone_claims_pq (
            authority TEXT NOT NULL,
            claim_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            public_key BLOB NOT NULL CHECK(length(public_key) = 1984),
            auth_hash BLOB NOT NULL CHECK(length(auth_hash) = 32),
            finish_hash BLOB NOT NULL CHECK(length(finish_hash) = 32),
            token_hash TEXT NOT NULL,
            display_name TEXT NOT NULL,
            platform TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            state INTEGER NOT NULL,
            grant_id TEXT NOT NULL DEFAULT '',
            grant_generation INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (authority, claim_id),
            UNIQUE (authority, token_hash)
        );
        CREATE INDEX standalone_claim_pq_expiry ON standalone_claims_pq(authority, expires_at);
        ",
    )?;
    Ok(())
}

pub(crate) fn device_metadata(device_id: &str, name: &str, platform: &str) -> (String, String) {
    let platform = if platform.trim().is_empty() {
        "Device".into()
    } else {
        display_segment(platform)
    };
    let name = if name.chars().all(|ch| ch.is_control() || ch.is_whitespace()) {
        let mut suffix: Vec<_> = device_id.chars().rev().take(4).collect();
        suffix.reverse();
        format!("{platform} · {}", suffix.into_iter().collect::<String>())
    } else {
        display_segment(name)
    };
    (name, platform)
}

pub(crate) struct StandaloneClaim {
    pub claim_id: String,
    pub device_id: String,
    pub public_key: Vec<u8>,
    pub auth_hash: Vec<u8>,
    pub finish_hash: Vec<u8>,
    pub token_hash: String,
    pub display_name: String,
    pub platform: String,
    pub expires_at: i64,
    pub status: PairingClaimStatus,
    pub grant_id: String,
    pub grant_generation: i64,
}

fn read_claim(row: &rusqlite::Row<'_>) -> rusqlite::Result<StandaloneClaim> {
    let status = row.get::<_, i32>(9)?;
    Ok(StandaloneClaim {
        claim_id: row.get(0)?,
        device_id: row.get(1)?,
        public_key: row.get(2)?,
        auth_hash: row.get(3)?,
        finish_hash: row.get(4)?,
        token_hash: row.get(5)?,
        display_name: row.get(6)?,
        platform: row.get(7)?,
        expires_at: row.get(8)?,
        status: PairingClaimStatus::try_from(status).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Integer,
                Box::new(e),
            )
        })?,
        grant_id: row.get(10)?,
        grant_generation: row.get(11)?,
    })
}

const CLAIM_COLUMNS: &str =
    "claim_id, device_id, public_key, auth_hash, finish_hash, token_hash, display_name,
     platform, expires_at, state, grant_id, grant_generation";

pub(crate) struct PairedDevice {
    pub device_id: String,
    pub display_name: String,
    pub platform: String,
    pub revoked: bool,
    pub last_activity: Option<i64>,
}

pub(crate) struct OwnerRevocation {
    pub device_id: String,
    pub grant_id: String,
    pub generation: i64,
}

impl Store {
    pub(crate) fn record_summary(
        &self,
        authority: &str,
        generation: u64,
        agents: u32,
        clients: u32,
        now: i64,
    ) -> StoreResult<i64> {
        let generation = i64::try_from(generation)
            .map_err(|_| StoreError::Corrupt("route generation overflow".into()))?;
        Ok(self.lock().query_row(
            "INSERT INTO host_ready_summary
                (authority, route_generation, agent_count, connected_clients, summary_at_unix_ms)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(authority) DO UPDATE SET
                route_generation = excluded.route_generation,
                agent_count = excluded.agent_count,
                connected_clients = excluded.connected_clients,
                summary_at_unix_ms = MAX(host_ready_summary.summary_at_unix_ms + 1, excluded.summary_at_unix_ms)
             RETURNING summary_at_unix_ms",
            params![authority, generation, agents, clients, now],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn stage_standalone_claim(
        &self,
        authority: &str,
        claim: &StandaloneClaim,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "INSERT INTO standalone_claims_pq
                (authority, claim_id, device_id, public_key, auth_hash, finish_hash, token_hash,
                 display_name, platform, expires_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT DO NOTHING",
            params![
                authority,
                claim.claim_id,
                claim.device_id,
                claim.public_key,
                claim.auth_hash,
                claim.finish_hash,
                claim.token_hash,
                claim.display_name,
                claim.platform,
                claim.expires_at,
                claim.status as i32
            ],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn standalone_claim(
        &self,
        authority: &str,
        claim_id: &str,
    ) -> StoreResult<Option<StandaloneClaim>> {
        Ok(self.lock().query_row(
            &format!("SELECT {CLAIM_COLUMNS} FROM standalone_claims_pq WHERE authority = ?1 AND claim_id = ?2"),
            params![authority, claim_id],
            read_claim,
        ).optional()?)
    }

    /// Stage one claim the Host already approved because its invitation is still
    /// displayed in the owner's Pairing window.
    ///
    /// The insert applies the same admission rules as
    /// [`Self::decide_standalone_claim`]: an active grant for the device or a
    /// competing pending claim fences it. A fenced insert writes nothing, so a
    /// FINISH this Host cannot admit never leaves an orphaned pending-approval
    /// row behind for the owner to approve.
    pub(crate) fn stage_auto_approved_standalone_claim(
        &self,
        authority: &str,
        claim: &StandaloneClaim,
        now: i64,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "INSERT OR IGNORE INTO standalone_claims_pq
                (authority, claim_id, device_id, public_key, auth_hash, finish_hash, token_hash,
                 display_name, platform, expires_at, state, grant_id)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
             WHERE NOT EXISTS (SELECT 1 FROM grants existing
                 WHERE existing.authority = ?1 AND existing.device_id = ?3
                   AND existing.revoked_at IS NULL)
               AND NOT EXISTS (SELECT 1 FROM standalone_claims_pq other
                 WHERE other.authority = ?1 AND other.device_id = ?3
                   AND other.state = ?13 AND other.expires_at > ?14)",
            params![
                authority,
                claim.claim_id,
                claim.device_id,
                claim.public_key,
                claim.auth_hash,
                claim.finish_hash,
                claim.token_hash,
                claim.display_name,
                claim.platform,
                claim.expires_at,
                claim.status as i32,
                claim.grant_id,
                PairingClaimStatus::PendingApproval as i32,
                now,
            ],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn pending_standalone_claims(
        &self,
        authority: &str,
        now: i64,
    ) -> StoreResult<Vec<StandaloneClaim>> {
        let conn = self.lock();
        let mut query = conn.prepare(&format!(
            "SELECT {CLAIM_COLUMNS} FROM standalone_claims_pq WHERE authority = ?1 AND expires_at > ?2 AND state = ?3 ORDER BY expires_at, claim_id"))?;
        let rows = query.query_map(
            params![authority, now, PairingClaimStatus::PendingApproval as i32],
            read_claim,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Test support: rewrite one staged claim's decision state.
    ///
    /// A real device reaches `PendingApproval` only through the retired manual
    /// approval queue, so an owner-decision regression test has to rewind the
    /// automatically admitted claim it started from.
    #[cfg(test)]
    pub(crate) fn reset_standalone_claim_state(
        &self,
        authority: &str,
        claim_id: &str,
        state: PairingClaimStatus,
        grant_id: &str,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE standalone_claims_pq SET state = ?3, grant_id = ?4
             WHERE authority = ?1 AND claim_id = ?2",
            params![authority, claim_id, state as i32, grant_id],
        )?;
        Ok(())
    }

    pub(crate) fn prune_standalone_claims(&self, authority: &str, now: i64) -> StoreResult<()> {
        self.lock().execute(
            "DELETE FROM standalone_claims_pq WHERE authority = ?1 AND expires_at <= ?2",
            params![authority, now],
        )?;
        Ok(())
    }

    pub(crate) fn decide_standalone_claim(
        &self,
        authority: &str,
        claim_id: &str,
        approve: bool,
        now: i64,
    ) -> StoreResult<bool> {
        let decision = if approve {
            PairingClaimStatus::ApprovedPendingCommit
        } else {
            PairingClaimStatus::Rejected
        };
        let grant_id = if approve {
            crate::util::random_hex(16)
        } else {
            String::new()
        };
        let changed = self.lock().execute(
            "UPDATE standalone_claims_pq SET state = ?3, grant_id = ?4
             WHERE authority = ?1 AND claim_id = ?2 AND expires_at > ?5 AND state = ?6
               AND (?3 != ?7 OR (
                 NOT EXISTS (SELECT 1 FROM grants existing
                   WHERE existing.authority = standalone_claims_pq.authority
                     AND existing.device_id = standalone_claims_pq.device_id AND existing.revoked_at IS NULL)
                 AND NOT EXISTS (SELECT 1 FROM standalone_claims_pq other
                   WHERE other.authority = standalone_claims_pq.authority
                     AND other.device_id = standalone_claims_pq.device_id
                     AND other.state = ?7 AND other.expires_at > ?5)
               ))",
            params![
                authority,
                claim_id,
                decision as i32,
                grant_id,
                now,
                PairingClaimStatus::PendingApproval as i32,
                PairingClaimStatus::ApprovedPendingCommit as i32,
            ],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn commit_standalone_claim(
        &self,
        authority: &str,
        claim: &StandaloneClaim,
        generation: i64,
        now: i64,
    ) -> crate::HubResult<()> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let fence = tx.query_row(
            "SELECT grant_generation FROM applied_revocations WHERE authority = ?1 AND device_id = ?2",
            params![authority, claim.device_id], |row| row.get::<_, i64>(0),
        ).optional().map_err(StoreError::from)?;
        if fence.is_some_and(|fence| fence >= generation) {
            return Err(crate::HubError::Revoked);
        }
        let state = tx
            .query_row(
                "SELECT state, grant_generation FROM standalone_claims_pq
             WHERE authority = ?1 AND claim_id = ?2 AND expires_at > ?3",
                params![authority, claim.claim_id, now],
                |row| Ok((row.get::<_, i32>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        if let Some((state, recorded_generation)) = state {
            if state == PairingClaimStatus::Committed as i32 {
                if recorded_generation != generation {
                    return Err(crate::HubError::InvalidRequest(
                        "grant generation changed".into(),
                    ));
                }
                let active = tx.query_row(
                    "SELECT 1 FROM grants WHERE authority = ?1 AND grant_id = ?2 AND revoked_at IS NULL",
                    params![authority, claim.grant_id], |_| Ok(()),
                ).optional().map_err(StoreError::from)?;
                return active.ok_or(crate::HubError::Revoked);
            }
        }
        if state != Some((PairingClaimStatus::ApprovedPendingCommit as i32, 0)) {
            return Err(crate::HubError::PairingRequired);
        }
        let inserted = tx.execute(
            "INSERT INTO grants(authority, grant_id, device_id, mode, public_key, rights, created_at, display_name, platform)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT DO NOTHING",
            params![authority, claim.grant_id, claim.device_id, mode_key(ServiceMode::Standalone),
                PublicKeyRef::from_public_key(&claim.public_key).as_hex(), rights_to_i64(Rights::FULL),
                now, claim.display_name, claim.platform],
        ).map_err(StoreError::from)?;
        if inserted == 0 {
            return Err(crate::HubError::RecoveryRequired);
        }
        tx.execute(
            "INSERT INTO transport_peers(authority, device_id, public_key, grant_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(authority, device_id) DO UPDATE SET public_key=excluded.public_key,
                grant_id=excluded.grant_id, created_at=excluded.created_at",
            params![
                authority,
                claim.device_id,
                claim.public_key,
                claim.grant_id,
                now
            ],
        )
        .map_err(StoreError::from)?;
        tx.execute(
            "INSERT INTO installed_grant_generations(authority, device_id, grant_generation, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(authority, device_id) DO UPDATE SET
                grant_generation=excluded.grant_generation, updated_at=excluded.updated_at
             WHERE excluded.grant_generation > installed_grant_generations.grant_generation",
            params![authority, claim.device_id, generation, now],
        ).map_err(StoreError::from)?;
        tx.execute(
            "UPDATE standalone_claims_pq SET state = ?3, grant_generation = ?4 WHERE authority = ?1 AND claim_id = ?2",
            params![
                authority,
                claim.claim_id,
                PairingClaimStatus::Committed as i32,
                generation,
            ],
        )
        .map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        Ok(())
    }

    pub(crate) fn set_grant_metadata(
        &self,
        authority: &str,
        grant: &str,
        display_name: &str,
        platform: &str,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE grants SET display_name = ?3, platform = ?4 WHERE authority = ?1 AND grant_id = ?2",
            params![authority, grant, display_name, platform],
        )?;
        Ok(())
    }

    pub(crate) fn note_device_activity(
        &self,
        authority: &str,
        device_id: &str,
        now: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE grants SET last_activity = ?3 WHERE authority = ?1 AND device_id = ?2 AND revoked_at IS NULL
             AND (last_activity IS NULL OR last_activity < ?3 - 1500)",
            params![authority, device_id, now],
        )?;
        Ok(())
    }

    pub(crate) fn paired_devices(&self, authority: &str) -> StoreResult<Vec<PairedDevice>> {
        let conn = self.lock();
        let mut query = conn.prepare(
            "SELECT device_id, display_name, platform, revoked_at, last_activity
             FROM (SELECT device_id, display_name, platform, revoked_at, last_activity,
                          row_number() OVER (PARTITION BY device_id ORDER BY
                              (revoked_at IS NULL) DESC, created_at DESC, grant_id) AS latest
                   FROM grants WHERE authority = ?1)
             WHERE latest = 1 ORDER BY device_id",
        )?;
        let rows = query.query_map([authority], |row| {
            Ok(PairedDevice {
                device_id: row.get(0)?,
                display_name: row.get(1)?,
                platform: row.get(2)?,
                revoked: row.get::<_, Option<i64>>(3)?.is_some(),
                last_activity: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn enqueue_owner_revocation(
        &self,
        authority: &str,
        device_id: &str,
        now: i64,
    ) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((grant_id, generation)) = tx.query_row(
            "SELECT g.grant_id, COALESCE(i.grant_generation, 0) FROM grants g
             LEFT JOIN installed_grant_generations i ON i.authority = g.authority AND i.device_id = g.device_id
             WHERE g.authority = ?1 AND g.device_id = ?2 AND g.revoked_at IS NULL",
            params![authority, device_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        ).optional()? else { return Ok(false) };
        tx.execute(
            "UPDATE grants SET revoked_at = ?3, revoked_reason = 'owner' WHERE authority = ?1 AND grant_id = ?2",
            params![authority, grant_id, now],
        )?;
        tx.execute(
            "DELETE FROM attachments WHERE authority = ?1 AND grant_id = ?2",
            params![authority, grant_id],
        )?;
        tx.execute(
            "UPDATE attachment_objects SET expires_at = MIN(expires_at, ?3)
             WHERE authority = ?1 AND device_id = ?2",
            params![authority, device_id, now],
        )?;
        tx.execute(
            "DELETE FROM transport_peers WHERE authority = ?1 AND device_id = ?2 AND grant_id = ?3",
            params![authority, device_id, grant_id],
        )?;
        tx.execute(
            "INSERT INTO applied_revocations(authority, device_id, grant_generation, revoked_at, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(authority, device_id) DO UPDATE SET grant_generation = excluded.grant_generation,
                 revoked_at = excluded.revoked_at, applied_at = excluded.applied_at
             WHERE excluded.grant_generation >= applied_revocations.grant_generation",
            params![authority, device_id, generation, now],
        )?;
        tx.execute(
            "INSERT INTO owner_revocations(authority, device_id, grant_id, generation) SELECT ?1, ?2, ?3, ?4 WHERE ?4 > 0",
            params![authority, device_id, grant_id, generation],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn owner_revocations(&self, authority: &str) -> StoreResult<Vec<OwnerRevocation>> {
        let conn = self.lock();
        let mut query = conn.prepare(
            "SELECT device_id, grant_id, generation FROM owner_revocations WHERE authority = ?1 ORDER BY generation",
        )?;
        let rows = query.query_map([authority], |row| {
            Ok(OwnerRevocation {
                device_id: row.get(0)?,
                grant_id: row.get(1)?,
                generation: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn acknowledge_owner_revocation(
        &self,
        authority: &str,
        grant_id: &str,
    ) -> StoreResult<()> {
        self.lock().execute(
            "DELETE FROM owner_revocations WHERE authority = ?1 AND grant_id = ?2",
            params![authority, grant_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrated_presence_schema_reopens_and_preserves_summary_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.sqlite");
        let store = Store::open(&path).unwrap();
        for (table, columns) in [
            ("grants", &["display_name", "platform", "last_activity"][..]),
            (
                "standalone_claims_pq",
                &[
                    "state",
                    "grant_id",
                    "grant_generation",
                    "finish_hash",
                    "auth_hash",
                ][..],
            ),
            (
                "host_ready_summary",
                &[
                    "route_generation",
                    "agent_count",
                    "connected_clients",
                    "summary_at_unix_ms",
                ][..],
            ),
        ] {
            let conn = store.lock();
            let mut query = conn
                .prepare("SELECT name FROM pragma_table_info(?1)")
                .unwrap();
            let names = query
                .query_map([table], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            for name in columns {
                assert!(
                    names.iter().any(|column| column.as_str() == *name),
                    "{table}.{name} missing"
                );
            }
        }
        assert_eq!(
            store.record_summary("fixture", 4, 2, 3, 1000).unwrap(),
            1000
        );
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.record_summary("fixture", 4, 2, 2, 990).unwrap(), 1001);
        assert_eq!(store.record_summary("other", 4, 1, 0, 990).unwrap(), 990);
    }

    #[test]
    fn standalone_commit_failure_preserves_only_the_approval_intent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("host.sqlite")).unwrap();
        let authority = "standalone:fixture";
        let claim = StandaloneClaim {
            claim_id: "fixture-claim".into(),
            device_id: "fixture-device".into(),
            public_key: vec![1; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
            auth_hash: vec![2; 32],
            finish_hash: vec![3; 32],
            token_hash: "fixture-token-hash".into(),
            display_name: "Phone".into(),
            platform: "ios".into(),
            expires_at: 100,
            status: PairingClaimStatus::PendingApproval,
            grant_id: String::new(),
            grant_generation: 0,
        };
        assert!(store.stage_standalone_claim(authority, &claim).unwrap());
        let mut replay = StandaloneClaim {
            claim_id: "replayed".into(),
            ..claim
        };
        assert!(!store.stage_standalone_claim(authority, &replay).unwrap());
        replay.claim_id = "fixture-claim".into();
        assert!(store
            .decide_standalone_claim(authority, &replay.claim_id, true, 1)
            .unwrap());
        let approved = store
            .standalone_claim(authority, &replay.claim_id)
            .unwrap()
            .unwrap();
        assert_eq!(approved.status, PairingClaimStatus::ApprovedPendingCommit);
        assert!(!approved.grant_id.is_empty());
        let competing = StandaloneClaim {
            claim_id: "competing".into(),
            token_hash: "other-fixture-token-hash".into(),
            device_id: replay.device_id.clone(),
            public_key: replay.public_key.clone(),
            auth_hash: replay.auth_hash.clone(),
            finish_hash: replay.finish_hash.clone(),
            display_name: replay.display_name.clone(),
            platform: replay.platform.clone(),
            expires_at: replay.expires_at,
            status: replay.status,
            grant_id: String::new(),
            grant_generation: 0,
        };
        assert!(store.stage_standalone_claim(authority, &competing).unwrap());
        assert!(!store
            .decide_standalone_claim(authority, &competing.claim_id, true, 1)
            .unwrap());
        assert!(store
            .decide_standalone_claim(authority, &competing.claim_id, false, 1)
            .unwrap());
        store
            .lock()
            .execute_batch(
                "CREATE TEMP TRIGGER interrupt_commit BEFORE INSERT ON transport_peers
             BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;",
            )
            .unwrap();
        assert!(store
            .commit_standalone_claim(authority, &approved, 1, 2)
            .is_err());
        assert!(store
            .active_grant_for_device(authority, &approved.device_id)
            .unwrap()
            .is_none());
        let still_approved = store
            .standalone_claim(authority, &replay.claim_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            still_approved.status,
            PairingClaimStatus::ApprovedPendingCommit
        );
        assert_eq!(still_approved.grant_id, approved.grant_id);

        store
            .lock()
            .execute_batch("DROP TRIGGER interrupt_commit;")
            .unwrap();
        store
            .commit_standalone_claim(authority, &still_approved, 1, 3)
            .unwrap();
        assert_eq!(
            store
                .installed_generation(authority, &approved.device_id)
                .unwrap(),
            Some(1)
        );
        let paired = store.paired_devices(authority).unwrap();
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].display_name, "Phone");
        assert_eq!(paired[0].platform, "ios");
        assert!(!paired[0].revoked);
    }

    #[test]
    fn fallback_device_label_is_bounded_and_owner_readable() {
        assert_eq!(
            device_metadata("fixture-1234", "\n\t", "ios"),
            ("ios · 1234".into(), "ios".into())
        );
        let (name, _) = device_metadata("fixture-1234", &"x".repeat(100), "");
        assert_eq!(name.len(), 64);
    }
}
