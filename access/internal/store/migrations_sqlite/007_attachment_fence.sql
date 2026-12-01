-- Host-scoped attachment fence (N6). A Host fences one conversation scope when
-- it deletes or revokes a session; every attachment object reserved with that
-- scope records the generation it saw, so an older object can no longer be
-- fetched, verified or deleted. Additive columns keep historical rows readable.
ALTER TABLE temporary_ciphertext_objects ADD COLUMN attachment_scope TEXT NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects ADD COLUMN attachment_fence_generation INTEGER NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS attachment_fences (
    host_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    generation INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (host_id, scope)
);
