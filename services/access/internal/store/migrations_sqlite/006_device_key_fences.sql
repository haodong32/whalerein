-- Monotonic minimum device key generation fence per (workspace_id, host_id, device_id).
-- Written atomically when client-key rotation clears a Host-scoped device
-- revocation tombstone, so stale pre-rotation pairing authorizations and
-- in-flight FINISH commits for older key generations are rejected without
-- affecting other workspaces.
CREATE TABLE IF NOT EXISTS external_device_key_fences (
    workspace_id       TEXT NOT NULL,
    host_id            TEXT NOT NULL,
    device_id          TEXT NOT NULL,
    min_key_generation INTEGER NOT NULL CHECK (min_key_generation > 0),
    updated_at         INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, host_id, device_id)
);
