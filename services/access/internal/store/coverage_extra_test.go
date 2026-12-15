package store

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
)

func scanEnrollmentRow(hostID, revision, state string) syntheticRow {
	return syntheticRow{fill: func(dest ...any) {
		*dest[0].(*string) = hostID
		*dest[1].(*string) = "workspace-1"
		*dest[2].(*string) = revision
		*dest[3].(*[]byte) = []byte("signing-key")
		*dest[4].(*[]byte) = []byte("pq-key")
		*dest[5].(*string) = "operation-1"
		*dest[6].(*string) = state
		*dest[7].(**time.Time) = nil
		*dest[8].(*string) = "operation-1"
		*dest[9].(*uint64) = 2
	}}
}

func removalScanRow(hostID, revision string, revocations []byte) syntheticRow {
	return syntheticRow{fill: func(dest ...any) {
		*dest[0].(*string) = "removal-1"
		*dest[1].(*string) = hostID
		*dest[2].(*string) = "workspace-1"
		*dest[3].(*string) = "operation-1"
		*dest[4].(*string) = revision
		*dest[5].(*time.Time) = time.Unix(1_800_000_000, 0).UTC()
		*dest[6].(**time.Time) = nil
		*dest[7].(*[]byte) = revocations
	}}
}

// TestListEnrollmentsAttachesTheLatestRemovalInTwoBulkQueries proves the bulk
// read applies only a removal from the same enrollment generation and skips
// later removal rows for the same Host.
func TestListEnrollmentsAttachesTheLatestRemovalInTwoBulkQueries(t *testing.T) {
	calls := 0
	database := &fakeDB{t: t, queryFn: func(_ context.Context, sql string, _ ...any) (pgx.Rows, error) {
		calls++
		if strings.Contains(sql, "FROM external_enrollments") {
			return &fakeRowSet{rows: []pgx.Row{scanEnrollmentRow("host-1", "3", "enrollment_ready")}}, nil
		}
		return &fakeRowSet{rows: []pgx.Row{
			removalScanRow("host-1", "3", []byte(`{"device-a":2}`)),
			removalScanRow("host-1", "2", nil),
			removalScanRow("host-2", "9", nil),
		}}, nil
	}}
	enrollments, err := newStore(database).ListEnrollments(context.Background())
	if err != nil {
		t.Fatalf("list enrollments: %v", err)
	}
	if len(enrollments) != 1 || enrollments[0].RemovalState != "pending" ||
		enrollments[0].RemovalOperationID != "removal-1" || enrollments[0].RevocationCount != 1 {
		t.Fatalf("enrollments = %+v", enrollments)
	}
	if calls != 2 {
		t.Fatalf("queries = %d", calls)
	}
}

