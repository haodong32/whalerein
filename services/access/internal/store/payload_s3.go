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
		SET upload_id = ?2, updated_at = ?3
		WHERE object_id = ?1 AND backend = 's3' AND state = 'reserved' AND upload_id = ''
		RETURNING `+payloadColumns, objectID, uploadID, now))
	if err != nil {
		return PayloadObject{}, err
	}
	return object, nil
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
		LIMIT ?1`, limit)
	if err != nil {
		return nil, err
	}
	return collectPayloads(rows)
}

// S3UnpreparedReservations lists reserved S3 rows whose provider upload id was
// never persisted and whose preparation window has elapsed. They have no
// multipart upload for Recover to query against the provider, so the caller
// fences them for cleanup directly. A row still inside its upload window is
// left alone.
func (s *Store) S3UnpreparedReservations(ctx context.Context, before time.Time, limit int) ([]PayloadObject, error) {
	if limit <= 0 {
		return nil, nil
	}
	rows, err := s.poolQuery(ctx, `SELECT `+payloadColumns+`
		FROM temporary_ciphertext_objects
		WHERE backend = 's3' AND state = 'reserved' AND upload_id = ''
		  AND updated_at <= ?1
		ORDER BY updated_at, object_id
		LIMIT ?2`, before.UTC(), limit)
	if err != nil {
		return nil, err
	}
	return collectPayloads(rows)
}

// S3LiveUploadIDs returns every provider upload id still owned by a reserved,
// unexpired row. The incomplete-upload sweep protects against a bounded
// reconciliation page: a fixed LIMIT can omit an older live upload and let the
// age sweep abort it even though its durable reservation still owns it.
func (s *Store) S3LiveUploadIDs(ctx context.Context, now time.Time) ([]string, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT upload_id FROM temporary_ciphertext_objects
		WHERE backend = 's3' AND upload_id <> '' AND state = 'reserved' AND expires_at > ?1
		ORDER BY updated_at, object_id`, now)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var uploads []string
	for rows.Next() {
		var uploadID string
		if err := rows.Scan(&uploadID); err != nil {
			return nil, err
		}
		uploads = append(uploads, uploadID)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return uploads, nil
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
			COUNT(*) FILTER (WHERE state = 'reserved'),
			COUNT(*) FILTER (WHERE state = 'ready'),
			COUNT(*) FILTER (WHERE state = 'expired'),
			COUNT(*) FILTER (WHERE state = 'deleted'),
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state IN ('reserved', 'ready', 'expired')), 0),
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state = 'reserved'), 0),
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state = 'ready'), 0),
			COALESCE(SUM(reserved_bytes) FILTER (WHERE state = 'expired'), 0),
			COALESCE(SUM(reader_count), 0),
			COUNT(*) FILTER (WHERE state = 'reserved' AND upload_id <> ''),
			COUNT(*) FILTER (WHERE state = 'expired'),
			COUNT(*) FILTER (WHERE state IN ('reserved', 'expired') AND upload_id <> ''),
			COALESCE((?1 - MIN(expires_at) FILTER (WHERE state = 'expired'))/1000, 0)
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
