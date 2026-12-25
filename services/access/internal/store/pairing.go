package store

import (
	"context"
	"fmt"
	"time"
)

// CreatePairingToken stores only the SHA-256 hash of a one-time invitation.
func (s *Store) CreatePairingToken(ctx context.Context, tokenHash []byte, hostID string, expiresAt time.Time, at time.Time) error {
	_, err := s.db.Exec(ctx, `
		INSERT INTO pairing_tokens (token_hash, host_id, expires_at, created_at, updated_at)
		VALUES (?1, ?2, ?3, ?4, ?4)`,
		tokenHash, hostID, expiresAt, at)
	if err != nil {
		if isUniqueViolation(err) {
			return fmt.Errorf("create pairing token: %w", ErrConflict)
		}
		return fmt.Errorf("create pairing token: %w", err)
	}
	return nil
}

// UpsertPairingToken records the current authorization window for a Cloud
// pairing scope. A retry that presents a refreshed authorization for the same
// scope extends the stored window; the pairing operation's own deadline still
// bounds how far that window can be used. Standalone invitations keep using
// CreatePairingToken so a retry can never extend their expiry.
func (s *Store) UpsertPairingToken(ctx context.Context, tokenHash []byte, hostID string, expiresAt, at time.Time) error {
	_, err := s.db.Exec(ctx, `
		INSERT INTO pairing_tokens (token_hash, host_id, expires_at, created_at, updated_at)
		VALUES (?1, ?2, ?3, ?4, ?4)
		ON CONFLICT(token_hash) DO UPDATE SET
			expires_at = MAX(pairing_tokens.expires_at, excluded.expires_at),
			updated_at = excluded.updated_at
		WHERE pairing_tokens.host_id = excluded.host_id`,
		tokenHash, hostID, expiresAt, at)
	if err != nil {
		return fmt.Errorf("upsert pairing token: %w", err)
	}
	return nil
}

// PairingTokenByHash reads a token row by its hash.
func (s *Store) PairingTokenByHash(ctx context.Context, tokenHash []byte) (PairingToken, error) {
	var token PairingToken
	err := s.db.QueryRow(ctx, `
		SELECT token_hash, host_id, expires_at, used_at, failure_count,
		       last_failure_at, created_at, updated_at
		FROM pairing_tokens WHERE token_hash = ?1`, tokenHash).Scan(
		&token.TokenHash,
		&token.HostID,
		&token.ExpiresAt,
		&token.UsedAt,
		&token.FailureCount,
		&token.LastFailureAt,
		&token.CreatedAt,
		&token.UpdatedAt,
	)
	if err != nil {
		return PairingToken{}, wrapRequestScan(err)
	}
	return token, nil
}

// IncrementPairingFailure consumes one failure from the token budget.
func (s *Store) IncrementPairingFailure(ctx context.Context, tokenHash []byte, at time.Time) (int, error) {
	var count int
	err := s.db.QueryRow(ctx, `
		UPDATE pairing_tokens
		SET failure_count = failure_count + 1, last_failure_at = ?2, updated_at = ?2
		WHERE token_hash = ?1
		RETURNING failure_count`, tokenHash, at).Scan(&count)
	if err != nil {
		return 0, wrapRequestScan(err)
	}
	return count, nil
}

// MarkPairingTokenUsed sets used_at exactly once. It returns false when the
// token was already used; used_at is retained.
func (s *Store) MarkPairingTokenUsed(ctx context.Context, tokenHash []byte, at time.Time) (bool, error) {
	cmd, err := s.db.Exec(ctx, `
		UPDATE pairing_tokens SET used_at = ?2, updated_at = ?2
		WHERE token_hash = ?1 AND used_at IS NULL`, tokenHash, at)
	if err != nil {
		return false, fmt.Errorf("mark pairing token used: %w", err)
	}
	return cmd.RowsAffected() == 1, nil
}

