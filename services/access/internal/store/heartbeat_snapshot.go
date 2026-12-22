package store

import (
	"context"
	"fmt"

	"github.com/jackc/pgx/v5"
)

// rowQuerier is the read seam shared by the node pool and one transaction.
type rowQuerier interface {
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
}

// HeartbeatSnapshot is the enrollment and device-grant state reported for one
// control-plane heartbeat. It is one consistent snapshot: every DeviceGrants
// Host must be present in Enrollments.
type HeartbeatSnapshot struct {
	Enrollments  []ExternalEnrollment
	DeviceGrants []CloudDeviceGrantSnapshot
}

// HeartbeatSnapshot reads enrollments (with their removal lifecycle) and
// device-grant/revocation-fence rows in one read-only transaction. Central
// treats every reported grant Host as present on the node, so a target
// bootstrap must not appear in grants without its enrollment: reading the two
// sets separately would narrow the pre-HostReady stale-route eviction window
// to the gap between the two queries instead of closing it. Callers, including
// the control heartbeat, trust this invariant and do not cross-filter the two
// sets.
func (s *Store) HeartbeatSnapshot(ctx context.Context) (HeartbeatSnapshot, error) {
	tx, err := s.poolReadBegin(ctx)
	if err != nil {
		return HeartbeatSnapshot{}, fmt.Errorf("heartbeat snapshot: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	enrollments, err := listEnrollments(ctx, tx)
	if err != nil {
		return HeartbeatSnapshot{}, fmt.Errorf("heartbeat snapshot enrollments: %w", err)
	}
	grants, err := listCloudDeviceGrantSnapshots(ctx, tx)
	if err != nil {
		return HeartbeatSnapshot{}, fmt.Errorf("heartbeat snapshot grants: %w", err)
	}
	return HeartbeatSnapshot{Enrollments: enrollments, DeviceGrants: grants}, nil
}
