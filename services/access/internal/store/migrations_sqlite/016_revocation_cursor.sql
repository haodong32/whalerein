-- The revocation cursor is Access's only Central-facing control state. A node
-- persists the highest sequence it applied and when it last proved freshness.
-- A node that cannot refresh it within the agreed window refuses new managed
-- connections instead of admitting a possibly revoked session.
CREATE TABLE IF NOT EXISTS revocation_cursor (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    seq               INTEGER NOT NULL DEFAULT 0 CHECK (seq >= 0),
    synced_at_unix_ms INTEGER NOT NULL DEFAULT 0 CHECK (synced_at_unix_ms >= 0)
);

INSERT OR IGNORE INTO revocation_cursor (id, seq, synced_at_unix_ms) VALUES (1, 0, 0);

CREATE INDEX IF NOT EXISTS device_sessions_revoked
    ON device_sessions (revoked)
    WHERE revoked = 1;
