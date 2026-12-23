package revocations

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
)

// TestSyncSkipsEveryAlreadyAppliedCommandKindInsideOverlap covers the ledger
// fast-path for host_removed, device_revoked and device_cleared entries that are
// re-read inside the overlap window: the command is not applied twice, yet a
// newly observed sequence still reports new work.
func TestSyncSkipsEveryAlreadyAppliedCommandKindInsideOverlap(t *testing.T) {
	entries := []map[string]any{
		{"seq": 5, "kind": "host_removed", "targetId": "host-1",
			"payload": map[string]any{"operationId": "op-1", "target": map[string]any{"hostId": "host-1"}}},
		{"seq": 6, "kind": "device_revoked", "targetId": "device-1",
			"payload": map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "device-1"}},
		{"seq": 7, "kind": "device_cleared", "targetId": "device-1",
			"payload": map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "device-1"}},
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": entries, "next": 7})
	}))
	defer server.Close()

	// The durable ledger already records every sequence, and the cursor is
	// below them so each skipped entry counts as newly observed work.
	fence := &fakeFence{seq: 4, commands: map[int64]bool{5: true, 6: true, 7: true}}
	applier := &fakeApplier{}
	commands := &fakeCommandApplier{}
	applied := 0
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
	}, fence, applier, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(commands, func() { applied++ })
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("sync: %v", err)
	}
	if len(commands.removed) != 0 || len(commands.revoked) != 0 || len(commands.cleared) != 0 {
		t.Fatalf("applied already-recorded commands: %+v", commands)
	}
	if applied != 1 {
		t.Fatalf("onApplied count = %d, want 1", applied)
	}
	if fence.seq != 7 {
		t.Fatalf("cursor = %d, want 7", fence.seq)
	}
}
