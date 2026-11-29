-- Deployment-fixed object transport (epoch 6). Every temporary ciphertext row
-- records the backend that owns its bytes, and S3 rows keep the exact
-- multipart attempt so a restart reconciles the same object identity. The
-- columns are additive; historical rows are local access-http objects.
ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN IF NOT EXISTS backend text NOT NULL DEFAULT 'access-http';
ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN IF NOT EXISTS upload_id text NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN IF NOT EXISTS upload_key text NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN IF NOT EXISTS destination text NOT NULL DEFAULT '';
ALTER TABLE temporary_ciphertext_objects
    ADD COLUMN IF NOT EXISTS part_manifest bytea;

-- One-shot migration: the constraint cannot already exist on a database that
-- has not applied this file. Avoiding a DO block keeps the migration free of
-- procedural-language dependencies.
ALTER TABLE temporary_ciphertext_objects
    ADD CONSTRAINT temporary_ciphertext_objects_backend_check
    CHECK (backend IN ('access-http', 's3'));

-- Epoch 6 admits its own references while epoch-4 and epoch-5 rows remain
-- readable for command recovery under the hard cut. Admission rejects retired
-- epochs before this table, so the constraint only guards stored rows.
ALTER TABLE requests DROP CONSTRAINT IF EXISTS requests_relay_version_check;
ALTER TABLE requests ADD CONSTRAINT requests_relay_version_check
    CHECK (relay_version IN (0, 4, 5, 6));
