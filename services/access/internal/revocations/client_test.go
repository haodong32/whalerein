package revocations

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sort"
	"strconv"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeFence struct {
	mu          sync.Mutex
	seq         int64
	syncedAt    time.Time
	everSynced  bool
	fenced      [][]store.RevocationEntry
	advances    []int64
	progress    []int64
	invalidated int
	failWith    error
	commands    map[int64]bool
	failMark    error
}

func (f *fakeFence) RevocationCursor(context.Context) (int64, time.Time, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.seq, f.syncedAt, nil
}

// RevocationEverSynced mirrors the durable store latch: a fixture with a
// proven-current timestamp has synced, and the latch survives invalidation.
func (f *fakeFence) RevocationEverSynced(context.Context) (bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return false, f.failWith
	}
	return f.everSynced || !f.syncedAt.IsZero(), nil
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
	f.everSynced = true
	f.advances = append(f.advances, seq)
	return nil
}

func (f *fakeFence) AdvanceRevocationCursorProgress(_ context.Context, seq int64) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return f.failWith
	}
	if seq > f.seq {
		f.seq = seq
	}
	f.syncedAt = time.Time{}
	f.progress = append(f.progress, seq)
	return nil
}

func (f *fakeFence) InvalidateRevocationFreshness(context.Context) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return f.failWith
	}
	if !f.syncedAt.IsZero() {
		f.everSynced = true
	}
	f.syncedAt = time.Time{}
	f.invalidated++
	return nil
}

func (f *fakeFence) AppliedCommandSequences(_ context.Context, keepFrom int64) ([]int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return nil, f.failWith
	}
	out := make([]int64, 0, len(f.commands))
	for seq := range f.commands {
		if seq < keepFrom {
			delete(f.commands, seq)
			continue
		}
		out = append(out, seq)
	}
	sort.Slice(out, func(i, j int) bool { return out[i] < out[j] })
	return out, nil
}

func (f *fakeFence) MarkCommandSequence(_ context.Context, seq int64) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failWith != nil {
		return f.failWith
	}
	if f.failMark != nil {
		return f.failMark
	}
	if f.commands == nil {
		f.commands = map[int64]bool{}
	}
	f.commands[seq] = true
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
	cleared []string
	events  []string
	fenced  map[string]bool
}

func (f *fakeCommandApplier) RemoveHostFromLog(_ context.Context, hostID, _ string, _ json.RawMessage) error {
	f.removed = append(f.removed, hostID)
	f.events = append(f.events, "removed:"+hostID)
	return nil
}

func (f *fakeCommandApplier) RevokeDeviceFromLog(_ context.Context, _, _, deviceID string) error {
	f.revoked = append(f.revoked, deviceID)
	f.events = append(f.events, "revoked:"+deviceID)
	if f.fenced == nil {
		f.fenced = map[string]bool{}
	}
	f.fenced[deviceID] = true
	return nil
}

func (f *fakeCommandApplier) ClearDeviceRevocationFromLog(_ context.Context, _, _, deviceID string, _ int64) error {
	f.cleared = append(f.cleared, deviceID)
	f.events = append(f.events, "cleared:"+deviceID)
	delete(f.fenced, deviceID)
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

// A page ordered device_revoked then device_cleared must apply both in order:
// rotation clears the tombstone the revocation just recorded before the cursor
// advances, so a subsequent pairing is not fenced by a stale entry.
func TestSyncAppliesDeviceRevokedThenDeviceClearedInOrderAndAdvancesCursor(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	entries := []map[string]any{
		{
			"seq": 1, "kind": "device_revoked", "targetId": "dev-1",
			"payload": map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "dev-1"},
		},
		{
			"seq": 2, "kind": "device_cleared", "targetId": "dev-1",
			"payload": map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "dev-1"},
		},
	}
	server := gapPageHandler(t, map[string]any{"entries": entries, "next": 2})
	fence := &fakeFence{}
	cmds := &fakeCommandApplier{}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(cmds, nil)
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("sync: %v", err)
	}
	if len(cmds.events) != 2 || cmds.events[0] != "revoked:dev-1" || cmds.events[1] != "cleared:dev-1" {
		t.Fatalf("command order = %v, want revoked then cleared", cmds.events)
	}
	if cmds.fenced["dev-1"] {
		t.Fatal("device_revoked then device_cleared left the Device fence installed")
	}
	if fence.seq != 2 || !client.Fresh(now) {
		t.Fatalf("cursor = %d fresh=%v, want 2 and fresh", fence.seq, client.Fresh(now))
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
// this node applied it. The page must not advance the cursor, and it must clear
// freshness immediately so the node fails closed right away instead of
// admitting a removed Host for the rest of the freshness window.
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
	seq, syncedAt, advances, invalidated := fence.seq, fence.syncedAt, len(fence.advances), fence.invalidated
	fence.mu.Unlock()
	if seq != 10 || syncedAt.UnixMilli() > 0 || advances != 0 || invalidated != 1 {
		t.Fatalf("refused page changed state: seq=%d syncedAt=%s advances=%d invalidated=%d", seq, syncedAt, advances, invalidated)
	}
	if client.Fresh(now.Add(time.Second)) {
		t.Fatal("a compaction gap left the fence fresh immediately after detection")
	}
	if client.Fresh(now.Add(DefaultFreshWindow + time.Second)) {
		t.Fatal("a refused compaction gap still reported a fresh fence")
	}
}

