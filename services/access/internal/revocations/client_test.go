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

func TestFreshRejectsAClockRollback(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	client := newTestClient(t, http.NotFoundHandler(), &fakeFence{
		seq:      1,
		syncedAt: now,
	}, &fakeApplier{}, now)

	if !client.Fresh(now) {
		t.Fatal("a freshly synced cursor was not fresh")
	}
	if client.Fresh(now.Add(-time.Second)) {
		t.Fatal("a clock rollback made an unverifiable cursor look fresh")
	}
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

	// The next poll re-reads a bounded overlap behind the cursor so a
	// late-committed lower sequence cannot be skipped. The fence and the close
	// are idempotent, so replaying the same two sessions is harmless.
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if fence.seq != 2 {
		t.Fatalf("cursor = %d after an overlapping poll", fence.seq)
	}
	if len(applier.ended) < 2 {
		t.Fatalf("overlap poll dropped known sessions: %+v", applier.ended)
	}
	for _, ended := range applier.ended {
		if ended != "session-a" && ended != "session-b" {
			t.Fatalf("overlap poll closed an unexpected session %q", ended)
		}
	}
}

// A lower sequence that commits after a higher one was already observed must
// still be fenced on the next overlapping poll.
func TestOverlapAppliesALateCommittedLowerSequence(t *testing.T) {
	now := time.Now().UTC()
	fence := &fakeFence{seq: 11}
	applier := &fakeApplier{}
	client := newTestClient(t, pageHandler(t, map[int64][]store.RevocationEntry{
		0: {{Seq: 10, Kind: "session_revoked", TargetID: "late-session", MinRevision: 4}},
	}), fence, applier, now)
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(fence.fenced) != 1 || len(fence.fenced[0]) != 1 || fence.fenced[0][0].TargetID != "late-session" {
		t.Fatalf("late lower sequence was skipped: %+v", fence.fenced)
	}
	if len(applier.ended) != 1 || applier.ended[0] != "late-session" {
		t.Fatalf("late session was not closed: %+v", applier.ended)
	}
}

// An unknown kind must not wedge the cursor and expire freshness fleet-wide.
func TestUnknownKindDoesNotWedgeTheCursor(t *testing.T) {
	now := time.Now().UTC()
	fence := &fakeFence{}
	applier := &fakeApplier{}
	client := newTestClient(t, pageHandler(t, map[int64][]store.RevocationEntry{
		0: {
			{Seq: 1, Kind: "session_revoked", TargetID: "session-a", MinRevision: 1},
			{Seq: 2, Kind: "future_kind", TargetID: "unknown", MinRevision: 1},
		},
	}), fence, applier, now)
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if fence.seq != 2 || !client.Fresh(now) {
		t.Fatalf("unknown kind wedged the cursor: seq=%d fresh=%v", fence.seq, client.Fresh(now))
	}
	if len(applier.ended) != 1 || applier.ended[0] != "session-a" {
		t.Fatalf("closed = %+v", applier.ended)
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
	applier = &fakeApplier{err: errors.New("relay unavailable")}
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

type fakeCommandApplier struct {
	removed []string
	revoked []string
}

func (f *fakeCommandApplier) RemoveHostFromLog(_ context.Context, hostID, _ string, _ json.RawMessage) error {
	f.removed = append(f.removed, hostID)
	return nil
}

func (f *fakeCommandApplier) RevokeDeviceFromLog(_ context.Context, _, _, deviceID string) error {
	f.revoked = append(f.revoked, deviceID)
	return nil
}

func TestSyncAppliesHostRemovedAndDeviceRevokedAndSkipsOverlapRetrigger(t *testing.T) {
	entries := []map[string]any{
		{
			"seq": 10, "kind": "host_removed", "targetId": "host-1",
			"payload": map[string]any{"operationId": "op-1", "target": map[string]any{"hostId": "host-1"}},
		},
		{
			"seq": 11, "kind": "device_revoked", "targetId": "dev-1",
			"payload": map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "dev-1"},
		},
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": entries, "next": 11})
	}))
	defer server.Close()

	fence := &fakeFence{}
	applier := &fakeApplier{}
	cmds := &fakeCommandApplier{}
	triggered := 0

	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
	}, fence, applier, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(cmds, func() { triggered++ })

	// First sync observes seq 10 and 11 (> durable cursor 0): onApplied fires once.
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("first sync: %v", err)
	}
	if fence.seq != 11 || len(cmds.removed) != 1 || len(cmds.revoked) != 1 || triggered != 1 {
		t.Fatalf("after first sync: seq=%d removed=%v revoked=%v triggered=%d", fence.seq, cmds.removed, cmds.revoked, triggered)
	}

	// Second sync re-reads overlap (since-100 = 0), sees only seq <= 11: onApplied must NOT fire again.
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("second sync: %v", err)
	}
	if triggered != 1 {
		t.Fatalf("overlap re-triggered onApplied: triggered=%d, want 1", triggered)
	}
}

