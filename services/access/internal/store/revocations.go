package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"time"

	"github.com/jackc/pgx/v5"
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

// RevocationEverSynced reports whether this node has ever completed a sync and
// proven its cursor current. Cursor 0 alone is ambiguous: a brand-new database
// has never synced, while a node that synced an empty log keeps cursor 0 after
// building grants and sessions. The durable latch lets the sync client treat
// only the former as a bootstrap baseline and still fail closed when Central
// compacts past a previously proven zero cursor. The latch is never cleared, so
// clearing freshness on a compaction gap cannot turn a gapped node into a fresh
// one; rebuilding the node database is what resets it.
func (s *Store) RevocationEverSynced(ctx context.Context) (bool, error) {
	var ever bool
	if err := s.db.QueryRow(ctx, `SELECT ever_synced FROM revocation_cursor WHERE id=1`).Scan(&ever); err != nil {
		return false, wrapRequestScan(err)
	}
	return ever, nil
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
// forward, so a racing replica or a retried page can never rewind it. A
// complete sync also latches that this node has proven a cursor current, even
// when the cursor stays 0 because the log was empty.
func (s *Store) AdvanceRevocationCursor(ctx context.Context, seq int64, at time.Time) error {
	_, err := s.db.Exec(ctx, `
		UPDATE revocation_cursor SET seq=MAX(seq,?1), synced_at_unix_ms=?2, ever_synced=1 WHERE id=1`,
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

const appliedCommandSequencesKey = "revocation.applied_commands"

// AppliedCommandSequences returns the durable command-entry sequences already
// applied that remain inside the overlap window starting at keepFrom.
// State-changing log commands are not safe to replay after their target state
// advances: a Host can be re-added and a rotated installation can re-pair
// inside the overlap window. The client records each sequence after its
// mutation succeeds and before advancing the cursor, so a re-read skips it
// while a genuinely late-committing lower sequence is still applied.
//
// The durable cursor only moves forward, so entries below keepFrom can never
// be returned by a later overlap read and are pruned in the same transaction.
// A malformed ledger fails closed rather than silently replaying or skipping
// commands.
func (s *Store) AppliedCommandSequences(ctx context.Context, keepFrom int64) ([]int64, error) {
	if keepFrom < 0 {
		keepFrom = 0
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return nil, err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	sequences, err := loadAppliedCommandSequences(ctx, tx)
	if err != nil {
		return nil, err
	}
	kept := make([]int64, 0, len(sequences))
	for _, seq := range sequences {
		if seq >= keepFrom {
			kept = append(kept, seq)
		}
	}
	if len(kept) != len(sequences) {
		if err := writeAppliedCommandSequences(ctx, tx, kept); err != nil {
			return nil, err
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, fmt.Errorf("commit applied command sequences: %w", err)
	}
	return kept, nil
}

// MarkCommandSequence durably records one command entry sequence after its
// mutation succeeded. The write is its own transaction and happens before the
// caller advances the cursor: a crash before this call replays the command
// (never skips it); a crash after it skips only work that already committed.
func (s *Store) MarkCommandSequence(ctx context.Context, seq int64) error {
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	sequences, err := loadAppliedCommandSequences(ctx, tx)
	if err != nil {
		return err
	}
	for _, existing := range sequences {
		if existing == seq {
			return tx.Commit(ctx)
		}
	}
	sequences = append(sequences, seq)
	sort.Slice(sequences, func(i, j int) bool { return sequences[i] < sequences[j] })
	if err := writeAppliedCommandSequences(ctx, tx, sequences); err != nil {
		return err
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit applied command sequence: %w", err)
	}
	return nil
}

func loadAppliedCommandSequences(ctx context.Context, q querier) ([]int64, error) {
	var raw string
	err := q.QueryRow(ctx, `SELECT value FROM app_settings WHERE key = ?1`, appliedCommandSequencesKey).Scan(&raw)
	if errors.Is(err, pgx.ErrNoRows) {
		return []int64{}, nil
	}
	if err != nil {
		return nil, fmt.Errorf("load applied command sequences: %w", err)
	}
	if raw == "" {
		return []int64{}, nil
	}
	var sequences []int64
	if err := json.Unmarshal([]byte(raw), &sequences); err != nil {
		return nil, fmt.Errorf("decode applied command sequences: %w", err)
	}
	return sequences, nil
}

func writeAppliedCommandSequences(ctx context.Context, tx pgx.Tx, sequences []int64) error {
	if sequences == nil {
		sequences = []int64{}
	}
	encoded, err := json.Marshal(sequences)
	if err != nil {
		return fmt.Errorf("encode applied command sequences: %w", err)
	}
	if _, err := tx.Exec(ctx, `
		INSERT INTO app_settings(key, value) VALUES (?1, ?2)
		ON CONFLICT(key) DO UPDATE SET value=excluded.value`,
		appliedCommandSequencesKey, string(encoded)); err != nil {
		return fmt.Errorf("write applied command sequences: %w", err)
	}
	return nil
}
