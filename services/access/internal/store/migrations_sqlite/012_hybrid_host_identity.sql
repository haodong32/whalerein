ALTER TABLE hosts ADD COLUMN hybrid_authorization_public_key BLOB
    CHECK (hybrid_authorization_public_key IS NULL OR length(hybrid_authorization_public_key) = 1984);
