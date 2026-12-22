package control

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sort"
	"sync"
	"sync/atomic"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestHeartbeatHidesPendingMigrationBootstrapUntilHostReady reproduces the
// idle-Hub migration heartbeat race: a target node has bootstrapped the Host
// (pending enrollment whose new credential belongs to the recovery operation)
// but the Host has not sent HostReady/route attach yet. Reporting the Host in
// a periodic heartbeat while Cloud still has its route open on the old node
// makes Cloud evict the Host from the target. The snapshot must hide that
// pending bootstrap, including any foreign device-revocation fence rows for
// the same Host, until HostReady advances the enrollment; the immediate
// HostReady trigger then reports both the ready enrollment and its fences.
func TestHeartbeatHidesPendingMigrationBootstrapUntilHostReady(t *testing.T) {
	var mu sync.Mutex
	var snapshots []HeartbeatRequest
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/heartbeat" {
			http.NotFound(w, r)
			return
		}
		var request HeartbeatRequest
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		mu.Lock()
		snapshots = append(snapshots, request)
		mu.Unlock()
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{PlacementEligible: true})
	}))
	defer server.Close()

	calls := &atomic.Uint64{}
	snapshot := &fakeSnapshotStore{
		calls: calls,
		enrollments: []store.ExternalEnrollment{
			{
				HostID: "host-normal", WorkspaceID: "ws-1", State: "enrollment_pending",
				EnrollmentRevision: "1", OperationID: "op-normal",
				CurrentCredentialOperationID: "op-normal",
			},
			{
				// Legacy rows may not have recorded the credential operation;
				// they must stay visible.
				HostID: "host-legacy", WorkspaceID: "ws-1", State: "enrollment_pending",
				EnrollmentRevision: "1", OperationID: "op-legacy",
			},
			{
				HostID: "host-migrate", WorkspaceID: "ws-1", State: "enrollment_pending",
				EnrollmentRevision: "1", OperationID: "op-original-enrollment",
				CurrentCredentialOperationID: "op-target-recovery",
			},
		},
		grants: []store.CloudDeviceGrantSnapshot{
			{WorkspaceID: "ws-1", HostID: "host-normal", DeviceID: "device-normal", State: "pending"},
			// A foreign generation-0 revocation tombstone for the migrating
			// Host becomes visible once the bootstrap enrollment exists. It
			// must be hidden together with the enrollment or Cloud still sees
			// the Host and evicts it.
			{WorkspaceID: "ws-1", HostID: "host-migrate", DeviceID: "device-revoked", State: "revoked"},
		},
		revCounts: map[string]int{"host-migrate": 1},
	}
	client, err := New(Config{
		BaseURL: server.URL, Token: "tok", NodeID: "node-b", Incarnation: "inc-b",
		RegionID: "region-b", HTTPSURL: "https://node-b.example",
		WSURL: "wss://node-b.example/v1/ws", Version: "v1", Capacity: 100,
		Store:    snapshot,
		Presence: fakePresence{online: map[string]bool{}, devices: map[string]bool{}},
	})
	if err != nil {
		t.Fatalf("New: %v", err)
	}

	latest := func() HeartbeatRequest {
		t.Helper()
		mu.Lock()
		defer mu.Unlock()
		if len(snapshots) == 0 {
			t.Fatal("heartbeat was not posted")
		}
		return snapshots[len(snapshots)-1]
	}
	enrollmentHosts := func(request HeartbeatRequest) []string {
		hosts := make([]string, 0, len(request.Enrollments))
		for _, enrollment := range request.Enrollments {
			hosts = append(hosts, enrollment.HostID)
		}
		sort.Strings(hosts)
		return hosts
	}
	grantHosts := func(request HeartbeatRequest) []string {
		hosts := make([]string, 0, len(request.DeviceGrants))
		for _, grant := range request.DeviceGrants {
			hosts = append(hosts, grant.HostID)
		}
		sort.Strings(hosts)
		return hosts
	}
	equal := func(got, want []string) bool {
		if len(got) != len(want) {
			return false
		}
		for i := range got {
			if got[i] != want[i] {
				return false
			}
		}
		return true
	}

	if _, err := client.Heartbeat(context.Background()); err != nil {
		t.Fatalf("first Heartbeat: %v", err)
	}
	first := latest()
	if want := []string{"host-legacy", "host-normal"}; !equal(enrollmentHosts(first), want) {
		t.Fatalf("pending bootstrap was reported before HostReady: enrollments = %v, want %v",
			enrollmentHosts(first), want)
	}
	if want := []string{"host-normal"}; !equal(grantHosts(first), want) {
		t.Fatalf("pending bootstrap fences were reported before HostReady: grants = %v, want %v",
			grantHosts(first), want)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("heartbeat snapshots after first poll = %d, want 1", got)
	}

	// HostReady advances the enrollment only after route attach; the next
	// heartbeat (the immediate Trigger in production) must report the Host.
	snapshot.enrollments[2].State = "enrollment_ready"
	if _, err := client.Heartbeat(context.Background()); err != nil {
		t.Fatalf("second Heartbeat: %v", err)
	}
	second := latest()
	if want := []string{"host-legacy", "host-migrate", "host-normal"}; !equal(enrollmentHosts(second), want) {
		t.Fatalf("ready migration was not reported: enrollments = %v, want %v",
			enrollmentHosts(second), want)
	}
	if want := []string{"host-migrate", "host-normal"}; !equal(grantHosts(second), want) {
		t.Fatalf("ready migration fences were not reported: grants = %v, want %v",
			grantHosts(second), want)
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("heartbeat snapshots after second poll = %d, want 2", got)
	}
}
