CREATE INDEX owner_pairing_outcomes_auth_idx
    ON pairing_outcomes (device_id, auth_hash)
    WHERE grant_id IS NOT NULL;
