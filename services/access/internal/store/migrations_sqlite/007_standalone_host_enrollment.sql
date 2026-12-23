-- Standalone self-hosted Host enrollment.
--
-- A Standalone operator mints a single-use (or bounded-use) enrollment token
-- and hands the resulting `whalerein://enroll` URI to a Desktop Hub. Only the
-- SHA-256 of the token is stored, so a database copy cannot mint or redeem an
-- enrollment. `hosts.disabled_at` is the fail-closed Host whitelist: a
-- Standalone Host may connect only while the row exists and this column is
-- NULL. `hosts.relay_credential_hash` pins the one-time-visible per-Host
-- WebSocket credential returned by the enroll endpoint; the plaintext value is
-- never stored or logged.
--
-- External (Cloud) enrollments live in external_enrollments and are unaffected:
-- their disabled_at column is a different lifecycle marker and both new hosts
-- columns stay NULL for managed rows.

CREATE TABLE IF NOT EXISTS standalone_host_enrollment_tokens (
    token_id        TEXT PRIMARY KEY,
    token_hash      BLOB NOT NULL UNIQUE, -- 32-byte SHA-256
    uses_remaining  INTEGER NOT NULL CHECK (uses_remaining >= 0),
    max_uses        INTEGER NOT NULL CHECK (max_uses >= 1),
    expires_at      INTEGER NOT NULL,     -- unix ms
    created_at      INTEGER NOT NULL,
    last_used_at    INTEGER
);

CREATE INDEX IF NOT EXISTS idx_standalone_enroll_expires
    ON standalone_host_enrollment_tokens (expires_at);

ALTER TABLE hosts ADD COLUMN disabled_at INTEGER; -- NULL = active, non-NULL = revoked/disabled

ALTER TABLE hosts ADD COLUMN relay_credential_hash BLOB; -- SHA-256 of the Standalone Host WS credential
