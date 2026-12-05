CREATE TABLE pending_pairing_approvals (
    claim_id TEXT PRIMARY KEY REFERENCES pairing_operations(claim_id) ON DELETE CASCADE,
    finish_hash BLOB NOT NULL,
    status INTEGER NOT NULL
);
CREATE INDEX owner_pairing_outcomes_grant_idx
    ON pairing_outcomes (host_id, device_id, grant_generation, grant_id)
    WHERE grant_id IS NOT NULL;

DROP VIEW grant_authority;
CREATE VIEW grant_authority AS
SELECT host_id,
    device_id,
    created_at,
    updated_at,
    revoked_at,
    replayed_at,
    grant_generation,
    revocation_generation,
    enrollment_generation,
    ((revoked_at IS NULL) AND ((enrollment_generation = 0) OR (EXISTS ( SELECT 1
           FROM external_enrollments e
          WHERE ((e.host_id = g.host_id) AND (e.generation = g.enrollment_generation) AND (e.state = 'enrollment_ready') AND (e.disabled_at IS NULL))))) AND (NOT (EXISTS ( SELECT 1
           FROM (external_device_revocations r
             JOIN external_enrollments e ON ((e.host_id = r.host_id)))
          WHERE ((r.host_id = g.host_id) AND (r.device_id = g.device_id) AND (r.generation = e.generation))))) AND (NOT (EXISTS ( SELECT 1
           FROM pairing_outcomes p
          WHERE ((p.host_id = g.host_id) AND (p.device_id = g.device_id) AND (p.grant_generation = g.grant_generation) AND (length(p.token_hash) = 33 OR p.grant_id IS NOT NULL) AND (NOT (p.host_confirmed AND p.host_confirmation_verified AND p.commit_binding_verified))))))) AS active
   FROM grants g;