// TestSyncRefusesCompactionAfterAnEmptyCursorWasProven covers the cursor-zero
// gap: a node that previously proved cursor 0 current (the log was empty) can
// still hold live grants and sessions. If Central later purges revocations and
// reports compactedThrough above that still-zero cursor, the node lost those
// entries even though the durable cursor is 0. The zero cursor must not waive
// the gap, and the durable "ever synced" latch must keep the node closed on
// later syncs too.
func TestSyncRefusesCompactionAfterAnEmptyCursorWasProven(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	server := gapPageHandler(t, map[string]any{
		"entries": []map[string]any{}, "next": 0, "compactedThrough": 12,
	})
	fence := &fakeFence{seq: 0, syncedAt: now}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); !errors.Is(err, ErrRevocationGap) {
		t.Fatalf("compacted page with a previously synced zero cursor: err = %v, want %v", err, ErrRevocationGap)
	}
	fence.mu.Lock()
	seq, syncedAt, advances, invalidated := fence.seq, fence.syncedAt, len(fence.advances), fence.invalidated
	fence.mu.Unlock()
	if seq != 0 || syncedAt.UnixMilli() > 0 || advances != 0 || invalidated != 1 {
		t.Fatalf("refused zero-cursor page changed state: seq=%d syncedAt=%s advances=%d invalidated=%d",
			seq, syncedAt, advances, invalidated)
	}
	if client.Fresh(now.Add(time.Second)) {
		t.Fatal("a zero-cursor compaction gap left the fence fresh")
	}
	// A later poll must keep failing closed rather than reclassifying the
	// zero cursor as a brand-new node and bootstrapping past the gap.
	if err := client.Sync(context.Background()); !errors.Is(err, ErrRevocationGap) {
		t.Fatalf("second compacted poll error = %v, want %v", err, ErrRevocationGap)
	}
	if client.Fresh(now.Add(time.Second)) {
		t.Fatal("a later poll re-freshened a gapped zero cursor")
	}
}

