package store

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/whalerein/whalerein/services/access/internal/config"
)

// Attachment fence bounds. Fences are small per-(host, scope) rows, but a
// compromised or buggy Host can call the fence route with unlimited scopes.
// Retention and a per-Host cap keep the table bounded without weakening the
// fence for a live object.
//
// Invariant: DefaultAttachmentFenceRetention must stay longer than the maximum
// object retention. Objects expire after storage.retention (24h by default), so
// a fence older than the configured retention can no longer protect a live
// object. The configuration validates fence_retention > retention.
const (
	// DefaultAttachmentFenceRetention is the fallback age at which an unused
	// fence row is pruned.
	DefaultAttachmentFenceRetention = config.DefaultFenceRetention
	// DefaultAttachmentFenceMaxPerHost bounds how many scopes one Host may
	// keep fenced. The oldest rows by updated_at are evicted first.
	DefaultAttachmentFenceMaxPerHost = 4096
)

// AttachmentFenceGeneration returns the current fence generation for one Host
// conversation scope. A scope that has never been fenced is generation zero, so
// an object reserved before any fence stays readable until the Host fences.
func (s *Store) AttachmentFenceGeneration(ctx context.Context, hostID, scope string) (int64, error) {
	if hostID == "" || scope == "" {
		return 0, errors.New("attachment fence: host id and scope are required")
	}
	var generation int64
	err := s.poolQueryRow(ctx,
		`SELECT generation FROM attachment_fences WHERE host_id = ?1 AND scope = ?2`,
		hostID, scope).Scan(&generation)
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return 0, nil
		}
		return 0, fmt.Errorf("read attachment fence: %w", err)
	}
	if generation < 0 {
		return 0, errors.New("attachment fence: stored generation is negative")
	}
	return generation, nil
}

// BumpAttachmentFence advances one Host conversation scope by exactly one and
// returns the new generation. The upsert is atomic, so concurrent Host fences
// still yield a strictly increasing counter.
//
// Every bump also applies the per-Host cap. A Host that keeps fencing new
// scopes therefore evicts its own oldest rows instead of growing the table
// without bound. maxPerHost <= 0 selects DefaultAttachmentFenceMaxPerHost.
func (s *Store) BumpAttachmentFence(ctx context.Context, hostID, scope string, at time.Time, maxPerHost int) (int64, error) {
	if hostID == "" || scope == "" {
		return 0, errors.New("attachment fence: host id and scope are required")
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	var generation int64
	err := s.poolQueryRow(ctx, `
		INSERT INTO attachment_fences (host_id, scope, generation, updated_at)
		VALUES (?1, ?2, 1, ?3)
		ON CONFLICT (host_id, scope) DO UPDATE
			SET generation = attachment_fences.generation + 1,
			    updated_at = excluded.updated_at
		RETURNING generation`, hostID, scope, at.UTC()).Scan(&generation)
	if err != nil {
		return 0, fmt.Errorf("bump attachment fence: %w", err)
	}
	// The upsert committed before the trim. If the trim fails, the caller sees
	// an error while the fence itself stays monotonic; a retry bumps again but
	// never resurrects an older object.
	if _, err := s.TrimAttachmentFences(ctx, hostID, maxPerHost); err != nil {
		return 0, err
	}
	return generation, nil
}

// TrimAttachmentFences deletes the oldest rows for one Host until at most
// maxPerHost remain. The newest generation always survives because rows are
// ordered by updated_at (and scope as a deterministic tie-break), never by
// generation.
//
// A row still referenced by a live reservation is never evicted: deleting it
// would read back as generation zero and make ciphertext the Host explicitly
// fenced readable again. The table may therefore exceed maxPerHost while a Host
// keeps many live fenced scopes; the retention sweep removes those rows after
// every object that could reference them has expired.
func (s *Store) TrimAttachmentFences(ctx context.Context, hostID string, maxPerHost int) (int64, error) {
	if hostID == "" {
		return 0, errors.New("attachment fence: host id is required")
	}
	if maxPerHost <= 0 {
		maxPerHost = DefaultAttachmentFenceMaxPerHost
	}
	cmd, err := s.poolExec(ctx, `
		DELETE FROM attachment_fences
		WHERE host_id = ?1 AND scope NOT IN (
			SELECT scope FROM attachment_fences
			WHERE host_id = ?1
			ORDER BY updated_at DESC, scope ASC
			LIMIT ?2)
		  AND NOT EXISTS (
			SELECT 1 FROM temporary_ciphertext_objects o
			WHERE o.host_id = attachment_fences.host_id
			  AND o.attachment_scope = attachment_fences.scope
			  AND o.state IN ('reserved', 'ready')
			  AND o.expires_at > ?3)`, hostID, maxPerHost, time.Now().UTC())
	if err != nil {
		return 0, fmt.Errorf("trim attachment fences: %w", err)
	}
	return cmd.RowsAffected(), nil
}

// DeleteExpiredAttachmentFences removes one bounded batch of fence rows older
// than before. The caller repeats the statement until it returns fewer than
// CleanupBatchSize rows, matching the other retention sweeps.
//
// Deleting a fence row is only safe once every object that could reference it
// has expired. The configuration enforces fence_retention > storage.retention,
// but the store also refuses to prune a row still referenced by a live
// reservation: reading it back as generation zero would resurrect ciphertext
// the Host explicitly fenced. This mirrors TrimAttachmentFences and keeps the
// invariant at the owning boundary even if a cutoff or configuration is wrong.
func (s *Store) DeleteExpiredAttachmentFences(ctx context.Context, before, now time.Time) (int64, error) {
	if before.IsZero() {
		return 0, errors.New("attachment fence: a retention cutoff is required")
	}
	if now.IsZero() {
		now = time.Now().UTC()
	}
	cmd, err := s.poolExec(ctx, `
		DELETE FROM attachment_fences
		WHERE (host_id, scope) IN (
			SELECT f.host_id, f.scope FROM attachment_fences f
			WHERE f.updated_at <= ?1
			  AND NOT EXISTS (
				SELECT 1 FROM temporary_ciphertext_objects o
				WHERE o.host_id = f.host_id
				  AND o.attachment_scope = f.scope
				  AND o.state IN ('reserved', 'ready')
				  AND o.expires_at > ?3)
			ORDER BY f.updated_at, f.host_id, f.scope
			LIMIT ?2)`, before.UTC(), CleanupBatchSize, now.UTC())
	if err != nil {
		return 0, fmt.Errorf("delete expired attachment fences: %w", err)
	}
	return cmd.RowsAffected(), nil
}
