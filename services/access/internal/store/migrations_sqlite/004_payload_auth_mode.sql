-- Payload reservations classified their authority mode implicitly: the
-- session-only fallback was recognized by the hardcoded grant tuple
-- (grant_generation = 1, revocation_generation = 0,
-- device_revocation_generation = 0) plus the absence of a local grant row, and
-- a legacy reservation was recognized by enrollment_generation IS NULL. Both
-- are implicit magic: they silently change meaning when a generation or the
-- admission shape changes, and they hide the distinction from the schema.
--
-- Record the admission mode explicitly instead. `auth_mode` names the authority
-- shape observed at reservation time: 'session' is exactly the former
-- session-only fallback shape and 'grant' covers every other admission,
-- including rows without a grant stamp (the stale sweep rejects those). The
-- session predicate still rechecks the local grant row and the live Device
-- session at read time, so a later grant commit can never inherit session-only
-- authority.
--
-- `enrollment_generation_legacy` replaces the NULL sentinel for reservations
-- created before the admission grant's enrollment generation was recorded. The
-- generation column itself is left untouched so its historical value stays
-- visible; predicates read the explicit marker instead of testing for NULL.
--
-- The backfill applies the exact predicates this migration replaces. The
-- migration ledger records it, so an existing node applies it exactly once.
ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN auth_mode TEXT NOT NULL DEFAULT 'grant'
    CHECK (auth_mode IN ('grant', 'session'));

ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN enrollment_generation_legacy INTEGER NOT NULL DEFAULT 0
    CHECK (enrollment_generation_legacy IN (0, 1));

-- Session rows are the old fallback shape: the magic grant tuple with no local
-- grant row. A tuple row that already has a local grant row was authorized by
-- that grant, not by the session fallback.
UPDATE temporary_ciphertext_objects
SET auth_mode = 'session'
WHERE grant_generation = 1
  AND revocation_generation = 0
  AND device_revocation_generation = 0
  AND NOT EXISTS (
      SELECT 1 FROM grants sg
      WHERE sg.host_id = temporary_ciphertext_objects.host_id
        AND sg.device_id = temporary_ciphertext_objects.device_id);

-- Reservations admitted before the grant stamp recorded an enrollment
-- generation are the legacy rows the predicates used to match through NULL.
UPDATE temporary_ciphertext_objects
SET enrollment_generation_legacy = 1
WHERE enrollment_generation IS NULL;
