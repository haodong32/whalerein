-- A host_removed entry for a Host served by another Access node must fence a
-- delayed target migration bootstrap on this node. Persist the removal target
-- so a later target-scoped recovery authorization cannot recreate an enrollment
-- that Cloud already removed; a genuinely newer re-add (higher revision and a
-- different original enrollment operation) remains allowed.
CREATE TABLE IF NOT EXISTS external_foreign_host_removals (
    removal_operation_id text NOT NULL,
    host_id text NOT NULL,
    workspace_id text NOT NULL DEFAULT '',
    enrollment_operation_id text NOT NULL DEFAULT '',
    enrollment_revision text NOT NULL DEFAULT '',
    removed_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()*1000) NOT NULL,
    PRIMARY KEY (removal_operation_id)
);

CREATE INDEX IF NOT EXISTS external_foreign_host_removals_host
    ON external_foreign_host_removals (host_id, removed_at DESC);