// TestListEnrollmentsReportsEveryBoundedReadFailure covers the empty page and
// each query, scan and cursor failure.
func TestListEnrollmentsReportsEveryBoundedReadFailure(t *testing.T) {
	boom := errors.New("boom")
	rowsErr := &fakeRowSet{rows: []pgx.Row{scanEnrollmentRow("host-1", "1", "enrollment_ready")}, err: boom}
	type outcome struct {
		rows []pgx.Row
		err  error
	}
	first := func(value outcome) func(context.Context, string, ...any) (pgx.Rows, error) {
		return func(_ context.Context, sql string, _ ...any) (pgx.Rows, error) {
			if strings.Contains(sql, "FROM external_enrollments") {
				if value.err != nil {
					return nil, value.err
				}
				return &fakeRowSet{rows: value.rows}, nil
			}
			return &fakeRowSet{}, nil
		}
	}
	if empty, err := newStore(&fakeDB{t: t, queryFn: first(outcome{})}).ListEnrollments(context.Background()); err != nil || len(empty) != 0 {
		t.Fatalf("empty page = %+v, %v", empty, err)
	}
	for name, value := range map[string]outcome{
		"query":  {err: boom},
		"scan":   {rows: []pgx.Row{syntheticRow{err: boom}}},
		"cursor": {rows: []pgx.Row{scanEnrollmentRow("host-1", "1", "enrollment_ready")}, err: boom},
	} {
		t.Run(name, func(t *testing.T) {
			var database *fakeDB
			if name == "cursor" {
				database = &fakeDB{t: t, queryFn: func(_ context.Context, sql string, _ ...any) (pgx.Rows, error) {
					if strings.Contains(sql, "FROM external_enrollments") {
						return rowsErr, nil
					}
					return &fakeRowSet{}, nil
				}}
			} else {
				database = &fakeDB{t: t, queryFn: first(value)}
			}
			if _, err := newStore(database).ListEnrollments(context.Background()); err == nil {
				t.Fatalf("%s: list enrollments reported success", name)
			}
		})
	}

	// Second-query failures: query, scan, cursor and a corrupt revocation map.
	for name, value := range map[string]struct {
		rows []pgx.Row
		err  error
	}{
		"removal query":  {err: boom},
		"removal scan":   {rows: []pgx.Row{syntheticRow{err: boom}}},
		"removal cursor": {rows: []pgx.Row{removalScanRow("host-1", "1", nil)}, err: boom},
		"removal json":   {rows: []pgx.Row{removalScanRow("host-1", "1", []byte(`{`))}},
	} {
		t.Run(name, func(t *testing.T) {
			database := &fakeDB{t: t, queryFn: func(_ context.Context, sql string, _ ...any) (pgx.Rows, error) {
				if strings.Contains(sql, "FROM external_enrollments") {
					return &fakeRowSet{rows: []pgx.Row{scanEnrollmentRow("host-1", "1", "enrollment_ready")}}, nil
				}
				return &fakeRowSet{rows: value.rows, err: value.err}, value.err
			}}
			if _, err := newStore(database).ListEnrollments(context.Background()); err == nil {
				t.Fatalf("%s: list enrollments reported success", name)
			}
		})
	}
}

// TestListCloudDeviceGrantSnapshotsScansEveryExplicitGrantState proves the
// snapshot read projects the confirmed flag and propagates scan failures.
func TestListCloudDeviceGrantSnapshotsScansEveryExplicitGrantState(t *testing.T) {
	snapshotRow := func(device, state string, confirmed int) syntheticRow {
		return syntheticRow{fill: func(dest ...any) {
			*dest[0].(*string) = "workspace-1"
			*dest[1].(*string) = "host-1"
			*dest[2].(*string) = device
			*dest[3].(*string) = "3"
			*dest[4].(*string) = state
			*dest[5].(*int) = confirmed
		}}
	}
	database := &fakeDB{t: t, queryFn: func(context.Context, string, ...any) (pgx.Rows, error) {
		return &fakeRowSet{rows: []pgx.Row{
			snapshotRow("device-a", "ready", 1),
			snapshotRow("device-b", "pending", 0),
		}}, nil
	}}
	snapshots, err := newStore(database).ListCloudDeviceGrantSnapshots(context.Background())
	if err != nil {
		t.Fatalf("list snapshots: %v", err)
	}
	if len(snapshots) != 2 || !snapshots[0].Confirmed || snapshots[1].Confirmed ||
		snapshots[0].DeviceID != "device-a" || snapshots[1].State != "pending" {
		t.Fatalf("snapshots = %+v", snapshots)
	}

	boom := errors.New("boom")
	for name, database := range map[string]*fakeDB{
		"query": {t: t, queryFn: func(context.Context, string, ...any) (pgx.Rows, error) { return nil, boom }},
		"scan": {t: t, queryFn: func(context.Context, string, ...any) (pgx.Rows, error) {
			return &fakeRowSet{rows: []pgx.Row{syntheticRow{err: boom}}}, nil
		}},
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := newStore(database).ListCloudDeviceGrantSnapshots(context.Background()); err == nil {
				t.Fatalf("%s: snapshot read reported success", name)
			}
		})
	}
}
