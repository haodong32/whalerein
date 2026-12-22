package store_test

import (
	"context"
	"fmt"
	"reflect"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A target bootstrap inserts an enrollment while foreign generation-0
// revocation fences already exist. Every heartbeat snapshot must be one
// consistent view: a grant/fence row may only be reported with the Host's
// enrollment visible in the same snapshot, never through DeviceGrants alone.
func TestHeartbeatSnapshotNeverReportsGrantForHostAbsentFromEnrollment(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const hostCount = 24
	hosts := make([]string, hostCount)
	for i := range hosts {
		hosts[i] = fmt.Sprintf("host-race-%02d", i)
		if err := s.RecordForeignDeviceRevocation(ctx, hosts[i], "device-revoked", now); err != nil {
			t.Fatalf("record foreign revocation for %s: %v", hosts[i], err)
		}
	}

	started := make(chan struct{})
	stop := make(chan struct{})
	readerErr := make(chan error, 1)
	readerDone := make(chan struct{})
	go func() {
		defer close(readerDone)
		close(started)
		for {
			snapshot, err := s.HeartbeatSnapshot(ctx)
			if err != nil {
				select {
				case readerErr <- fmt.Errorf("heartbeat snapshot: %w", err):
				default:
				}
				return
			}
			enrolled := make(map[string]struct{}, len(snapshot.Enrollments))
			for _, enrollment := range snapshot.Enrollments {
				enrolled[enrollment.HostID] = struct{}{}
			}
			for _, grant := range snapshot.DeviceGrants {
				if _, ok := enrolled[grant.HostID]; !ok {
					select {
					case readerErr <- fmt.Errorf("snapshot reported grant-only Host %q", grant.HostID):
					default:
					}
					return
				}
			}
			select {
			case <-stop:
				return
			default:
				time.Sleep(100 * time.Microsecond)
			}
		}
	}()
	<-started

	var writeErr error
	for i, host := range hosts {
		operation := bootstrapRecoveryOperation(
			fmt.Sprintf("op-race-%02d", i), fmt.Sprintf("auth-race-%02d", i), host, "1",
		)
		if _, admitted, err := s.AdmitOperation(ctx, operation); err != nil {
			writeErr = fmt.Errorf("admit bootstrap for %s: %w", host, err)
			break
		} else if !admitted {
			writeErr = fmt.Errorf("bootstrap admission for %s was not admitted", host)
			break
		}
		if _, _, err := s.BootstrapHostCredential(ctx, operation, bootstrapEnrollment(
			host, fmt.Sprintf("orig-race-%02d", i), "1", byte(3+i),
		)); err != nil {
			writeErr = fmt.Errorf("bootstrap %s: %w", host, err)
			break
		}
	}
	close(stop)
	<-readerDone
	if writeErr != nil {
		t.Fatal(writeErr)
	}
	select {
	case err := <-readerErr:
		t.Fatal(err)
	default:
	}

	final, err := s.HeartbeatSnapshot(ctx)
	if err != nil {
		t.Fatalf("final heartbeat snapshot: %v", err)
	}
	if len(final.Enrollments) != hostCount || len(final.DeviceGrants) != hostCount {
		t.Fatalf("final snapshot sizes: enrollments=%d grants=%d, want %d each",
			len(final.Enrollments), len(final.DeviceGrants), hostCount)
	}
	enrolled := make(map[string]struct{}, len(final.Enrollments))
	for _, enrollment := range final.Enrollments {
		enrolled[enrollment.HostID] = struct{}{}
	}
	for _, grant := range final.DeviceGrants {
		if _, ok := enrolled[grant.HostID]; !ok {
			t.Fatalf("final snapshot reported grant-only Host %q", grant.HostID)
		}
		if grant.DeviceID != "device-revoked" || grant.State != "revoked" || grant.Confirmed {
			t.Fatalf("final snapshot grant = %+v, want unconfirmed revoked foreign fence", grant)
		}
	}

	enrollments, err := s.ListEnrollments(ctx)
	if err != nil {
		t.Fatalf("list enrollments: %v", err)
	}
	grants, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatalf("list grant snapshots: %v", err)
	}
	if !reflect.DeepEqual(enrollments, final.Enrollments) || !reflect.DeepEqual(grants, final.DeviceGrants) {
		t.Fatalf("single snapshot disagrees with wrapper reads: enrollments=%t grants=%t",
			reflect.DeepEqual(enrollments, final.Enrollments), reflect.DeepEqual(grants, final.DeviceGrants))
	}
}