func TestRunAndCommandErrors(t *testing.T) {
	synced := make(chan struct{}, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{
			"entries": []map[string]any{
				{"seq": 1, "kind": "host_removed", "targetId": "h1", "payload": map[string]any{"operationId": "op-1"}},
				{"seq": 2, "kind": "device_revoked", "targetId": "d1", "payload": map[string]any{"workspaceId": "ws-1", "hostId": "h1", "deviceId": "d1"}},
				{"seq": 3, "kind": "unknown_kind", "targetId": "u1"},
			},
			"next": 3,
		})
		select {
		case synced <- struct{}{}:
		default:
		}
	}))
	defer server.Close()

	var nilClient *Client
	nilClient.SetCommandApplier(nil, nil)

	fence := &fakeFence{}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a", Interval: time.Hour,
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(&fakeCommandApplier{}, nil)

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		client.Run(ctx)
		close(done)
	}()
	select {
	case <-synced:
	case <-time.After(2 * time.Second):
		t.Fatal("Run did not execute initial sync")
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		fence.mu.Lock()
		seq := fence.seq
		fence.mu.Unlock()
		if seq == 3 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	cancel()
	<-done
	fence.mu.Lock()
	seq := fence.seq
	fence.mu.Unlock()
	if seq != 3 {
		t.Fatalf("cursor after Run = %d, want 3", seq)
	}
}

func gapPageHandler(t *testing.T, body map[string]any) *httptest.Server {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(body)
	}))
	t.Cleanup(server.Close)
	return server
}

// TestSyncRefusesAPageCompactedPastTheCursor covers B1: a Central watermark at
// or above the durable cursor proves a permanent revocation was purged before
// this node applied it. The page must not advance the cursor or freshness, so
// Fresh expires and the node fails closed instead of admitting a removed Host.
func TestSyncRefusesAPageCompactedPastTheCursor(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	server := gapPageHandler(t, map[string]any{
		"entries": []map[string]any{
			{"seq": 15, "kind": "host_removed", "targetId": "host-1", "payload": map[string]any{"operationId": "op-1"}},
		},
		"next": 15, "compactedThrough": 12,
	})
	fence := &fakeFence{seq: 10, syncedAt: now}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(&fakeCommandApplier{}, nil)
	if err := client.Sync(context.Background()); !errors.Is(err, ErrRevocationGap) {
		t.Fatalf("compacted page error = %v, want %v", err, ErrRevocationGap)
	}
	fence.mu.Lock()
	seq, syncedAt, advances := fence.seq, fence.syncedAt, len(fence.advances)
	fence.mu.Unlock()
	if seq != 10 || !syncedAt.Equal(now) || advances != 0 {
		t.Fatalf("refused page advanced state: seq=%d syncedAt=%s advances=%d", seq, syncedAt, advances)
	}
	if client.Fresh(now.Add(DefaultFreshWindow + time.Second)) {
		t.Fatal("a refused compaction gap still reported a fresh fence")
	}
}

