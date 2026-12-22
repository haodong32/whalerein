package store

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

func TestHeartbeatSnapshotReadsEnrollmentsAndGrantsInOneTransaction(t *testing.T) {
	ctx := context.Background()
	tx := &externalTx{}
	tx.execFn = func(context.Context, string, ...any) (pgconn.CommandTag, error) {
		t.Fatal("heartbeat snapshot executed a write on its read transaction")
		return pgconn.CommandTag{}, nil
	}
	tx.queryFn = func(_ context.Context, sql string, _ ...any) (pgx.Rows, error) {
		switch {
		case strings.Contains(sql, "FROM external_enrollments ORDER BY"):
			return &fakeRowSet{rows: []pgx.Row{scanEnrollmentRow("host-target", "1", "enrollment_pending")}}, nil
		case strings.Contains(sql, "FROM external_removals"):
			return &fakeRowSet{}, nil
		case strings.Contains(sql, "WITH pairs AS"):
			return &fakeRowSet{rows: []pgx.Row{syntheticRow{fill: func(dest ...any) {
				*dest[0].(*string) = "workspace"
				*dest[1].(*string) = "host-target"
				*dest[2].(*string) = "device-revoked"
				*dest[3].(*string) = "1"
				*dest[4].(*string) = "revoked"
				*dest[5].(*int) = 0
			}}}}, nil
		default:
			return nil, fmt.Errorf("unexpected snapshot query: %s", sql)
		}
	}
	begins := 0
	db := &fakeDB{
		t: t,
		beginReadFn: func(context.Context) (pgx.Tx, error) {
			begins++
			return tx, nil
		},
	}
	snapshot, err := newStore(db).HeartbeatSnapshot(ctx)
	if err != nil {
		t.Fatalf("heartbeat snapshot: %v", err)
	}
	if begins != 1 {
		t.Fatalf("read transactions begun = %d, want 1", begins)
	}
	if !tx.rolledBack && !tx.committed {
		t.Fatal("heartbeat snapshot did not release its read transaction")
	}
	if len(snapshot.Enrollments) != 1 || snapshot.Enrollments[0].HostID != "host-target" {
		t.Fatalf("snapshot enrollments = %+v", snapshot.Enrollments)
	}
	if len(snapshot.DeviceGrants) != 1 || snapshot.DeviceGrants[0].HostID != "host-target" {
		t.Fatalf("snapshot device grants = %+v", snapshot.DeviceGrants)
	}
}

func TestHeartbeatSnapshotReportsBeginAndQueryFailures(t *testing.T) {
	ctx := context.Background()
	boom := errors.New("boom")

	t.Run("zero store", func(t *testing.T) {
		if _, err := (&Store{}).HeartbeatSnapshot(ctx); err == nil {
			t.Fatal("zero store snapshot reported success")
		}
	})
	t.Run("begin read", func(t *testing.T) {
		db := &fakeDB{t: t, beginReadFn: func(context.Context) (pgx.Tx, error) { return nil, boom }}
		if _, err := newStore(db).HeartbeatSnapshot(ctx); !errors.Is(err, boom) {
			t.Fatalf("read begin error = %v, want boom", err)
		}
	})
	for _, failAt := range []string{"enrollments", "grants"} {
		t.Run(failAt, func(t *testing.T) {
			tx := &externalTx{}
			tx.queryFn = func(_ context.Context, sql string, _ ...any) (pgx.Rows, error) {
				switch {
				case strings.Contains(sql, "FROM external_enrollments ORDER BY"):
					if failAt == "enrollments" {
						return nil, boom
					}
					return &fakeRowSet{rows: []pgx.Row{scanEnrollmentRow("host-target", "1", "enrollment_pending")}}, nil
				case strings.Contains(sql, "FROM external_removals"):
					return &fakeRowSet{}, nil
				case strings.Contains(sql, "WITH pairs AS"):
					return nil, boom
				default:
					return nil, fmt.Errorf("unexpected snapshot query: %s", sql)
				}
			}
			db := &fakeDB{t: t, beginReadFn: func(context.Context) (pgx.Tx, error) { return tx, nil }}
			if _, err := newStore(db).HeartbeatSnapshot(ctx); !errors.Is(err, boom) {
				t.Fatalf("snapshot error = %v, want boom", err)
			}
			if !tx.rolledBack && !tx.committed {
				t.Fatal("failed snapshot did not release its transaction")
			}
		})
	}
}
