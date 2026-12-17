-- Foreign device revocations arrive as generation = 0 tombstones while the Host
-- is not enrolled on this node. The original grant_authority view compared only
-- exact generations, so a tombstone did not fence a re-enrolled Host's old or
-- later grant. Recreate the view so a generation-0 tombstone matches any current
-- enrollment generation, while a nonzero tombstone still fences only its own
-- generation. All other view semantics stay unchanged.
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
    ((g.revoked_at IS NULL) AND ((g.enrollment_generation = 0) OR (EXISTS ( SELECT 1
           FROM external_enrollments e
          WHERE ((e.host_id = g.host_id) AND (e.generation = g.enrollment_generation) AND (e.state = 'enrollment_ready') AND (e.disabled_at IS NULL))))) AND (NOT (EXISTS ( SELECT 1
           FROM (external_device_revocations r
             JOIN external_enrollments e ON ((e.host_id = r.host_id)))
          WHERE ((r.host_id = g.host_id) AND (r.device_id = g.device_id) AND ((r.generation = 0) OR (r.generation = e.generation)))))) AND (NOT (EXISTS ( SELECT 1
           FROM pairing_outcomes p
          WHERE ((p.host_id = g.host_id) AND (p.device_id = g.device_id) AND (p.grant_generation = g.grant_generation) AND (length(p.token_hash) = 33 OR p.grant_id IS NOT NULL) AND (NOT (p.host_confirmed AND p.host_confirmation_verified AND p.commit_binding_verified))))))) AS active
   FROM grants g;