// TestSyncBootstrapsAFreshNodePastCompaction is the positive control for the
// crash-repair path: a database that never proved a cursor (no durable state
// can be admitted before a fresh sync) baselines itself at the compaction
// watermark instead of wedging forever, while still applying retained entries.
func TestSyncBootstrapsAFreshNodePastCompaction(t *testing.T) {
	for _, test := range []struct {
		name       string
		entries    []map[string]any
		wantSeq    int64
		wantFenced int
	}{
		{
			name:    "empty retained tail anchors at the watermark",
			entries: []map[string]any{},
			wantSeq: 12,
		},
		{
			name: "retained entries past the watermark are still applied",
			entries: []map[string]any{
				{"seq": 13, "kind": "session_revoked", "targetId": "session-a", "minRevision": 1},
			},
			wantSeq:    13,
			wantFenced: 1,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
			next := int64(0)
			if len(test.entries) > 0 {
				next = 13
			}
			server := gapPageHandler(t, map[string]any{
				"entries": test.entries, "next": next, "compactedThrough": 12,
			})
			fence := &fakeFence{}
			client, err := New(context.Background(), Config{
				BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
				Now: func() time.Time { return now }, HTTP: server.Client(),
			}, fence, &fakeApplier{}, nil)
			if err != nil {
				t.Fatal(err)
			}
			if err := client.Sync(context.Background()); err != nil {
				t.Fatalf("fresh node bootstrap error = %v, want nil", err)
			}
			fence.mu.Lock()
			seq, advances, fenced := fence.seq, len(fence.advances), 0
			for _, batch := range fence.fenced {
				fenced += len(batch)
			}
			fence.mu.Unlock()
			if seq != test.wantSeq || advances != 1 || fenced != test.wantFenced {
				t.Fatalf("fresh bootstrap: seq=%d advances=%d fenced=%d, want seq=%d advances=1 fenced=%d",
					seq, advances, fenced, test.wantSeq, test.wantFenced)
			}
			if !client.Fresh(now.Add(time.Second)) {
				t.Fatal("fresh node bootstrap did not become fresh")
			}
		})
	}
}

// revocationPageEntries builds count session_revoked entries starting at start.
func revocationPageEntries(start, count int64) []store.RevocationEntry {
	entries := make([]store.RevocationEntry, 0, count)
	for i := int64(1); i <= count; i++ {
		seq := start + i
		entries = append(entries, store.RevocationEntry{
			Seq: seq, Kind: "session_revoked", TargetID: "session-" + strconv.FormatInt(seq, 10), MinRevision: 1,
		})
	}
	return entries
}

// Freshness must not be declared while a full page leaves more entries due; it
// is restored only when a later page completes the drain.
func TestMultiPageSyncDeclaresFreshnessOnlyAfterCompleteDrain(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	fence := &fakeFence{seq: 0, syncedAt: now}
	applier := &fakeApplier{}
	var client *Client
	midDrainFresh := false

	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		since, _ := strconv.ParseInt(r.URL.Query().Get("since"), 10, 64)
		switch since {
		case 0:
			_ = json.NewEncoder(w).Encode(map[string]any{
				"entries": revocationPageEntries(0, pageSize), "next": pageSize, "compactedThrough": 0,
			})
		case pageSize:
			midDrainFresh = client.Fresh(now)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"entries": revocationPageEntries(pageSize, 3), "next": pageSize + 3, "compactedThrough": 0,
			})
		default:
			w.WriteHeader(http.StatusInternalServerError)
		}
	})
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	var err error
	client, err = New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, applier, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if midDrainFresh {
		t.Fatal("freshness was declared while a full page left more entries due")
	}
	if !client.Fresh(now) {
		t.Fatal("a fully drained multi-page sync did not declare freshness")
	}
	fence.mu.Lock()
	seq, syncedAt, advances, progress := fence.seq, fence.syncedAt, append([]int64(nil), fence.advances...), append([]int64(nil), fence.progress...)
	fence.mu.Unlock()
	if seq != pageSize+3 || !syncedAt.Equal(now) {
		t.Fatalf("cursor = %d at %v, want %d at %v", seq, syncedAt, pageSize+3, now)
	}
	if len(progress) != 1 || progress[0] != pageSize {
		t.Fatalf("partial-drain progress = %v, want [%d]", progress, pageSize)
	}
	if len(advances) != 1 || advances[0] != pageSize+3 {
		t.Fatalf("complete-drain advances = %v, want [%d]", advances, pageSize+3)
	}
	if got := len(applier.ended); got != int(pageSize+3) {
		t.Fatalf("revoked sessions closed = %d, want %d", got, pageSize+3)
	}
}

