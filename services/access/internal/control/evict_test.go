package control

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"
	"time"
)

func TestHeartbeatInvokesEvictHostsCallback(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/heartbeat" {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{
			PlacementEligible: true,
			EvictHostIDs:      []string{"host-moved-1", "host-moved-2"},
		})
	}))
	defer srv.Close()

	var evicted []string
	var snapshotAt time.Time
	client, err := New(Config{
		BaseURL: srv.URL,
		Token:   "node-token",
		NodeID:  "node-a",
		OnEvictHosts: func(_ context.Context, hostIDs []string, at time.Time) error {
			evicted = append(evicted, hostIDs...)
			snapshotAt = at
			return nil
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.Heartbeat(context.Background())
	if err != nil {
		t.Fatalf("Heartbeat: %v", err)
	}
	want := []string{"host-moved-1", "host-moved-2"}
	if !reflect.DeepEqual(resp.EvictHostIDs, want) {
		t.Fatalf("resp.EvictHostIDs = %v, want %v", resp.EvictHostIDs, want)
	}
	if !reflect.DeepEqual(evicted, want) {
		t.Fatalf("callback evicted = %v, want %v", evicted, want)
	}
	if snapshotAt.IsZero() {
		t.Fatal("eviction callback did not receive the heartbeat snapshot time")
	}
}
