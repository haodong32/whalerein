package store

// Object download charging. The object meter bills the stored ciphertext length
// once per recipient Device inside the presign TTL. The store owns the
// idempotent (object_id, device_id) row so a duplicate plan cannot charge the
// same download twice; the relay folds only a newly inserted charge into the
// object window.

import (
	"context"
	"errors"
	"fmt"
	"time"
)

// ChargeObjectDownload records one object download charge for deviceID and
// reports whether this call inserted or replaced an expired row. A live row
// inside its TTL is left untouched and returns false, which is the idempotency
// guarantee the object meter depends on.
//
// now is the plan issuance time and expiresAt is now plus the presign TTL. An
// expired row may be replaced, so a later plan after the TTL charges again.
func (s *Store) ChargeObjectDownload(ctx context.Context, objectID, deviceID string, now, expiresAt time.Time) (bool, error) {
	if s == nil || s.db == nil {
		return false, ErrUnavailable
	}
	if objectID == "" || expiresAt.IsZero() {
		return false, errors.New("object download charge: object id and expiry are required")
	}
	if expiresAt.Before(now) {
		return false, errors.New("object download charge: expiry must not precede now")
	}
	tag, err := s.db.Exec(ctx, `
		INSERT INTO object_download_charges (object_id, device_id, expires_at)
		VALUES (?1, ?2, ?3)
		ON CONFLICT (object_id, device_id) DO UPDATE
		SET expires_at = excluded.expires_at
		WHERE object_download_charges.expires_at <= ?4`,
		objectID, deviceID, expiresAt.UTC().UnixMilli(), now.UTC().UnixMilli())
	if err != nil {
		return false, fmt.Errorf("charge object download: %w", err)
	}
	return tag.RowsAffected() > 0, nil
}

// ObjectDownloadChargePruneBatch bounds one expired-charge delete. The meter
// repeats a prune call while it returns a full batch, so a long pause cannot
// turn one hourly tick into an unbounded write lock.
const ObjectDownloadChargePruneBatch = 1000

// PruneObjectDownloadCharges deletes one bounded batch of charge rows whose
// expiry has passed and returns the number deleted. The cutoff is inclusive: a
// row expiring exactly at now is deleted. An expired row no longer suppresses
// a new plan (ChargeObjectDownload may replace it), so pruning only reclaims
// space; a second pass over the same cutoff is a no-op.
func (s *Store) PruneObjectDownloadCharges(ctx context.Context, now time.Time) (int64, error) {
	if s == nil || s.db == nil {
		return 0, ErrUnavailable
	}
	cmd, err := s.db.Exec(ctx, `
		DELETE FROM object_download_charges
		WHERE rowid IN (
			SELECT rowid FROM object_download_charges
			WHERE expires_at <= ?1
			ORDER BY expires_at
			LIMIT ?2)`,
		now.UTC().UnixMilli(), ObjectDownloadChargePruneBatch)
	if err != nil {
		return 0, fmt.Errorf("prune object download charges: %w", err)
	}
	return cmd.RowsAffected(), nil
}

// CountActiveWorkspaceObjects counts reserved objects whose Host/Device grant
// or live managed Device session resolves to workspaceID. It is the durable
// initialization for the relay's per-workspace in-flight cap: a reservation
// leaves the count at Finish (state ready), Cancel, or expiry, and an expired
// row is excluded even before the cleanup tick transitions it. The session
// branch mirrors the payload liveness predicate so migrated/session-only
// reservations consume their workspace slot.
func (s *Store) CountActiveWorkspaceObjects(ctx context.Context, workspaceID string, now time.Time) (int, error) {
	if s == nil || s.db == nil {
		return 0, ErrUnavailable
	}
	if workspaceID == "" {
		return 0, nil
	}
	var count int
	if err := s.db.QueryRow(ctx, `
		SELECT COUNT(*) FROM (
			SELECT o.object_id
			FROM temporary_ciphertext_objects o
			JOIN grant_authority g ON g.host_id = o.host_id AND g.device_id = o.device_id
			JOIN external_enrollments e ON e.host_id = g.host_id
			WHERE e.workspace_id = ?1 AND o.state = 'reserved' AND o.expires_at > ?2
			UNION
			SELECT o.object_id
			FROM temporary_ciphertext_objects o
			WHERE o.state = 'reserved' AND o.expires_at > ?2
			  AND `+payloadSessionFallbackSQL+`
			  AND EXISTS (SELECT 1 FROM external_enrollments ew
			              WHERE ew.host_id = o.host_id AND ew.workspace_id = ?1)
		) AS active_objects`,
		workspaceID, now.UTC()).Scan(&count); err != nil {
		return 0, fmt.Errorf("count workspace objects: %w", err)
	}
	return count, nil
}
