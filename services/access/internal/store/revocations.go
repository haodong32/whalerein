package store

import (
	"context"
	"fmt"
	"time"
)

// RevocationEntry is one Central revocation the node applies to its local
// fence. It carries no conversation content and no credential material.
type RevocationEntry struct {
	Seq         int64
	Kind        string
	TargetID    string
	MinRevision int64
}

// RevocationCursor returns the highest applied sequence and when the node last
// proved it was current with Central.
func (s *Store) RevocationCursor(ctx context.Context) (int64, time.Time, error) {
	var seq, syncedAt int64
	if err := s.db.QueryRow(ctx, `SELECT seq, synced_at_unix_ms FROM revocation_cursor WHERE id=1`).
		Scan(&seq, &syncedAt); err != nil {
		return 0, time.Time{}, wrapRequestScan(err)
	}
	return seq, time.UnixMilli(syncedAt).UTC(), nil
}

// FenceRevocations commits the durable local fence for every revoked session.
// It must happen before the matching connections are closed: an admission that
// races the kick then still sees the fence and is refused.
func (s *Store) FenceRevocations(ctx context.Context, entries []RevocationEntry) error {
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	for _, entry := range entries {
		if entry.Kind != "session_revoked" || entry.TargetID == "" {
			return fmt.Errorf("store: unsupported revocation kind %q", entry.Kind)
		}
		revision := entry.MinRevision
		if revision <= 0 {
			revision = 1
		}
		if _, err := tx.Exec(ctx, `
			INSERT INTO device_sessions (session_id,revision,revoked) VALUES (?1,?2,1)
			ON CONFLICT (session_id) DO UPDATE SET
				revision=MAX(device_sessions.revision,excluded.revision), revoked=1`,
			entry.TargetID, revision); err != nil {
			return err
		}
	}
	return tx.Commit(ctx)
}

// AdvanceRevocationCursor records a proven-current cursor. It only moves
// forward, so a racing replica or a retried page can never rewind it.
func (s *Store) AdvanceRevocationCursor(ctx context.Context, seq int64, at time.Time) error {
	_, err := s.db.Exec(ctx, `
		UPDATE revocation_cursor SET seq=MAX(seq,?1), synced_at_unix_ms=?2 WHERE id=1`,
		seq, at.UTC().UnixMilli())
	return err
}

// AdvanceRevocationCursorProgress records cursor movement for a partially
// drained page and clears the proven-current timestamp without rewinding the
// cursor. Freshness stays stale until a later AdvanceRevocationCursor commits a
// complete drain, so a failure or page-bound stop mid-drain cannot admit new
// sessions against a cursor that is not known to cover the whole log.
func (s *Store) AdvanceRevocationCursorProgress(ctx context.Context, seq int64) error {
	_, err := s.db.Exec(ctx, `
		UPDATE revocation_cursor SET seq=MAX(seq,?1), synced_at_unix_ms=0 WHERE id=1`, seq)
	return err
}

// InvalidateRevocationFreshness clears the proven-current timestamp without
// advancing or rewinding the durable cursor. A compaction gap sets this so the
// node fails closed immediately and stays closed across a restart until a later
// complete sync proves the cursor is current again.
func (s *Store) InvalidateRevocationFreshness(ctx context.Context) error {
	_, err := s.db.Exec(ctx, `UPDATE revocation_cursor SET synced_at_unix_ms=0 WHERE id=1`)
	return err
}