// If page 2 fails after page 1 already advanced the cursor, freshness must be
// stale: the cursor is not proven to cover the whole log. Cursor progress from
// page 1 is retained so the next sync can continue.
func TestSyncClearsFreshnessWhenALaterPageFails(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	fence := &fakeFence{seq: 0, syncedAt: now}
	applier := &fakeApplier{}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		since, _ := strconv.ParseInt(r.URL.Query().Get("since"), 10, 64)
		if since == 0 {
			_ = json.NewEncoder(w).Encode(map[string]any{
				"entries": revocationPageEntries(0, pageSize), "next": pageSize, "compactedThrough": 0,
			})
			return
		}
		w.WriteHeader(http.StatusInternalServerError)
	}))
	t.Cleanup(server.Close)
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, applier, nil)
	if err != nil {
		t.Fatal(err)
	}
	if !client.Fresh(now) {
		t.Fatal("test fixture did not start fresh")
	}
	if err := client.Sync(context.Background()); err == nil {
		t.Fatal("a failed page 2 reported a complete drain")
	}
	fence.mu.Lock()
	seq, syncedAt, advances, progress := fence.seq, fence.syncedAt, len(fence.advances), append([]int64(nil), fence.progress...)
	fence.mu.Unlock()
	if seq != pageSize || syncedAt.UnixMilli() > 0 {
		t.Fatalf("cursor/freshness after page 2 failure = %d at %v", seq, syncedAt)
	}
	if len(progress) != 1 || progress[0] != pageSize || advances != 0 {
		t.Fatalf("progress = %v advances = %d, want page 1 progress only", progress, advances)
	}
	if client.Fresh(now.Add(time.Second)) {
		t.Fatal("freshness remained true after page 2 failed with the log not drained")
	}
	if got := len(applier.ended); got != int(pageSize) {
		t.Fatalf("revoked sessions closed = %d, want %d", got, pageSize)
	}
}

// When the per-sync page bound stops a still-incomplete drain, the cursor
// progress is durable but Fresh stays false until a later sync drains the rest.
func TestSyncClearsFreshnessWhenMaxPagesStopMidDrain(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	const maxPagesPerSync = 16
	const total = int64(maxPagesPerSync) * pageSize
	fence := &fakeFence{seq: 0, syncedAt: now}
	applier := &fakeApplier{}
	var drained atomic.Bool
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		since, _ := strconv.ParseInt(r.URL.Query().Get("since"), 10, 64)
		if drained.Load() {
			_ = json.NewEncoder(w).Encode(map[string]any{
				"entries": []store.RevocationEntry{}, "next": since, "compactedThrough": 0,
			})
			return
		}
		entries := revocationPageEntries(since, pageSize)
		_ = json.NewEncoder(w).Encode(map[string]any{
			"entries": entries, "next": since + pageSize, "compactedThrough": 0,
		})
	}))
	t.Cleanup(server.Close)
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, applier, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("page-bound sync error = %v", err)
	}
	fence.mu.Lock()
	seq, syncedAt, advances, progress := fence.seq, fence.syncedAt, len(fence.advances), len(fence.progress)
	fence.mu.Unlock()
	if seq != total {
		t.Fatalf("cursor = %d after %d pages, want %d", seq, maxPagesPerSync, total)
	}
	if progress != maxPagesPerSync || advances != 0 {
		t.Fatalf("progress calls = %d, complete advances = %d; want %d and 0", progress, advances, maxPagesPerSync)
	}
	if syncedAt.UnixMilli() > 0 {
		t.Fatalf("page-bound stop left durable freshness at %v", syncedAt)
	}
	if client.Fresh(now.Add(time.Second)) {
		t.Fatal("freshness remained true after the page bound stopped a mid-drain sync")
	}

	// A later sync that reaches a short page declares freshness only then.
	drained.Store(true)
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("draining sync error = %v", err)
	}
	if !client.Fresh(now) {
		t.Fatal("a completed drain did not restore freshness")
	}
	fence.mu.Lock()
	advances = len(fence.advances)
	fence.mu.Unlock()
	if advances != 1 {
		t.Fatalf("complete-drain advances after recovery = %d, want 1", advances)
	}
}

