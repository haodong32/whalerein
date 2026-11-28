-- Deployment-fixed object transport (epoch 6). Additive columns keep existing
-- local objects valid; historical rows are access-http objects.
ALTER TABLE temporary_ciphertext_objects ADD COLUMN backend TEXT NOT NULL DEFAULT 'access-http';
ALTER TABLE temporary_ciphertext_objects ADD COLUMN upload_id TEXT NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects ADD COLUMN upload_key TEXT NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects ADD COLUMN destination TEXT NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects ADD COLUMN part_manifest BLOB;
