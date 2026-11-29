package store

import (
	"context"
	"errors"
	"time"
)

// This file holds the additive SQL helpers the S3 multipart transport needs.
// The existing payload statements are scoped by owner because a PostgreSQL
// deployment could share metadata between nodes. An S3 deployment is
// node-local SQLite, and the S3 service does not know its owner id at startup,
// so these helpers filter on the durable `backend` column instead. They never
// relax a state check: an object still becomes `deleted` only through
// MarkPayloadDeleted after the provider confirmed the bytes are gone.

// SetPayloadUploadID records the provider multipart id after
// CreateMultipartUpload succeeded. It only succeeds for a reserved S3 row that
// does not have an upload id yet, so a retry cannot overwrite the identity that
// reconciliation and cleanup rely on.
func (s *Store) SetPayloadUploadID(ctx context.Context, objectID, uploadID string, now time.Time) (PayloadObject, error) {
	if objectID == "" || uploadID == "" {
		return PayloadObject{}, errors.New("payload upload id: object and upload id are required")
	}
	object, err := scanPayload(s.poolQueryRow(ctx, `
		UPDATE temporary_ciphertext_objects
		SET upload_id = $2, updated_at = $3
		WHERE object_id = $1 AND backend = 's3' AND state = 'reserved' AND upload_id = ''
		RETURNING `+payloadColumns, objectID, uploadID, now))
	if err != nil {
		return PayloadObject{}, err
	}
	return object, nil
}

// S3ExpirePayloads closes one bounded batch of elapsed S3 objects. It mirrors
// ExpirePayloads without the owner filter; cleanup still needs a separate pass
// before any charge is released.
func (s *Store) S3ExpirePayloads(ctx context.Context, now time.Time, limit int) ([]PayloadObject, error) {
	if limit <= 0 {
		return nil, nil
	}
	rows, err := s.poolQuery(ctx, `
		UPDATE temporary_ciphertext_objects
		SET state = 'expired', next_attempt_at = $1, updated_at = $1
		WHERE object_id IN (
			SELECT object_id FROM temporary_ciphertext_objects
			WHERE backend = 's3' AND state IN ('reserved', 'ready') AND expires_at <= $1
			ORDER BY expires_at
			LIMIT $2
		)
		RETURNING `+payloadColumns, now, limit)
	if err != nil {
		return nil, err
	}
	return collectPayloads(rows)
}

// S3ClaimPayloadCleanup leases one bounded batch of expired S3 objects with no
// active reader. Advancing next_attempt_at bounds a crashed cleanup worker
// without releasing the charge.
func (s *Store) S3ClaimPayloadCleanup(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]PayloadObject, error) {
	if limit <= 0 {
		return nil, nil
	}
	if lease <= 0 {
		lease = time.Minute
	}
	rows, err := s.poolQuery(ctx, `
		UPDATE temporary_ciphertext_objects
		SET next_attempt_at = $3, updated_at = $1
		WHERE object_id IN (
			SELECT object_id FROM temporary_ciphertext_objects
			WHERE backend = 's3' AND state = 'expired' AND reader_count = 0
				AND (next_attempt_at IS NULL OR next_attempt_at <= $1)
			ORDER BY next_attempt_at, object_id
			LIMIT $2
		)
		RETURNING `+payloadColumns, now, limit, now.Add(lease))
	if err != nil {
		return nil, err
	}
	return collectPayloads(rows)
}

// S3StaleReservedPayloads lists reservations that never finished inside the
// upload window. Restart reconciliation decides whether a committed object can
// be published or the attempt must be abandoned.
func (s *Store) S3StaleReservedPayloads(ctx context.Context, before time.Time, limit int) ([]PayloadObject, error) {
	if limit <= 0 {
		return nil, nil
	}
	rows, err := s.poolQuery(ctx, `SELECT `+payloadColumns+`
		FROM temporary_ciphertext_objects
		WHERE backend = 's3' AND state = 'reserved' AND updated_at <= $1
		ORDER BY updated_at
		LIMIT $2`, before, limit)
	if err != nil {
		return nil, err
	}
	return collectPayloads(rows)
}

