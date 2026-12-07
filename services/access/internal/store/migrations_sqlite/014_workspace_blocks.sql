-- Durable quota block list received from the account service. One row per
-- (workspace, meter); a lift keeps the row with blocked=0 so its revision can
-- fence a delayed clear. Expired rows are dropped by the enforcement worker.
CREATE TABLE IF NOT EXISTS workspace_blocks (
    workspace_id TEXT NOT NULL,
    meter TEXT NOT NULL,
    blocked INTEGER NOT NULL DEFAULT 0,
    reason TEXT NOT NULL DEFAULT '',
    until_ms INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, meter)
);

CREATE INDEX IF NOT EXISTS workspace_blocks_active
    ON workspace_blocks (meter, blocked, until_ms);

