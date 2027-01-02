package store

import (
	"context"
	"errors"
	"testing"
	"time"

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

func readTxQueryOnly(t *testing.T, s *Store) int {
	t.Helper()
	var mode int
	if err := s.db.QueryRow(context.Background(), `PRAGMA query_only`).Scan(&mode); err != nil {
		t.Fatalf("read query_only: %v", err)
	}
	return mode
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
	var mode int
	if err := tx.QueryRow(ctx, `PRAGMA query_only`).Scan(&mode); err != nil {
		_ = tx.Rollback(ctx)
		t.Fatalf("read query_only inside transaction: %v", err)
	}
	if mode != 1 {
		_ = tx.Rollback(ctx)
		t.Fatalf("read transaction query_only = %d, want 1", mode)
	}
	// The engine-level pragma must also fence writes issued through Query and
	// QueryRow, not only the wrapper's Exec guard.
	if rows, err := tx.Query(ctx, `INSERT INTO app_settings(key,value) VALUES (?1,?2) RETURNING key`,
		"query-write", "written-via-query"); err == nil {
		for rows.Next() {
			_ = tx.Rollback(ctx)
			t.Fatal("read-only Query accepted a write")
		}
		if rows.Err() == nil {
			_ = tx.Rollback(ctx)
			t.Fatal("read-only Query write reported no error")
		}
		rows.Close()
	}
	var returned string
	if err := tx.QueryRow(ctx, `INSERT INTO app_settings(key,value) VALUES (?1,?2) RETURNING key`,
		"query-row-write", "written-via-query-row").Scan(&returned); err == nil {
		_ = tx.Rollback(ctx)
		t.Fatal("read-only QueryRow accepted a write")
	}
	if err := tx.Rollback(ctx); err != nil {
		t.Fatalf("rollback read transaction: %v", err)
	}
	if mode := readTxQueryOnly(t, s); mode != 0 {
		t.Fatalf("query_only after rollback = %d, want 0", mode)
	}
	if got, ok := readTxAuthority(t, s); !ok || got != "revision-read" {
		t.Fatalf("failed read write changed session authority: value=%q present=%v", got, ok)
	}
	if after := readTxTotalChanges(t, s); after != before {
		t.Fatalf("read transaction modified rows: total_changes %d -> %d", before, after)
	}
}

func TestReadTransactionResetsQueryOnlyAfterCommitRollbackAndWriteError(t *testing.T) {
	ctx := context.Background()
	for _, finish := range []struct {
		name   string
		commit bool
	}{
		{name: "commit", commit: true},
		{name: "rollback", commit: false},
	} {
		t.Run(finish.name, func(t *testing.T) {
			s := openTestStore(t)
			tx, err := s.poolReadBegin(ctx)
			if err != nil {
				t.Fatalf("begin read: %v", err)
			}
			var mode int
			if err := tx.QueryRow(ctx, `PRAGMA query_only`).Scan(&mode); err != nil {
				_ = tx.Rollback(ctx)
				t.Fatalf("read query_only inside transaction: %v", err)
			}
			if mode != 1 {
				_ = tx.Rollback(ctx)
				t.Fatalf("query_only inside read transaction = %d, want 1", mode)
			}
			// A rejected Exec must not poison the connection once the caller
			// finishes the transaction.
			if _, err := tx.Exec(ctx, `INSERT INTO app_settings(key,value) VALUES ('blocked','1')`); err == nil {
				_ = tx.Rollback(ctx)
				t.Fatal("read-only Exec accepted a write")
			}
			if finish.commit {
				err = tx.Commit(ctx)
			} else {
				err = tx.Rollback(ctx)
			}
			if err != nil {
				t.Fatalf("%s read transaction: %v", finish.name, err)
			}
			if mode := readTxQueryOnly(t, s); mode != 0 {
				t.Fatalf("query_only after %s = %d, want 0", finish.name, mode)
			}
			// The sole pooled connection must be writable again.
			if _, err := s.db.Exec(ctx, `INSERT INTO app_settings(key,value) VALUES (?1,?2)`,
				"after-read", finish.name); err != nil {
				t.Fatalf("write after read %s: %v", finish.name, err)
			}
		})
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

func TestBeginReadContextCancelDoesNotLeakQueryOnlyToConcurrentWriter(t *testing.T) {
	s := openTestStore(t)

	readCtx, cancelRead := context.WithCancel(context.Background())
	tx, err := s.poolReadBegin(readCtx)
	if err != nil {
		t.Fatalf("begin read: %v", err)
	}

	var mode int
	if err := tx.QueryRow(readCtx, `PRAGMA query_only`).Scan(&mode); err != nil {
		cancelRead()
		_ = tx.Rollback(context.Background())
		t.Fatalf("read query_only inside tx: %v", err)
	}
	if mode != 1 {
		cancelRead()
		_ = tx.Rollback(context.Background())
		t.Fatalf("query_only inside read tx = %d, want 1", mode)
	}

	writerDone := make(chan error, 1)
	go func() {
		_, applyErr := s.ApplyWorkspaceBlock(context.Background(), WorkspaceBlock{
			WorkspaceID: "ws-cancel-race",
			Meter:       "relay",
			Blocked:     true,
			Reason:      "quota",
			Until:       time.Now().Add(time.Hour),
			Revision:    1,
			UpdatedAt:   time.Now(),
		})
		writerDone <- applyErr
	}()

	// Let the writer block on MaxOpenConns(1), then cancel the read context
	// before calling tx.Rollback so database/sql's awaitDone goroutine races
	// with resetQueryOnly.
	time.Sleep(25 * time.Millisecond)
	cancelRead()
	time.Sleep(25 * time.Millisecond)
	_ = tx.Rollback(readCtx)

	if err := <-writerDone; err != nil {
		t.Fatalf("concurrent ApplyWorkspaceBlock failed after read tx context cancel: %v", err)
	}
	if mode := readTxQueryOnly(t, s); mode != 0 {
		t.Fatalf("query_only after canceled read tx = %d, want 0", mode)
	}
}

func TestBeginReadRejectsAlreadyCanceledContextAndCancelsQueries(t *testing.T) {
	s := openTestStore(t)

	canceledCtx, cancel := context.WithCancel(context.Background())
	cancel()
	if tx, err := s.poolReadBegin(canceledCtx); !errors.Is(err, context.Canceled) {
		if tx != nil {
			_ = tx.Rollback(context.Background())
		}
		t.Fatalf("BeginRead(canceledCtx) err = %v, want context.Canceled", err)
	}
	if mode := readTxQueryOnly(t, s); mode != 0 {
		t.Fatalf("query_only after rejected BeginRead = %d, want 0", mode)
	}

	// Queries inside an open read tx still honor caller context cancellation.
	tx, err := s.poolReadBegin(context.Background())
	if err != nil {
		t.Fatalf("begin read: %v", err)
	}
	var one int
	if err := tx.QueryRow(canceledCtx, `SELECT 1`).Scan(&one); !errors.Is(err, context.Canceled) {
		_ = tx.Rollback(context.Background())
		t.Fatalf("QueryRow(canceledCtx) err = %v, want context.Canceled", err)
	}
	if err := tx.Rollback(context.Background()); err != nil {
		t.Fatalf("rollback read tx: %v", err)
	}
	if mode := readTxQueryOnly(t, s); mode != 0 {
		t.Fatalf("query_only after rollback = %d, want 0", mode)
	}
}

func TestBeginReadHonorsContextDeadlineWhileWaitingForConnection(t *testing.T) {
	s := openTestStore(t)

	// Hold the sole pooled SQLite connection (MaxOpenConns(1)) with a writer.
	writerTx, err := s.poolBegin(context.Background())
	if err != nil {
		t.Fatalf("begin write: %v", err)
	}
	writerReleased := make(chan struct{})
	go func() {
		defer close(writerReleased)
		time.Sleep(250 * time.Millisecond)
		_ = writerTx.Rollback(context.Background())
	}()

	shortCtx, cancel := context.WithTimeout(context.Background(), 40*time.Millisecond)
	defer cancel()
	start := time.Now()
	readTx, err := s.poolReadBegin(shortCtx)
	elapsed := time.Since(start)
	if readTx != nil {
		_ = readTx.Rollback(context.Background())
	}
	<-writerReleased

	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("BeginRead(shortCtx) err = %v (elapsed=%v), want context.DeadlineExceeded", err, elapsed)
	}
	if elapsed >= 200*time.Millisecond {
		t.Fatalf("BeginRead(shortCtx) waited %v, expected prompt deadline failure before writer released", elapsed)
	}
	if mode := readTxQueryOnly(t, s); mode != 0 {
		t.Fatalf("query_only after timed-out BeginRead = %d, want 0", mode)
	}
}
