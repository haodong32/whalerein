-- Object download charge idempotency. Cloud charges object bytes per
-- (object, recipient device) at most once per presign TTL; a repeated plan
-- inside the TTL must not add the same bytes twice. Rows are node-local and
-- small, and an expired row may be replaced by a later plan.
CREATE TABLE IF NOT EXISTS object_download_charges (
    object_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (object_id, device_id)
);

CREATE INDEX IF NOT EXISTS object_download_charges_expiry
    ON object_download_charges (expires_at);
