package store

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

// AttachmentFenceRetention is not enforced here: fences are small per-(host,
// scope) rows and keeping them forever prevents a stale generation from
// resurrecting after a restart. Cleanup of unused scopes is an operator task.

// AttachmentFenceGeneration returns the current fence generation for one Host
// conversation scope. A scope that has never been fenced is generation zero, so
// an object reserved before any fence stays readable until the Host fences.
func (s *Store) AttachmentFenceGeneration(ctx context.Context, hostID, scope string) (int64, error) {
	if hostID == "" || scope == "" {
		return 0, errors.New("attachment fence: host id and scope are required")
	}
	var generation int64
	err := s.poolQueryRow(ctx,
		`SELECT generation FROM attachment_fences WHERE host_id = $1 AND scope = $2`,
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
func (s *Store) BumpAttachmentFence(ctx context.Context, hostID, scope string, at time.Time) (int64, error) {
	if hostID == "" || scope == "" {
		return 0, errors.New("attachment fence: host id and scope are required")
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	var generation int64
	err := s.poolQueryRow(ctx, `
		INSERT INTO attachment_fences (host_id, scope, generation, updated_at)
		VALUES ($1, $2, 1, $3)
		ON CONFLICT (host_id, scope) DO UPDATE
			SET generation = attachment_fences.generation + 1,
			    updated_at = excluded.updated_at
		RETURNING generation`, hostID, scope, at.UTC()).Scan(&generation)
	if err != nil {
		return 0, fmt.Errorf("bump attachment fence: %w", err)
	}
	return generation, nil
}
