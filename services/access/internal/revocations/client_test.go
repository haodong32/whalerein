package revocations

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strconv"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeFence struct {
	mu       sync.Mutex
	seq      int64
	syncedAt time.Time
	fenced   [][]store.RevocationEntry
	advances []int64
	failWith error
}

func (f *fakeFence) RevocationCursor(context.Context) (int64, time.Time, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.seq, f.syncedAt, nil
}

func (f *fakeFence) FenceRevocations(_ context.Context, entries []store.RevocationEntry) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return f.failWith
	}
	f.fenced = append(f.fenced, entries)
	return nil
}

func (f *fakeFence) AdvanceRevocationCursor(_ context.Context, seq int64, at time.Time) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return f.failWith
	}
	f.seq, f.syncedAt = seq, at
	f.advances = append(f.advances, seq)
	return nil
}

type fakeApplier struct {
	ended []string
	err   error
}

func (f *fakeApplier) EndRevokedSession(_ context.Context, sessionID string, _ int64) error {
	f.ended = append(f.ended, sessionID)
	return f.err
}

func newTestClient(t *testing.T, handler http.Handler, fence *fakeFence, applier *fakeApplier, now time.Time) *Client {
	t.Helper()
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, applier, nil)
	if err != nil {
		t.Fatal(err)
	}
	return client
}

func pageHandler(t *testing.T, pages map[int64][]store.RevocationEntry) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Get("Authorization"); got != "Bearer node-token" {
			t.Errorf("authorization = %q", got)
		}
		if got := r.URL.Query().Get("nodeId"); got != "node-a" {
			t.Errorf("nodeId = %q", got)
		}
		since, err := strconv.ParseInt(r.URL.Query().Get("since"), 10, 64)
		if err != nil {
			t.Errorf("since = %v", err)
		}
		entries := pages[since]
		next := since
		if len(entries) > 0 {
			next = entries[len(entries)-1].Seq
		}
		body := map[string]any{"entries": entries, "next": next}
		_ = json.NewEncoder(w).Encode(body)
	})
}

func TestSyncFencesBeforeClosingAndAdvancesTheCursor(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	fence := &fakeFence{}
	applier := &fakeApplier{}
	client := newTestClient(t, pageHandler(t, map[int64][]store.RevocationEntry{
		0: {
			{Seq: 1, Kind: "session_revoked", TargetID: "session-a", MinRevision: 2},
			{Seq: 2, Kind: "session_revoked", TargetID: "session-b", MinRevision: 3},
		},
	}), fence, applier, now)

	if client.Fresh(now) {
		t.Fatal("an unsynced node reported a fresh cursor")
	}
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(fence.fenced) != 1 || len(fence.fenced[0]) != 2 {
		t.Fatalf("fenced = %+v", fence.fenced)
	}
	if len(applier.ended) != 2 || applier.ended[0] != "session-a" || applier.ended[1] != "session-b" {
		t.Fatalf("closed = %+v", applier.ended)
	}
	if fence.seq != 2 || fence.syncedAt != now {
		t.Fatalf("cursor = %d at %v", fence.seq, fence.syncedAt)
	}
	if !client.Fresh(now) {
		t.Fatal("a synced node was not fresh")
	}
	if client.Fresh(now.Add(DefaultFreshWindow + time.Second)) {
		t.Fatal("a stale cursor stayed fresh")
	}

	// The next poll starts from the persisted cursor and applies nothing new.
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(fence.fenced) != 1 || len(applier.ended) != 2 {
		t.Fatal("an empty page replayed the previous one")
	}
}

func TestSyncKeepsTheCursorWhenTheFenceOrCloseFails(t *testing.T) {
	now := time.Now().UTC()
	entry := store.RevocationEntry{Seq: 5, Kind: "session_revoked", TargetID: "session-a", MinRevision: 1}

	fence := &fakeFence{failWith: errors.New("disk full")}
	applier := &fakeApplier{}
	if err := newTestClient(t, pageHandler(t, map[int64][]store.RevocationEntry{0: {entry}}), fence, applier, now).
		Sync(context.Background()); err == nil {
		t.Fatal("a failed fence reported success")
	}
	if fence.seq != 0 || len(applier.ended) != 0 {
		t.Fatal("a failed fence advanced the cursor or closed connections")
	}

	fence = &fakeFence{}
	applier = &fakeApplier{err: errors.New("broker unavailable")}
	if err := newTestClient(t, pageHandler(t, map[int64][]store.RevocationEntry{0: {entry}}), fence, applier, now).
		Sync(context.Background()); err == nil {
		t.Fatal("a failed close reported success")
	}
	if len(fence.fenced) != 1 || fence.seq != 0 {
		t.Fatal("the fence did not commit, or the cursor advanced before the close")
	}

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer server.Close()
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a", Now: func() time.Time { return now },
	}, &fakeFence{}, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); err == nil {
		t.Fatal("an unavailable endpoint reported success")
	}
}

func TestSyncRejectsABackwardsCursor(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": []any{}, "next": -1})
	}))
	defer server.Close()
	fence := &fakeFence{seq: 5}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); err == nil {
		t.Fatal("a backwards cursor was accepted")
	}
}

func TestNewRequiresTheChannelConfiguration(t *testing.T) {
	if _, err := New(context.Background(), Config{}, &fakeFence{}, nil, nil); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("unconfigured client = %v", err)
	}
	if _, err := New(context.Background(), Config{BaseURL: "https://x", Token: "t", NodeID: "n"}, nil, nil, nil); err == nil {
		t.Fatal("a client without a fence was accepted")
	}
}
