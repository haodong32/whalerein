//! Device grants, invitation consumption and revocation generations.

use std::fmt;

use rusqlite::{params, OptionalExtension};

use super::{Store, StoreResult};
use crate::types::{Rights, ServiceMode};

/// Device grant row. Only a public-key reference is stored.
#[derive(Clone)]
pub struct GrantRow {
    pub grant_id: String,
    pub device_id: String,
    pub mode: ServiceMode,
    pub public_key: String,
    pub rights: Rights,
    pub revoked_at: Option<i64>,
    pub created_at: i64,
}

impl fmt::Debug for GrantRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrantRow")
            .field("grant_id", &self.grant_id)
            .field("mode", &self.mode)
            .field("rights", &self.rights)
            .field("revoked", &self.revoked_at.is_some())
            .finish_non_exhaustive()
    }
}

/// Pairing invitation row. Only a hash of the invitation secret is stored.
#[derive(Clone)]
pub struct InvitationRow {
    pub invitation_id: String,
    pub secret_hash: String,
    pub mode: ServiceMode,
    pub rights: Rights,
    pub created_at: i64,
    pub expires_at: i64,
    pub redeemed_at: Option<i64>,
    pub redeemed_grant: Option<String>,
}

impl fmt::Debug for InvitationRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InvitationRow")
            .field("invitation_id", &self.invitation_id)
            .field("mode", &self.mode)
            .field("rights", &self.rights)
            .field("redeemed", &self.redeemed_at.is_some())
            .finish_non_exhaustive()
    }
}

impl Store {
    pub fn insert_grant(&self, authority: &str, grant: &GrantRow) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO grants(authority, grant_id, device_id, mode, public_key, rights,
                                created_at, revoked_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                authority,
                grant.grant_id,
                grant.device_id,
                mode_key(grant.mode),
                grant.public_key,
                rights_to_i64(grant.rights),
                grant.created_at,
                grant.revoked_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_grant_rights(
        &self,
        authority: &str,
        grant_id: &str,
        rights: Rights,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE grants SET rights = ?3 WHERE authority = ?1 AND grant_id = ?2",
            params![authority, grant_id, rights_to_i64(rights)],
        )?;
        Ok(())
    }

