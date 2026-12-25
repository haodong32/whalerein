-- Indexes supporting bounded pairing_evidence cleanup and outcome
-- reconciliation without full-table scans under SQLite's write lock.
CREATE INDEX IF NOT EXISTS pairing_evidence_expires
  ON pairing_evidence (expires_at, operation_id);

CREATE INDEX IF NOT EXISTS pairing_outcomes_commit_request
  ON pairing_outcomes (commit_request_id);