// S3PendingUploads lists live or pending-cleanup S3 rows that have a provider
// upload id. These are the only rows restart reconciliation can query against
// the provider.
func (s *Store) S3PendingUploads(ctx context.Context, limit int) ([]PayloadObject, error) {
	if limit <= 0 {
		return nil, nil
	}
	rows, err := s.poolQuery(ctx, `SELECT `+payloadColumns+`
		FROM temporary_ciphertext_objects
		WHERE backend = 's3' AND upload_id <> '' AND state IN ('reserved', 'expired')
		ORDER BY updated_at, object_id
		LIMIT $1`, limit)
	if err != nil {
		return nil, err
	}
	return collectPayloads(rows)
}

// S3DeletePayloadTombstones removes bounded deleted S3 metadata.
func (s *Store) S3DeletePayloadTombstones(ctx context.Context, before time.Time, limit int) (int64, error) {
	if limit <= 0 {
		return 0, nil
	}
	tag, err := s.poolExec(ctx, `
		DELETE FROM temporary_ciphertext_objects
		WHERE object_id IN (
			SELECT object_id FROM temporary_ciphertext_objects
			WHERE backend = 's3' AND state = 'deleted' AND updated_at <= $1
			ORDER BY updated_at
			LIMIT $2
		)`, before, limit)
	if err != nil {
		return 0, err
	}
	return tag.RowsAffected(), nil
}

// PayloadS3Stats is one aggregate snapshot for S3-backed rows. It mirrors
// PayloadStats and adds the two counters cleanup and recovery need: uploads
// with a provider id and expired rows waiting for a confirmed deletion.
type PayloadS3Stats struct {
	ReservedObjects       int
	ReadyObjects          int
	ExpiredObjects        int
	DeletedObjects        int
	ChargedBytes          int64
	ReservedBytes         int64
	ReadyBytes            int64
	ExpiredBytes          int64
	ReaderLeases          int
	ActiveUploads         int
	PendingCleanup        int
	ReconciliationPending int
	OldestExpiredBacklog  int64
}

// S3PayloadStats aggregates every S3 row. The S3 service is node-local, so a
// snapshot without an owner filter is complete rather than cross-node.
func (s *Store) S3PayloadStats(ctx context.Context, now time.Time) (PayloadS3Stats, error) {
	var stats PayloadS3Stats
	err := s.poolQueryRow(ctx, `
		SELECT
			COUNT(*) FILTER (WHERE state = 'reserved')::int,
			COUNT(*) FILTER (WHERE state = 'ready')::int,
			COUNT(*) FILTER (WHERE state = 'expired')::int,
			COUNT(*) FILTER (WHERE state = 'deleted')::int,
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state IN ('reserved', 'ready', 'expired')), 0)::bigint,
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state = 'reserved'), 0)::bigint,
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state = 'ready'), 0)::bigint,
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state = 'expired'), 0)::bigint,
			COALESCE(SUM(reader_count), 0)::bigint,
			COUNT(*) FILTER (WHERE state = 'reserved' AND upload_id <> '')::int,
			COUNT(*) FILTER (WHERE state = 'expired')::int,
			COUNT(*) FILTER (WHERE state IN ('reserved', 'expired') AND upload_id <> '')::int,
			COALESCE(EXTRACT(EPOCH FROM ($1::timestamptz - MIN(expires_at) FILTER (WHERE state = 'expired'))), 0)::bigint
		FROM temporary_ciphertext_objects
		WHERE backend = 's3'`, now).Scan(
		&stats.ReservedObjects, &stats.ReadyObjects, &stats.ExpiredObjects,
		&stats.DeletedObjects, &stats.ChargedBytes, &stats.ReservedBytes,
		&stats.ReadyBytes, &stats.ExpiredBytes, &stats.ReaderLeases,
		&stats.ActiveUploads, &stats.PendingCleanup,
		&stats.ReconciliationPending, &stats.OldestExpiredBacklog)
	if err != nil {
		return PayloadS3Stats{}, err
	}
	return stats, nil
}