// New must not seed freshness from a durable timestamp that a previous gap or
// partial drain cleared; only a subsequent complete sync can make it fresh.
func TestNewDoesNotSeedFreshnessFromAClearedDurableTimestamp(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	fence := &fakeFence{seq: 10, syncedAt: time.UnixMilli(0)}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{
			"entries": []store.RevocationEntry{}, "next": 10, "compactedThrough": 0,
		})
	}))
	t.Cleanup(server.Close)
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if client.Fresh(now) {
		t.Fatal("New seeded freshness from a cleared durable timestamp")
	}
	if err := client.Sync(context.Background()); err != nil {
		t.Fatal(err)
	}
	if !client.Fresh(now) {
		t.Fatal("a complete sync after cleared freshness did not restore it")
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
	for _, kind := range []string{"host_removed", "device_revoked", "device_cleared"} {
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
		{"device_cleared", map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "device-1"}},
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

// A lower sequence that commits after the durable cursor already passed it
// must still be applied once. Once its command is recorded, the next overlap
// re-read must skip it instead of replaying a state-changing command after a
// Host re-add or credential re-pair.
func TestSyncAppliesLateLowerCommandOnceThenSkipsOverlapReplay(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	server := gapPageHandler(t, map[string]any{
		"entries": []map[string]any{
			{
				"seq": 1, "kind": "host_removed", "targetId": "host-1",
				"payload": map[string]any{"operationId": "rm-op-1"},
			},
			{
				"seq": 2, "kind": "device_revoked", "targetId": "device-1",
				"payload": map[string]any{"workspaceId": "ws-1", "hostId": "host-1", "deviceId": "device-1"},
			},
		},
		"next": 2,
	})
	// The durable cursor is already at 2, but the ledger is empty: these are
	// late-committing lower sequences that were never applied.
	fence := &fakeFence{seq: 2, syncedAt: now}
	commands := &fakeCommandApplier{}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(commands, nil)
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("first sync: %v", err)
	}
	if len(commands.events) != 2 || commands.events[0] != "removed:host-1" || commands.events[1] != "revoked:device-1" {
		t.Fatalf("first sync commands = %v, want both late lower commands applied", commands.events)
	}

	// A fresh client models a restart; the durable ledger must still suppress
	// the overlap replay.
	restarted, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	restarted.SetCommandApplier(commands, nil)
	if err := restarted.Sync(context.Background()); err != nil {
		t.Fatalf("overlap sync after restart: %v", err)
	}
	if len(commands.events) != 2 {
		t.Fatalf("overlap sync replayed applied commands: events = %v", commands.events)
	}
	fence.mu.Lock()
	seen := map[int64]bool{}
	for seq := range fence.commands {
		seen[seq] = true
	}
	fence.mu.Unlock()
	if !seen[1] || !seen[2] {
		t.Fatalf("applied command ledger = %v, want sequences 1 and 2", seen)
	}
}

// The ledger is written after the command's mutation succeeds and before the
// cursor advances. If recording fails, the cursor must not advance and a
// retry must replay the command rather than skip it as applied.
func TestSyncReplaysRatherThanSkipsWhenCommandLedgerWriteFails(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	server := gapPageHandler(t, map[string]any{
		"entries": []map[string]any{
			{
				"seq": 5, "kind": "host_removed", "targetId": "host-1",
				"payload": map[string]any{"operationId": "rm-op-1"},
			},
		},
		"next": 5,
	})
	fence := &fakeFence{failMark: errors.New("ledger full")}
	commands := &fakeCommandApplier{}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	client.SetCommandApplier(commands, nil)
	if err := client.Sync(context.Background()); err == nil {
		t.Fatal("a failed command-ledger write reported success")
	}
	fence.mu.Lock()
	seq, recorded := fence.seq, fence.commands[5]
	fence.mu.Unlock()
	if seq != 0 || recorded {
		t.Fatalf("failed ledger write advanced cursor=%d or recorded seq=%v", seq, recorded)
	}
	if len(commands.removed) != 1 {
		t.Fatalf("command was not applied before the ledger write failed: %v", commands.removed)
	}

	// Once the ledger is writable, the retry applies the command again (never
	// skips it), records the sequence, and advances the cursor.
	fence.mu.Lock()
	fence.failMark = nil
	fence.mu.Unlock()
	retry, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	retry.SetCommandApplier(commands, nil)
	if err := retry.Sync(context.Background()); err != nil {
		t.Fatalf("retry sync: %v", err)
	}
	fence.mu.Lock()
	seq, recorded = fence.seq, fence.commands[5]
	fence.mu.Unlock()
	if seq != 5 || !recorded {
		t.Fatalf("retry did not record/advance: seq=%d recorded=%v", seq, recorded)
	}
	if len(commands.removed) != 2 {
		t.Fatalf("retry skipped the unrecorded command: %v", commands.removed)
	}
}