// TestSyncAcceptsALegalSequenceHoleWhenNotCompacted covers H3: PostgreSQL
// bigserial rollbacks and environment filtering can leave unused sequence IDs
// while compactedThrough <= since. A legal hole must not wedge the node.
func TestSyncAcceptsALegalSequenceHoleWhenNotCompacted(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	server := gapPageHandler(t, map[string]any{
		"entries": []map[string]any{
			{"seq": 15, "kind": "session_revoked", "targetId": "session-a", "minRevision": 1},
		},
		"next": 15, "compactedThrough": 10,
	})
	fence := &fakeFence{seq: 10, syncedAt: now}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("legal sequence hole error = %v, want nil", err)
	}
	fence.mu.Lock()
	seq, advances := fence.seq, len(fence.advances)
	fence.mu.Unlock()
	if seq != 15 || advances != 1 {
		t.Fatalf("cursor did not advance across legal hole: seq=%d advances=%d", seq, advances)
	}
	if !client.Fresh(now.Add(time.Second)) {
		t.Fatal("synced node after legal sequence hole should stay fresh")
	}
}

// TestSyncRefusesMalformedCommandPayloads covers M3: malformed host_removed or
// device_revoked payloads must fail the page instead of advancing past them.
func TestSyncRefusesMalformedCommandPayloads(t *testing.T) {
	for _, kind := range []string{"host_removed", "device_revoked"} {
		t.Run(kind, func(t *testing.T) {
			now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
			server := gapPageHandler(t, map[string]any{
				"entries": []map[string]any{
					{"seq": 1, "kind": kind, "targetId": "target", "payload": "not-an-object"},
				},
				"next": 1,
			})
			fence := &fakeFence{}
			client, err := New(context.Background(), Config{
				BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
				Now: func() time.Time { return now }, HTTP: server.Client(),
			}, fence, &fakeApplier{}, nil)
			if err != nil {
				t.Fatal(err)
			}
			client.SetCommandApplier(&fakeCommandApplier{}, nil)
			if err := client.Sync(context.Background()); err == nil {
				t.Fatalf("%s malformed payload succeeded, want error", kind)
			}
			fence.mu.Lock()
			advances := len(fence.advances)
			fence.mu.Unlock()
			if advances != 0 {
				t.Fatalf("%s malformed payload advanced cursor %d times", kind, advances)
			}
		})
	}
}

// TestSyncRefusesAnUnenforcedCommandWithoutACommandApplier covers M4: no
// applier means the removal or revocation can never be enforced, so the page
// must fail instead of advancing the cursor past it.
func TestSyncRefusesAnUnenforcedCommandWithoutACommandApplier(t *testing.T) {
	for _, test := range []struct {
		kind    string
		payload map[string]any
	}{
		{"host_removed", map[string]any{"operationId": "op-1"}},
		{"device_revoked", map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "device-1"}},
	} {
		t.Run(test.kind, func(t *testing.T) {
			server := gapPageHandler(t, map[string]any{
				"entries": []map[string]any{
					{"seq": 1, "kind": test.kind, "targetId": "target", "payload": test.payload},
				},
				"next": 1,
			})
			fence := &fakeFence{}
			client, err := New(context.Background(), Config{
				BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
			}, fence, &fakeApplier{}, nil)
			if err != nil {
				t.Fatal(err)
			}
			if err := client.Sync(context.Background()); !errors.Is(err, ErrUnavailable) {
				t.Fatalf("missing command applier error = %v, want %v", err, ErrUnavailable)
			}
			fence.mu.Lock()
			seq, advances := fence.seq, len(fence.advances)
			fence.mu.Unlock()
			if seq != 0 || advances != 0 {
				t.Fatalf("unenforced command advanced the cursor: seq=%d advances=%d", seq, advances)
			}
		})
	}
}

// TestFreshAndRunAreSafeOnNilAndCancelledState covers the disabled-client
// guards used at startup and during shutdown.
func TestFreshAndRunAreSafeOnNilAndCancelledState(t *testing.T) {
	var nilClient *Client
	if nilClient.Fresh(time.Now()) {
		t.Fatal("nil client reported a fresh cursor")
	}
	client := newTestClient(t, http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}), &fakeFence{}, &fakeApplier{}, time.Now())
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	client.Run(ctx)
}