// DeleteExpiredPairingTokens removes invitations that expired before the
// retention cutoff. Used rows are retained until the same cutoff so a second
// use of a recently used token is still rejected with its used_at information.
//
// The same pairing retention pass removes completed COMMIT evidence rows. A
// row is removed once its outcome durably recorded both proof flags, or once
// its Host acknowledgement can no longer prove a confirmation: there is no
// timely succeeded acknowledgement, the committed grant is revoked or belongs
// to a superseded enrollment generation, or the pairing's App session can no
// longer satisfy activation. Evidence with a timely acknowledgement whose grant
// is still active and whose App session can still confirm stays for
// PairingOutcome recovery so a pairing committed before a crash or lost
// response can still be confirmed. Row metadata that recovery needs lives in
// pairing_outcomes, which is retained independently of this cleanup.
func (s *Store) DeleteExpiredPairingTokens(ctx context.Context, before time.Time) (int64, error) {
	if err := s.reconcilePairingOutcomes(ctx, before, true); err != nil {
		return 0, fmt.Errorf("reconcile pairing outcomes: %w", err)
	}
	operations, err := s.db.Exec(ctx, `DELETE FROM pairing_operations WHERE claim_id IN (
		SELECT claim_id FROM pairing_operations WHERE expires_at <= ?1 ORDER BY expires_at LIMIT ?2)`, before, CleanupBatchSize)
	if err != nil {
		return 0, err
	}
	cmd, err := s.db.Exec(ctx, `DELETE FROM pairing_tokens WHERE token_hash IN (
		SELECT token_hash FROM pairing_tokens WHERE expires_at <= ?1 ORDER BY expires_at LIMIT ?2)`, before, CleanupBatchSize)
	if err != nil {
		return 0, fmt.Errorf("delete expired pairing tokens: %w", err)
	}
	// A timely acknowledgement can only recover a confirmation while its exact
	// committed grant is still active. Once that grant is revoked or belongs to
	// a superseded enrollment generation, the acknowledgement can never prove a
	// confirmation, so retention drains it like an unconfirmed row instead of
	// keeping the outbox forever.
	//
	// The same holds for a session-bound pairing once its App session can no
	// longer satisfy the activation trigger (revoked, expired, missing or a
	// different authority revision): the refused confirmation can never be
	// recorded, so the evidence is drained rather than retried forever. A live
	// matching session keeps its evidence so recovery can still confirm it.
	evidence, err := s.db.Exec(ctx, `DELETE FROM pairing_evidence WHERE operation_id IN (
		SELECT e.operation_id FROM pairing_evidence e
		LEFT JOIN pairing_outcomes o ON o.commit_request_id = e.request_id
		WHERE e.expires_at <= ?1
		  AND (
			(o.commit_binding_verified = true AND o.host_confirmation_verified = true)
			OR NOT (e.status = 'succeeded' AND length(e.result) > 0 AND e.updated_at < e.expires_at)
			OR NOT EXISTS (
				SELECT 1 FROM grants g JOIN device_credentials c ON c.device_id = g.device_id
				WHERE g.host_id = o.host_id AND g.device_id = o.device_id AND g.revoked_at IS NULL
				  AND g.grant_generation = o.grant_generation AND c.auth_hash = o.auth_hash
				  AND (g.enrollment_generation = 0 OR EXISTS (
				      SELECT 1 FROM external_enrollments en
				      WHERE en.host_id = g.host_id AND en.generation = g.enrollment_generation
				        AND en.state = 'enrollment_ready' AND en.disabled_at IS NULL)))
			OR EXISTS (
				SELECT 1 FROM pairing_device_sessions ps
				WHERE ps.claim_id = o.claim_id
				  AND NOT EXISTS (
				      SELECT 1 FROM device_sessions ds
				      WHERE ds.session_id = ps.session_id AND NOT ds.revoked
				        AND ds.expires_at > (unixepoch()*1000)
				        AND ds.authority_revision = ps.authority_revision))
		  )
		ORDER BY e.expires_at, e.operation_id
		LIMIT ?2)`, before, CleanupBatchSize)
	if err != nil {
		return 0, fmt.Errorf("delete expired pairing evidence: %w", err)
	}
	// Report all bounded deletes. Dropping the operations count would let a
	// full operations batch (2000 rows, more pending) look like a short pass
	// whenever the token or evidence batch was small, so the cleanup drain
	// would stop with a backlog left behind.
	return operations.RowsAffected() + cmd.RowsAffected() + evidence.RowsAffected(), nil
}
