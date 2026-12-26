-- Records whether this node has ever completed a revocation sync. A cursor of
-- 0 is ambiguous: it is both the initial state of a brand-new database and the
-- proven-current state of a node that synced an empty log before it held any
-- grants or sessions. The latch separates them so a previously synced node
-- cannot bootstrap past revocations Central purged while it was offline.
ALTER TABLE revocation_cursor
  ADD COLUMN ever_synced INTEGER NOT NULL DEFAULT 0 CHECK (ever_synced IN (0, 1));

-- Existing nodes that ever proved a cursor current (including at cursor 0) or
-- advanced it are already past their first sync.
UPDATE revocation_cursor
  SET ever_synced = 1
  WHERE seq > 0 OR synced_at_unix_ms > 0;
