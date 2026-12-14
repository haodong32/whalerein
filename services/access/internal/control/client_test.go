package control

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/blocks"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
)

type fakeSnapshotStore struct {
	enrollments []store.ExternalEnrollment
	grants      []store.CloudDeviceGrantSnapshot
	revCounts   map[string]int
}

func (f fakeSnapshotStore) ListEnrollments(context.Context) ([]store.ExternalEnrollment, error) {
	return f.enrollments, nil
}
func (f fakeSnapshotStore) EnrollmentRevocationCount(_ context.Context, hostID string) (int, error) {
	return f.revCounts[hostID], nil
}
func (f fakeSnapshotStore) ListCloudDeviceGrantSnapshots(context.Context) ([]store.CloudDeviceGrantSnapshot, error) {
	return f.grants, nil
}

type fakePresence struct {
	online  map[string]bool
	devices map[string]bool
}

func (f fakePresence) HostPresence(hostID string) (bool, bool) { return f.online[hostID], true }
func (f fakePresence) ConnectedDeviceIDs() map[string]bool     { return f.devices }

type fakeBlockApplier struct {
	mu      sync.Mutex
	applied []store.WorkspaceBlock
}

func (f *fakeBlockApplier) ApplyWorkspaceBlock(_ context.Context, b store.WorkspaceBlock) (bool, error) {
	f.mu.Lock()
	f.applied = append(f.applied, b)
	f.mu.Unlock()
	return true, nil
}

func TestHeartbeatAndRouteEndpoints(t *testing.T) {
	var mu sync.Mutex
	var gotHeartbeat HeartbeatRequest
	var gotAttach whalereinv1.HostRouteAttach
	var gotClose whalereinv1.HostRouteClose
	var gotInv whalereinv1.NodeInventory

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer tok-1" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		mu.Lock()
		defer mu.Unlock()
		raw, _ := io.ReadAll(r.Body)
		switch r.URL.Path {
		case "/api/v1/nodes/heartbeat":
			if err := json.Unmarshal(raw, &gotHeartbeat); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			_ = json.NewEncoder(w).Encode(HeartbeatResponse{
				PlacementEligible: true,
				ReportIntervalMs:  5000,
				ActiveWorkspaceBlocks: []blocks.BlockUpdate{{
					WorkspaceID: "ws-1", Meter: "relay", Blocked: true,
					Reason: "quota", UntilUnixMs: time.Now().Add(time.Hour).UnixMilli(), Revision: 3,
				}},
			})
		case "/api/v1/nodes/routes/attach":
			_ = protojson.Unmarshal(raw, &gotAttach)
			w.WriteHeader(http.StatusOK)
		case "/api/v1/nodes/routes/close":
			_ = protojson.Unmarshal(raw, &gotClose)
			w.WriteHeader(http.StatusOK)
		case "/api/v1/nodes/routes/inventory":
			_ = protojson.Unmarshal(raw, &gotInv)
			out, _ := protojson.Marshal(&whalereinv1.NodeInventoryAck{
				InventorySequence: 7,
				Routes:            gotInv.GetRoutes(),
			})
			_, _ = w.Write(out)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	applier := &fakeBlockApplier{}
	blockHandler, _ := blocks.NewBlockHandler(applier, nil)
	client, err := New(Config{
		BaseURL:     srv.URL,
		Token:       "tok-1",
		NodeID:      "node-1",
		Incarnation: "inc-1",
		RegionID:    "us-east",
		HTTPSURL:    "https://node.example",
		WSURL:       "wss://node.example/v1/ws",
		Version:     "v1",
		Capacity:    100,
		Health:      func(context.Context) Health { return Health{Ready: true, HostCount: 1} },
		Store: fakeSnapshotStore{
			enrollments: []store.ExternalEnrollment{{
				HostID: "h1", WorkspaceID: "ws-1", State: "enrollment_ready", EnrollmentRevision: "1",
			}},
			grants: []store.CloudDeviceGrantSnapshot{{
				WorkspaceID: "ws-1", HostID: "h1", DeviceID: "d1", EnrollmentRevision: "1", State: "ready", Confirmed: true,
			}},
		},
		Presence: fakePresence{online: map[string]bool{"h1": true}, devices: map[string]bool{"d1": true}},
		Blocks:   blockHandler,
	})
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	resp, err := client.Heartbeat(context.Background())
	if err != nil || !resp.PlacementEligible {
		t.Fatalf("Heartbeat: resp=%+v err=%v", resp, err)
	}
	if len(gotHeartbeat.Enrollments) != 1 || gotHeartbeat.Enrollments[0].Presence != "online" ||
		len(gotHeartbeat.Enrollments[0].ConnectedDeviceIDs) != 1 {
		t.Fatalf("heartbeat enrollments = %+v", gotHeartbeat.Enrollments)
	}
	if len(applier.applied) != 1 || applier.applied[0].WorkspaceID != "ws-1" {
		t.Fatalf("applied blocks = %+v", applier.applied)
	}
	if err := client.Attach(context.Background(), &whalereinv1.HostRouteAttach{HostId: "h1", NodeId: "node-1", Generation: 2}); err != nil {
		t.Fatalf("Attach: %v", err)
	}
	if gotAttach.GetHostId() != "h1" || gotAttach.GetGeneration() != 2 {
		t.Fatalf("attach = %+v", &gotAttach)
	}
	if err := client.Close(context.Background(), &whalereinv1.HostRouteClose{HostId: "h1", NodeId: "node-1", Generation: 2}); err != nil {
		t.Fatalf("Close: %v", err)
	}
	if gotClose.GetHostId() != "h1" {
		t.Fatalf("close = %+v", &gotClose)
	}
	ack, err := client.Inventory(context.Background(), "node-1", "inc-1", []*whalereinv1.HostRoute{{HostId: "h1", Generation: 2}})
	if err != nil || ack.GetInventorySequence() != 7 || len(ack.GetRoutes()) != 1 {
		t.Fatalf("Inventory: ack=%+v err=%v", ack, err)
	}
}
