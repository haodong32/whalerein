-- Standalone Host revocation sets hosts.disabled_at without mutating grants.
-- The previous grant_authority view treated every non-revoked generation-0
-- grant as active unconditionally, leaving Devices paired to a revoked
-- Standalone Host admitted in memory and over HTTP/WS. Require generation-0
-- grants to have no disabled Host row while keeping External (generation > 0)
-- and tombstone semantics unchanged.
DROP VIEW IF EXISTS grant_authority;
CREATE VIEW grant_authority AS
SELECT g.host_id,
    g.device_id,
    g.created_at,
    g.updated_at,
    g.revoked_at,
    g.replayed_at,
    g.grant_generation,
    g.revocation_generation,
    g.enrollment_generation,
    ((g.revoked_at IS NULL) AND (((g.enrollment_generation = 0) AND (NOT (EXISTS ( SELECT 1
           FROM hosts h
          WHERE ((h.host_id = g.host_id) AND (h.disabled_at IS NOT NULL)))))) OR (EXISTS ( SELECT 1
           FROM external_enrollments e
          WHERE ((e.host_id = g.host_id) AND (e.generation = g.enrollment_generation) AND (e.state = 'enrollment_ready') AND (e.disabled_at IS NULL))))) AND (NOT (EXISTS ( SELECT 1
           FROM (external_device_revocations r
             JOIN external_enrollments e ON ((e.host_id = r.host_id)))
          WHERE ((r.host_id = g.host_id) AND (r.device_id = g.device_id) AND ((r.generation = 0) OR (r.generation = e.generation)))))) AND (NOT (EXISTS ( SELECT 1
           FROM pairing_outcomes p
          WHERE ((p.host_id = g.host_id) AND (p.device_id = g.device_id) AND (p.grant_generation = g.grant_generation) AND (length(p.token_hash) = 33 OR p.grant_id IS NOT NULL) AND (NOT (p.host_confirmed AND p.host_confirmation_verified AND p.commit_binding_verified))))))) AS active
   FROM grants g;
