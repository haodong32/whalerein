-- Durable node sync channel state. Commands live in the inbox until their
-- durable apply is acknowledged; events and requests live in the outbox until
-- Cloud returns an event result or response. The applied map feeds digests and
-- snapshot repair.
CREATE TABLE IF NOT EXISTS node_sync_inbox (
    item_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    payload BLOB NOT NULL,
    state TEXT NOT NULL,
    ack_pending INTEGER NOT NULL DEFAULT 1,
    receipt BLOB,
    error TEXT NOT NULL DEFAULT '',
    received_at INTEGER NOT NULL,
    applied_at INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS node_sync_inbox_ack
    ON node_sync_inbox (ack_pending, received_at);

CREATE TABLE IF NOT EXISTS node_sync_outbox (
    event_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    payload BLOB NOT NULL,
    state TEXT NOT NULL,
    request INTEGER NOT NULL DEFAULT 0,
    deadline_at INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    last_attempt_at INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS node_sync_outbox_pending
    ON node_sync_outbox (state, created_at);

CREATE TABLE IF NOT EXISTS node_sync_applied (
    kind TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (kind, resource_id)
);

CREATE TABLE IF NOT EXISTS node_sync_cursor (
    kind TEXT PRIMARY KEY,
    digest TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);