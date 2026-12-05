-- Bound attachment fence maintenance. Retention cleanup scans by updated_at,
-- and the per-Host cap keeps one Host's rows ordered by updated_at. The fence
-- table itself is unchanged; these indexes only keep both bounded statements
-- from scanning the whole table.
CREATE INDEX IF NOT EXISTS attachment_fences_updated_at_idx
    ON attachment_fences (updated_at);
CREATE INDEX IF NOT EXISTS attachment_fences_host_updated_idx
    ON attachment_fences (host_id, updated_at);