// The client prunes applied command sequences below the current overlap floor.
func TestSyncPrunesAppliedCommandsBelowTheOverlapFloor(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	server := gapPageHandler(t, map[string]any{"entries": []map[string]any{}, "next": 250})
	fence := &fakeFence{seq: 250, syncedAt: now, commands: map[int64]bool{1: true, 2: true, 200: true}}
	client, err := New(context.Background(), Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now }, HTTP: server.Client(),
	}, fence, &fakeApplier{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Sync(context.Background()); err != nil {
		t.Fatalf("sync: %v", err)
	}
	fence.mu.Lock()
	defer fence.mu.Unlock()
	if fence.commands[1] || fence.commands[2] {
		t.Fatalf("commands below the overlap floor were not pruned: %v", fence.commands)
	}
	if !fence.commands[200] {
		t.Fatalf("command inside the overlap window was pruned: %v", fence.commands)
	}
}

// A fresh node that bootstraps past a compaction watermark can still receive
// retained entries below that watermark. Persisting the watermark as cursor
// progress before those retained entries are applied lets a transient page
// failure (or crash) skip them forever: the next poll starts from the raised
// cursor minus the bounded overlap. Revoked sessions from the skipped range
// would stay admitted.
func TestFreshBaselineRecoveryCannotSkipRetainedRevocations(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	const (
		total     = 600
		firstPage = 256
	)
	const watermark int64 = 500
	var failedOnce atomic.Bool
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		since, err := strconv.ParseInt(r.URL.Query().Get("since"), 10, 64)
		if err != nil {
			t.Errorf("since = %v", err)
			return
		}
		// The second page fails once so the first sync stops after applying the
		// first page only. On retry the same server answers normally.
		if since == firstPage && !failedOnce.Swap(true) {
			http.Error(w, "transient storage error", http.StatusServiceUnavailable)
			return
		}
		entries := make([]map[string]any, 0, pageSize)
		for seq := since + 1; seq <= since+pageSize && seq <= total; seq++ {
			entries = append(entries, map[string]any{
				"seq": seq, "kind": "session_revoked",
				"targetId": "session-" + strconv.FormatInt(seq, 10), "minRevision": 1,
			})
		}
		next := since
		if len(entries) > 0 {
			next = since + int64(len(entries))
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"entries": entries, "next": next, "compactedThrough": watermark,
		})
	})
	fence := &fakeFence{}
	applier := &fakeApplier{}
	client := newTestClient(t, handler, fence, applier, now)

	if err := client.Sync(context.Background()); err == nil {
		t.Fatal("first sync unexpectedly succeeded despite the failing second page")
	}
	fence.mu.Lock()
	progressed, syncedAt := fence.seq, fence.syncedAt
	fence.mu.Unlock()
	if progressed > firstPage {
		t.Fatalf("durable cursor progress = %d after applying only seq 1..%d; a later poll can skip retained entries",
			progressed, firstPage)
	}
	if !syncedAt.IsZero() {
		t.Fatalf("failed fresh baseline sync left freshness at %v", syncedAt)
	}

	// Retry the same database after the transient failure.
	retry := newTestClient(t, handler, fence, applier, now)
	if err := retry.Sync(context.Background()); err != nil {
		t.Fatalf("retry sync: %v", err)
	}
	fence.mu.Lock()
	fenced := map[string]bool{}
	for _, batch := range fence.fenced {
		for _, entry := range batch {
			fenced[entry.TargetID] = true
		}
	}
	seq := fence.seq
	fence.mu.Unlock()
	if seq < total {
		t.Fatalf("cursor after full drain = %d, want at least %d", seq, total)
	}
	for i := 1; i <= total; i++ {
		id := "session-" + strconv.Itoa(i)
		if !fenced[id] {
			t.Fatalf("retained revocation %s (seq %d) was skipped after the transient failure", id, i)
		}
	}
}
