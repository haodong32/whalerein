package revocations

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestRealStoreEmptyCursorCompactionGapStaysClosed proves the cursor-zero gap
// on the durable storage boundary. A node whose last successful sync proved an
// empty revocation log current keeps cursor 0, but it can already hold admitted
// Device sessions and grants. Once Central purges revocations and reports
// compactedThrough above 0, that node lost entries it never applied: sync must
// fail closed, clear durable freshness, and keep failing closed across a
// restart instead of re-bootstrapping the zero cursor as a brand-new node.
func TestRealStoreEmptyCursorCompactionGapStaysClosed(t *testing.T) {
	ctx := context.Background()
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	data, db := storetest.NewSQLite(t)

	// Live local state that a purged revocation can still target.
	permission := store.DeviceSession{
		ID: "session-a", WorkspaceID: "workspace", RegionID: "region", DeviceID: "device",
		KeyFingerprint: "key", AuthorityRevision: "revision",
		CredentialHash: bytes.Repeat([]byte{1}, 32), ProofPublicKey: bytes.Repeat([]byte{2}, 32),
		Revision: 3, ExpiresAt: now.Add(time.Minute),
	}
	if err := data.AdmitDeviceSession(ctx, permission, now); err != nil {
		t.Fatal(err)
	}
	// A successful sync of the empty log records cursor 0 as proven current.
	if err := data.AdvanceRevocationCursor(ctx, 0, now); err != nil {
		t.Fatal(err)
	}

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{
			"entries": []map[string]any{}, "next": 0, "compactedThrough": 12,
		})
	}))
	t.Cleanup(server.Close)
	newClient := func(fence Fence) *Client {
		t.Helper()
		client, err := New(ctx, Config{
			BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
			Now: func() time.Time { return now }, HTTP: server.Client(),
		}, fence, &fakeApplier{}, nil)
		if err != nil {
			t.Fatalf("revocation client: %v", err)
		}
		return client
	}

	client := newClient(data)
	if err := client.Sync(ctx); !errors.Is(err, ErrRevocationGap) {
		t.Fatalf("compacted empty-cursor sync error = %v, want %v", err, ErrRevocationGap)
	}
	if client.Fresh(now.Add(time.Second)) {
		t.Fatal("a zero-cursor compaction gap left the real store fresh")
	}
	seq, syncedAt, err := data.RevocationCursor(ctx)
	if err != nil || seq != 0 || syncedAt.UnixMilli() != 0 {
		t.Fatalf("after refused gap: cursor = %d at %v err=%v, want seq 0 with cleared freshness", seq, syncedAt, err)
	}
	// The missed revocation never fenced the live session; fail-closed
	// freshness is what keeps the node from admitting it under stale authority.
	if _, err := data.ActiveDeviceSession(ctx, "session-a", now); err != nil {
		t.Fatalf("locally live session after gap = %v", err)
	}

	// Restart against the same durable database: the node must remain closed
	// rather than treating cursor 0 as an uninitialized database.
	data.Close()
	reopened := db.Open(t)
	defer reopened.Close()
	restarted := newClient(reopened)
	if err := restarted.Sync(ctx); !errors.Is(err, ErrRevocationGap) {
		t.Fatalf("compacted poll after restart error = %v, want %v", err, ErrRevocationGap)
	}
	if restarted.Fresh(now.Add(time.Second)) {
		t.Fatal("a restarted node re-freshened a gapped zero cursor")
	}
}
