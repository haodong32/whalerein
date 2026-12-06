-- Older SQLite schemas used PostgreSQL's empty-bytea spelling as a text
-- default. Recover still-live COMMITs that the forwarder rejected while
-- trying to decode that sentinel as a ciphertext reference.
UPDATE requests
SET status = 'received',
    error_code = 0,
    forward_state = 'pending',
    forward_after = unixepoch() * 1000,
    notice_pending = false,
    notice_next_attempt = NULL
WHERE kind = 5
  AND typeof(body_reference) = 'text' AND body_reference = char(92, 120)
  AND status = 'rejected' AND error_code = 18 AND error_message = ''
  AND expires_at > unixepoch() * 1000 AND length(request_body) > 0
  AND EXISTS (
      SELECT 1 FROM pairing_outcomes o
      JOIN grants g ON g.host_id = o.host_id AND g.device_id = o.device_id
                   AND g.grant_generation = o.grant_generation
      WHERE o.commit_request_id = requests.request_id
        AND o.host_id = requests.host_id AND o.device_id = requests.device_id
        AND o.commit_binding_verified AND NOT o.host_confirmed AND g.revoked_at IS NULL
  );

UPDATE requests
SET payload_digest = CASE WHEN typeof(payload_digest) = 'text' AND payload_digest = char(92, 120) THEN X'' ELSE payload_digest END,
    result_body = CASE WHEN typeof(result_body) = 'text' AND result_body = char(92, 120) THEN X'' ELSE result_body END,
    body_reference = CASE WHEN typeof(body_reference) = 'text' AND body_reference = char(92, 120) THEN X'' ELSE body_reference END,
    result_reference = CASE WHEN typeof(result_reference) = 'text' AND result_reference = char(92, 120) THEN X'' ELSE result_reference END
WHERE kind = 5
  AND (typeof(payload_digest) = 'text' OR typeof(result_body) = 'text'
       OR typeof(body_reference) = 'text' OR typeof(result_reference) = 'text');
