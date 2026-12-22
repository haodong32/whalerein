package store

import (
	"context"
	"errors"
	"testing"

	"github.com/jackc/pgx/v5"
)

const readTxAuthorityKey = "whalerein.session_authority"

func seedReadTxAuthority(t *testing.T, s *Store, value string) {
	t.Helper()
	if _, err := s.db.Exec(context.Background(), `
		INSERT INTO app_settings(key,value) VALUES (?1,?2)
		ON CONFLICT(key) DO UPDATE SET value=excluded.value`,
		readTxAuthorityKey, value); err != nil {
		t.Fatalf("seed session authority: %v", err)
	}
}

func readTxAuthority(t *testing.T, s *Store) (string, bool) {
	t.Helper()
	var value string
	err := s.db.QueryRow(context.Background(),
		`SELECT value FROM app_settings WHERE key=?1`, readTxAuthorityKey).Scan(&value)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", false
	}
	if err != nil {
		t.Fatalf("read session authority: %v", err)
	}
	return value, true
}

func readTxTotalChanges(t *testing.T, s *Store) int64 {
	t.Helper()
	var changes int64
	if err := s.db.QueryRow(context.Background(), `SELECT total_changes()`).Scan(&changes); err != nil {
		t.Fatalf("read total_changes: %v", err)
	}
	return changes
}

// The heartbeat snapshot is a read path: it must not run the write-path
// session-authority cleanup or modify any row.
func TestHeartbeatSnapshotLeavesSessionAuthorityUntouched(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	seedReadTxAuthority(t, s, "revision-read")
	before := readTxTotalChanges(t, s)

	if _, err := s.HeartbeatSnapshot(ctx); err != nil {
		t.Fatalf("heartbeat snapshot: %v", err)
	}

	if value, ok := readTxAuthority(t, s); !ok || value != "revision-read" {
		t.Fatalf("heartbeat snapshot cleared session authority: value=%q present=%v", value, ok)
	}
	if after := readTxTotalChanges(t, s); after != before {
		t.Fatalf("heartbeat snapshot modified rows: total_changes %d -> %d", before, after)
	}
}

func TestReadTransactionCommitAndRollbackPreserveSessionAuthority(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)

	for _, finish := range []struct {
		name   string
		commit bool
	}{
		{name: "commit", commit: true},
		{name: "rollback", commit: false},
	} {
		t.Run(finish.name, func(t *testing.T) {
			value := "revision-" + finish.name
			seedReadTxAuthority(t, s, value)
			tx, err := s.poolReadBegin(ctx)
			if err != nil {
				t.Fatalf("begin read: %v", err)
			}
			var got string
			if err := tx.QueryRow(ctx, `SELECT value FROM app_settings WHERE key=?1`, readTxAuthorityKey).Scan(&got); err != nil {
				_ = tx.Rollback(ctx)
				t.Fatalf("read authority inside read transaction: %v", err)
			}
			if got != value {
				_ = tx.Rollback(ctx)
				t.Fatalf("authority inside read transaction = %q, want %q", got, value)
			}
			if finish.commit {
				err = tx.Commit(ctx)
			} else {
				err = tx.Rollback(ctx)
			}
			if err != nil {
				t.Fatalf("%s read transaction: %v", finish.name, err)
			}
			if got, ok := readTxAuthority(t, s); !ok || got != value {
				t.Fatalf("read %s cleared session authority: value=%q present=%v", finish.name, got, ok)
			}
		})
	}
}

func TestReadTransactionRejectsWritesWithoutChangingState(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	seedReadTxAuthority(t, s, "revision-read")
	before := readTxTotalChanges(t, s)

	tx, err := s.poolReadBegin(ctx)
	if err != nil {
		t.Fatalf("begin read: %v", err)
	}
	if _, err := tx.Exec(ctx, `
		INSERT OR REPLACE INTO app_settings(key,value) VALUES (?1,?2)`,
		readTxAuthorityKey, "written-in-read-tx"); err == nil {
		_ = tx.Rollback(ctx)
		t.Fatal("read-only transaction accepted a write")
	}
	if err := tx.Rollback(ctx); err != nil {
		t.Fatalf("rollback read transaction: %v", err)
	}
	if got, ok := readTxAuthority(t, s); !ok || got != "revision-read" {
		t.Fatalf("failed read write changed session authority: value=%q present=%v", got, ok)
	}
	if after := readTxTotalChanges(t, s); after != before {
		t.Fatalf("read transaction modified rows: total_changes %d -> %d", before, after)
	}
}

func TestWriteTransactionStillClearsSessionAuthority(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)

	// Begin clears the previous authority before the transaction can observe it.
	seedReadTxAuthority(t, s, "revision-begin")
	tx, err := s.poolBegin(ctx)
	if err != nil {
		t.Fatalf("begin write: %v", err)
	}
	var value string
	if err := tx.QueryRow(ctx, `SELECT value FROM app_settings WHERE key=?1`, readTxAuthorityKey).Scan(&value); !errors.Is(err, pgx.ErrNoRows) {
		_ = tx.Rollback(ctx)
		t.Fatalf("write Begin left session authority value=%q err=%v", value, err)
	}

	// Commit clears authority even if the transaction set it.
	if _, err := tx.Exec(ctx, `INSERT OR REPLACE INTO app_settings(key,value) VALUES (?1,?2)`,
		readTxAuthorityKey, "revision-commit"); err != nil {
		_ = tx.Rollback(ctx)
		t.Fatalf("set authority inside write transaction: %v", err)
	}
	if err := tx.Commit(ctx); err != nil {
		t.Fatalf("commit write: %v", err)
	}
	if got, ok := readTxAuthority(t, s); ok {
		t.Fatalf("write Commit left session authority %q", got)
	}

	// Rollback also clears authority set inside the transaction.
	seedReadTxAuthority(t, s, "revision-rollback")
	tx, err = s.poolBegin(ctx)
	if err != nil {
		t.Fatalf("begin write: %v", err)
	}
	if _, err := tx.Exec(ctx, `INSERT OR REPLACE INTO app_settings(key,value) VALUES (?1,?2)`,
		readTxAuthorityKey, "revision-rollback-inside"); err != nil {
		_ = tx.Rollback(ctx)
		t.Fatalf("set authority inside write transaction: %v", err)
	}
	if err := tx.Rollback(ctx); err != nil {
		t.Fatalf("rollback write: %v", err)
	}
	if got, ok := readTxAuthority(t, s); ok {
		t.Fatalf("write Rollback left session authority %q", got)
	}
}
