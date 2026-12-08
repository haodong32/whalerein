-- Applied entries for ephemeral resources (session permits) expire with the
-- resource; persistent resources keep expires_at = 0 and are never pruned.
ALTER TABLE node_sync_applied ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0;
