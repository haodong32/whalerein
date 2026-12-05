ALTER TABLE hosts ADD COLUMN hybrid_authorization_public_key bytea
    CHECK (hybrid_authorization_public_key IS NULL OR octet_length(hybrid_authorization_public_key) = 1984);
