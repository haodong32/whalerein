package store

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// TestEnrollHostRefusesATargetedForeignRemovalTombstone proves the store-level
// race guard on the fresh-enrollment path: a targeted host_removed tombstone
// persisted for another Access node still fences a delayed or replayed
// enrollment authorization, the refusal is journalled in the same transaction,
// no external_enrollments row is written, and an unreadable removal history
// fails closed instead of admitting the Host.
func TestEnrollHostRefusesATargetedForeignRemovalTombstone(t *testing.T) {
	at := time.Unix(1_700_000_000, 0).UTC()
	operation := ExternalOperation{
		OperationID: "op-enroll", AuthorizationID: "auth-enroll", Purpose: "host_enrollment",
		WorkspaceID: "workspace-1", RegionID: "region-1", HostID: "host-1",
		PayloadDigest: []byte("digest"), State: "operation_admitted",
		EnrollmentRevision: "4", AdmittedAt: &at,
	}

	// newEnrollTx scripts the write transaction EnrollHost opens after the Host
	// scope lock: it re-reads the admitted operation and answers the targeted
	// removal history query from removals.
	newEnrollTx := func(t *testing.T, removals func() (pgx.Rows, error), execFn func(context.Context, string, ...any) (pgconn.CommandTag, error), inserted *bool) *externalTx {
		t.Helper()
		tx := &externalTx{queryFn: func(context.Context, string, ...any) (pgx.Rows, error) { return removals() }}
		tx.queryRowFn = func(_ context.Context, sql string, _ ...any) pgx.Row {
			if strings.Contains(sql, "FOR UPDATE") {
				return operationRow(operation)
			}
			if inserted != nil && strings.Contains(sql, "INSERT INTO") {
				*inserted = true
			}
			return externalRow{err: pgx.ErrNoRows}
		}
		tx.execFn = execFn
		return tx
	}
	beginWith := func(t *testing.T, tx *externalTx) *Store {
		t.Helper()
		return newStore(&fakeDB{t: t,
			queryRowFn: func(context.Context, string, ...any) pgx.Row { return operationRow(operation) },
			beginFn:    func(context.Context) (pgx.Tx, error) { return tx, nil },
		})
	}
	scopeLock := func(sql string) bool { return strings.Contains(sql, "pg_advisory_xact_lock") }

	t.Run("a newer foreign tombstone in the candidate workspace refuses the enrollment", func(t *testing.T) {
		var outcomeArgs []any
		inserted := false
		tx := newEnrollTx(t,
			func() (pgx.Rows, error) {
				return &fakeRowSet{rows: []pgx.Row{externalRow{values: []any{"op-previous", "5"}}}}, nil
			},
			func(_ context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
				switch {
				case scopeLock(sql):
					return pgconn.NewCommandTag("SELECT 1"), nil
				case strings.Contains(sql, "UPDATE external_operations"):
					outcomeArgs = args
					return pgconn.NewCommandTag("UPDATE 1"), nil
				default:
					t.Fatalf("unexpected exec %q", sql)
					return pgconn.CommandTag{}, nil
				}
			}, &inserted)
		_, credential, issued, err := beginWith(t, tx).EnrollHost(context.Background(), operation, ExternalEnrollment{HostID: "host-1"})
		if !errors.Is(err, ErrEnrollmentDisabled) || credential != "" || issued {
			t.Fatalf("tombstoned enrollment = credential=%q issued=%v err=%v", credential, issued, err)
		}
		if inserted {
			t.Fatal("a fenced enrollment wrote an external_enrollments row")
		}
		if !tx.committed {
			t.Fatal("the refusal journal must commit")
		}
		if len(outcomeArgs) != 4 || outcomeArgs[1] != "operation_refused" ||
			outcomeArgs[2] != OperationRefused || outcomeArgs[3] != "host_removed" {
			t.Fatalf("refusal journal args = %#v", outcomeArgs)
		}
	})

	t.Run("removal history read failure fails the enrollment closed", func(t *testing.T) {
		boom := errors.New("removal history unavailable")
		tx := newEnrollTx(t,
			func() (pgx.Rows, error) { return nil, boom },
			func(_ context.Context, sql string, _ ...any) (pgconn.CommandTag, error) {
				if scopeLock(sql) {
					return pgconn.NewCommandTag("SELECT 1"), nil
				}
				t.Fatalf("unexpected exec %q after a failed tombstone read", sql)
				return pgconn.CommandTag{}, nil
			}, nil)
		_, _, _, err := beginWith(t, tx).EnrollHost(context.Background(), operation, ExternalEnrollment{HostID: "host-1"})
		if !errors.Is(err, boom) || !strings.Contains(err.Error(), "check enrollment tombstone") {
			t.Fatalf("tombstone read failure = %v", err)
		}
		if tx.committed {
			t.Fatal("an unverifiable tombstone read must not commit the enrollment")
		}
	})

	t.Run("unreadable removal row fails the enrollment closed", func(t *testing.T) {
		tx := newEnrollTx(t,
			func() (pgx.Rows, error) {
				return &fakeRowSet{rows: []pgx.Row{externalRow{err: errors.New("scan failed")}}}, nil
			},
			func(_ context.Context, sql string, _ ...any) (pgconn.CommandTag, error) {
				if scopeLock(sql) {
					return pgconn.NewCommandTag("SELECT 1"), nil
				}
				t.Fatalf("unexpected exec %q after an unreadable removal row", sql)
				return pgconn.CommandTag{}, nil
			}, nil)
		_, _, _, err := beginWith(t, tx).EnrollHost(context.Background(), operation, ExternalEnrollment{HostID: "host-1"})
		if err == nil || !strings.Contains(err.Error(), "scan targeted host removal") || tx.committed {
			t.Fatalf("unreadable removal row = err=%v committed=%v", err, tx.committed)
		}
	})

	t.Run("row iteration failure fails the enrollment closed", func(t *testing.T) {
		boom := errors.New("removal rows failed")
		tx := newEnrollTx(t,
			func() (pgx.Rows, error) { return &fakeRowSet{err: boom}, nil },
			func(_ context.Context, sql string, _ ...any) (pgconn.CommandTag, error) {
				if scopeLock(sql) {
					return pgconn.NewCommandTag("SELECT 1"), nil
				}
				t.Fatalf("unexpected exec %q after a failed removal cursor", sql)
				return pgconn.CommandTag{}, nil
			}, nil)
		_, _, _, err := beginWith(t, tx).EnrollHost(context.Background(), operation, ExternalEnrollment{HostID: "host-1"})
		if !errors.Is(err, boom) || !strings.Contains(err.Error(), "read targeted host removals") || tx.committed {
			t.Fatalf("removal cursor failure = err=%v committed=%v", err, tx.committed)
		}
	})
}
