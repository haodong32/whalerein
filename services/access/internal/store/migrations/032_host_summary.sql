ALTER TABLE hosts ADD COLUMN summary_authority_id text NOT NULL DEFAULT '';
ALTER TABLE hosts ADD COLUMN summary_display_name text NOT NULL DEFAULT '';
ALTER TABLE hosts ADD COLUMN summary_generation bigint NOT NULL DEFAULT 0;
ALTER TABLE hosts ADD COLUMN summary_at_unix_ms bigint NOT NULL DEFAULT 0;
ALTER TABLE hosts ADD COLUMN summary_received_at_unix_ms bigint NOT NULL DEFAULT 0;
ALTER TABLE hosts ADD COLUMN agent_count bigint NOT NULL DEFAULT 0;
ALTER TABLE hosts ADD COLUMN connected_clients bigint NOT NULL DEFAULT 0;