    pub fn active_grant_for_device(
        &self,
        authority: &str,
        device: &str,
    ) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND device_id = ?2 AND revoked_at IS NULL
                 ORDER BY created_at DESC LIMIT 1",
                params![authority, device],
                grant_from_row,
            )
            .optional()?)
    }

    /// Latest grant for a device, including a revoked one.
    pub fn latest_grant_for_device(
        &self,
        authority: &str,
        device: &str,
    ) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND device_id = ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![authority, device],
                grant_from_row,
            )
            .optional()?)
    }

    pub fn grant_for_device_key(
        &self,
        authority: &str,
        device: &str,
        public_key: &str,
    ) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND device_id = ?2 AND public_key = ?3
                 ORDER BY created_at DESC LIMIT 1",
                params![authority, device, public_key],
                grant_from_row,
            )
            .optional()?)
    }

    pub fn grant_by_id(&self, authority: &str, grant_id: &str) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND grant_id = ?2",
                params![authority, grant_id],
                grant_from_row,
            )
            .optional()?)
    }

    pub fn upsert_transport_peer(
        &self,
        authority: &str,
        device_id: &str,
        public_key: &[u8],
        grant_id: &str,
        created_at: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO transport_peers (authority, device_id, public_key, grant_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(authority, device_id) DO UPDATE SET
               public_key = excluded.public_key,
               grant_id = excluded.grant_id,
               created_at = excluded.created_at",
            params![authority, device_id, public_key, grant_id, created_at],
        )?;
        Ok(())
    }

    /// Every Device with a staged transport peer under one authority. The
    /// transport subscribes to each Device's presence lane from this list.
    pub fn transport_peer_devices(&self, authority: &str) -> StoreResult<Vec<String>> {
        let guard = self.lock();
        let mut statement = guard.prepare(
            "SELECT device_id FROM transport_peers WHERE authority = ?1 ORDER BY device_id",
        )?;
        let rows = statement.query_map(params![authority], |row| row.get::<_, String>(0))?;
        let mut devices = Vec::new();
        for device in rows {
            devices.push(device?);
        }
        Ok(devices)
    }

    pub fn transport_peer(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Option<(Vec<u8>, String)>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT public_key, grant_id FROM transport_peers
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn self_status_peer(
        &self,
        authority: &str,
        device_id: &str,
        grant_id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT public_key FROM transport_peers
             WHERE authority = ?1 AND device_id = ?2 AND grant_id = ?3
             UNION ALL
             SELECT public_key FROM retained_transport_peers
             WHERE authority = ?1 AND device_id = ?2 AND grant_id = ?3
             LIMIT 1",
                params![authority, device_id, grant_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn delete_transport_peer(&self, authority: &str, device_id: &str) -> StoreResult<()> {
        self.lock().execute(
            "DELETE FROM transport_peers WHERE authority = ?1 AND device_id = ?2",
            params![authority, device_id],
        )?;
        Ok(())
    }

    /// Record one authoritative Device revocation.
    ///
    /// A replay at an older grant generation never replaces the stored fence;
    /// the first final replay therefore stays effective even if Access repeats
    /// a stale notice after a reconnect. The replay watermark still advances,
    /// so the stale notice is recorded as applied without lowering the fence.
    pub fn record_revocation(
        &self,
        authority: &str,
        device_id: &str,
        grant_generation: i64,
        replay_id: &str,
        revoked_at: i64,
        applied_at: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO applied_revocations
                 (authority, device_id, grant_generation, replay_id, revoked_at, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(authority, device_id) DO UPDATE SET
               grant_generation = MAX(
                   applied_revocations.grant_generation,
                   excluded.grant_generation
               ),
               replay_id = excluded.replay_id,
               revoked_at = excluded.revoked_at,
               applied_at = excluded.applied_at",
            params![
                authority,
                device_id,
                grant_generation,
                replay_id,
                revoked_at,
                applied_at
            ],
        )?;
        Ok(())
    }

    /// Whether this Device has an applied revocation in this authority.
    pub fn is_revoked(&self, authority: &str, device_id: &str) -> StoreResult<bool> {
        Ok(self
            .lock()
            .query_row(
                "SELECT 1 FROM applied_revocations
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Highest revoked grant generation for this Device, if any.
    pub fn revocation_generation(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_generation FROM applied_revocations
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Persist the grant generation this Host installed for a Device.
    ///
    /// Only a newer generation replaces the stored value. A stale handshake
    /// that still names an older generation must not roll the installed
    /// generation back and let an old revocation fence the repaired grant.
    pub fn record_installed_generation(
        &self,
        authority: &str,
        device_id: &str,
        grant_generation: i64,
        updated_at: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO installed_grant_generations
                 (authority, device_id, grant_generation, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(authority, device_id) DO UPDATE SET
               grant_generation = excluded.grant_generation,
               updated_at = excluded.updated_at
             WHERE excluded.grant_generation >= installed_grant_generations.grant_generation",
            params![authority, device_id, grant_generation, updated_at],
        )?;
        Ok(())
    }

    /// The grant generation this Host installed for a Device, if known.
    pub fn installed_generation(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_generation FROM installed_grant_generations
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn revoke_grant(
        &self,
        authority: &str,
        grant_id: &str,
        reason: &str,
        now: i64,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "UPDATE grants SET revoked_at = ?3, revoked_reason = ?4
             WHERE authority = ?1 AND grant_id = ?2 AND revoked_at IS NULL",
            params![authority, grant_id, now, reason],
        )?;
        Ok(changed > 0)
    }

    // ------------------------------------------------------------------
    // Invitations
    // ------------------------------------------------------------------

    pub fn insert_invitation(
        &self,
        authority: &str,
        invitation: &InvitationRow,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO invitations(authority, invitation_id, secret_hash, mode, rights,
                                     created_at, expires_at, redeemed_at, redeemed_grant)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                authority,
                invitation.invitation_id,
                invitation.secret_hash,
                mode_key(invitation.mode),
                rights_to_i64(invitation.rights),
                invitation.created_at,
                invitation.expires_at,
                invitation.redeemed_at,
                invitation.redeemed_grant,
            ],
        )?;
        Ok(())
    }

    pub fn invitation(
        &self,
        authority: &str,
        invitation_id: &str,
    ) -> StoreResult<Option<InvitationRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT invitation_id, secret_hash, mode, rights, created_at, expires_at,
                        redeemed_at, redeemed_grant
                 FROM invitations WHERE authority = ?1 AND invitation_id = ?2",
                params![authority, invitation_id],
                |row| {
                    Ok(InvitationRow {
                        invitation_id: row.get(0)?,
                        secret_hash: row.get(1)?,
                        mode: mode_from_key(&row.get::<_, String>(2)?),
                        rights: rights_from_i64(row.get(3)?),
                        created_at: row.get(4)?,
                        expires_at: row.get(5)?,
                        redeemed_at: row.get(6)?,
                        redeemed_grant: row.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn redeem_invitation(
        &self,
        authority: &str,
        invitation_id: &str,
        grant_id: &str,
        now: i64,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "UPDATE invitations SET redeemed_at = ?3, redeemed_grant = ?4
             WHERE authority = ?1 AND invitation_id = ?2 AND redeemed_at IS NULL",
            params![authority, invitation_id, now, grant_id],
        )?;
        Ok(changed > 0)
    }

    pub fn cancel_invitation(&self, authority: &str, invitation_id: &str) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "DELETE FROM invitations
             WHERE authority = ?1 AND invitation_id = ?2 AND redeemed_at IS NULL",
            params![authority, invitation_id],
        )?;
        Ok(changed > 0)
    }
}

fn grant_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GrantRow> {
    Ok(GrantRow {
        grant_id: row.get(0)?,
        device_id: row.get(1)?,
        mode: mode_from_key(&row.get::<_, String>(2)?),
        public_key: row.get(3)?,
        rights: rights_from_i64(row.get(4)?),
        revoked_at: row.get(5)?,
        created_at: row.get(6)?,
    })
}

pub(super) fn mode_key(mode: ServiceMode) -> &'static str {
    match mode {
        ServiceMode::Cloud => "cloud",
        ServiceMode::Standalone => "standalone",
    }
}

fn mode_from_key(value: &str) -> ServiceMode {
    match value {
        "standalone" => ServiceMode::Standalone,
        _ => ServiceMode::Cloud,
    }
}

pub(super) fn rights_to_i64(rights: Rights) -> i64 {
    let mut value = 0i64;
    if rights.read {
        value |= 1;
    }
    if rights.watch {
        value |= 2;
    }
    if rights.command {
        value |= 4;
    }
    if rights.approve {
        value |= 8;
    }
    if rights.attach {
        value |= 16;
    }
    value
}

fn rights_from_i64(value: i64) -> Rights {
    Rights {
        read: value & 1 != 0,
        watch: value & 2 != 0,
        command: value & 4 != 0,
        approve: value & 8 != 0,
        attach: value & 16 != 0,
    }
}
