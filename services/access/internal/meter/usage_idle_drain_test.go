package meter

import (
	"context"
	"encoding/json"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

// idleUsageCentral is a deterministic Central usage endpoint whose availability
// and recorded payloads the test controls. Every POST is recorded (including
// rejected ones) so tests can assert byte-for-byte replay identity.
type idleUsageCentral struct {
	t        *testing.T
	server   *httptest.Server
	fail     atomic.Bool
	requests atomic.Int32
	mu       sync.Mutex
	payloads []usageReportPayload
}

func newIdleUsageCentral(t *testing.T) *idleUsageCentral {
	t.Helper()
	central := &idleUsageCentral{t: t}
	central.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		central.requests.Add(1)
		var payload usageReportPayload
		if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
			central.t.Errorf("decode report: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		central.mu.Lock()
		central.payloads = append(central.payloads, payload)
		central.mu.Unlock()
		if central.fail.Load() {
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(usageReportResponse{Accepted: len(payload.Samples)})
	}))
	t.Cleanup(central.server.Close)
	return central
}

func (c *idleUsageCentral) recorded() []usageReportPayload {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]usageReportPayload(nil), c.payloads...)
}

func newIdleDrainMeter(t *testing.T, baseURL string, sequence *fakeSequenceStore, resolver *fakeResolver) *Meter {
	t.Helper()
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: baseURL, NodeID: "node-1", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	m, err := New(Config{}, resolver, reporter, nil, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	return m
}

// TestIdleRestartSettlesPersistedPendingBatch reproduces the restart after a
// failed usage POST: the frozen pending batch is durable, but the restarted
// process receives no new relay traffic. The periodic report tick with an empty
// in-memory window snapshot must still settle the durable outbox under its
// original (incarnation, seq) identity.
func TestIdleRestartSettlesPersistedPendingBatch(t *testing.T) {
	ctx := context.Background()
	central := newIdleUsageCentral(t)
	central.fail.Store(true)
	sequence := &fakeSequenceStore{incarnation: "abcdef12"}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(ctx, usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(ctx, first)
	if central.requests.Load() != 1 {
		t.Fatalf("precondition: first report requests = %d, want 1", central.requests.Load())
	}
	if sequence.pending == nil || sequence.last != 0 {
		t.Fatalf("precondition: pending=%v last=%d, want pending and last 0", sequence.pending != nil, sequence.last)
	}
	pendingBefore := *sequence.pending

	// Central recovers; Access restarts with a fresh process/meter. No relay
	// traffic follows the restart, only the periodic report tick.
	central.fail.Store(false)
	second := first.Add(60 * time.Second)
	m2 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	m2.now = func() time.Time { return second }
	m2.report(ctx, second)

	if central.requests.Load() != 2 || sequence.pending != nil || sequence.last != pendingBefore.Seq {
		t.Fatalf("idle restart tick did not settle durable pending batch: requests=%d pending=%v last=%d want requests=2 pending=false last=%d",
			central.requests.Load(), sequence.pending != nil, sequence.last, pendingBefore.Seq)
	}
	payloads := central.recorded()
	if len(payloads) != 2 {
		t.Fatalf("recorded payloads = %d, want 2", len(payloads))
	}
	if payloads[1].Seq != pendingBefore.Seq || payloads[1].Incarnation != payloads[0].Incarnation ||
		!reflect.DeepEqual(payloads[1].Samples, payloads[0].Samples) {
		t.Fatalf("replayed payload = %+v, want identical identity and samples to failed payload %+v", payloads[1], payloads[0])
	}
}

// TestIdleRestartRetriesPendingWhileCentralDownThenSettles keeps the durable
// pending batch through repeated idle ticks while Central is still unavailable
// and settles it exactly once, under the same identity, after recovery.
func TestIdleRestartRetriesPendingWhileCentralDownThenSettles(t *testing.T) {
	ctx := context.Background()
	central := newIdleUsageCentral(t)
	central.fail.Store(true)
	sequence := &fakeSequenceStore{incarnation: "abcdef12"}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(ctx, usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(ctx, first)
	if sequence.pending == nil {
		t.Fatal("precondition: failed report did not persist pending usage")
	}

	// Restart while Central is still down: two idle ticks retry without
	// advancing the durable sequence or clearing the outbox.
	m2 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	for tick := 1; tick <= 2; tick++ {
		at := first.Add(time.Duration(tick) * 60 * time.Second)
		m2.now = func() time.Time { return at }
		m2.report(ctx, at)
		if central.requests.Load() != int32(1+tick) {
			t.Fatalf("idle tick %d requests = %d, want %d (retry while Central down)", tick, central.requests.Load(), 1+tick)
		}
		if sequence.pending == nil || sequence.last != 0 {
			t.Fatalf("idle tick %d while Central down: pending=%v last=%d, want pending and last 0", tick, sequence.pending != nil, sequence.last)
		}
	}

	central.fail.Store(false)
	recovered := first.Add(3 * 60 * time.Second)
	m2.now = func() time.Time { return recovered }
	m2.report(ctx, recovered)
	if central.requests.Load() != 4 || sequence.pending != nil || sequence.last != 1 {
		t.Fatalf("idle tick after recovery: requests=%d pending=%v last=%d, want requests=4 pending=false last=1",
			central.requests.Load(), sequence.pending != nil, sequence.last)
	}
	payloads := central.recorded()
	for index := 1; index < len(payloads); index++ {
		if payloads[index].Seq != payloads[0].Seq || payloads[index].Incarnation != payloads[0].Incarnation ||
			!reflect.DeepEqual(payloads[index].Samples, payloads[0].Samples) {
			t.Fatalf("retry %d changed the frozen payload: got %+v, first %+v", index, payloads[index], payloads[0])
		}
	}
}

// TestIdleRestartClearsCommittedPendingWithoutDoubleBooking covers a response
// lost after Central committed sequence 1. The restarted idle process replays
// the same identity, Central deduplicates it, and the durable pending clears
// without booking the bytes twice.
func TestIdleRestartClearsCommittedPendingWithoutDoubleBooking(t *testing.T) {
	ctx := context.Background()
	central := newUsageCentral(t, map[int]bool{0: true})
	sequence := &fakeSequenceStore{incarnation: "abcdef12"}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newRestartMeter(t, central, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(ctx, usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(ctx, first)
	if booked, _, _, _ := central.totals(); booked != 100 {
		t.Fatalf("precondition: Central booked = %d, want 100", booked)
	}
	if sequence.pending == nil || sequence.last != 0 {
		t.Fatalf("precondition: pending=%v last=%d, want pending and last 0", sequence.pending != nil, sequence.last)
	}

	second := first.Add(60 * time.Second)
	m2 := newRestartMeter(t, central, sequence, resolver)
	m2.now = func() time.Time { return second }
	m2.report(ctx, second)

	booked, _, seqs, requests := central.totals()
	if booked != 100 {
		t.Fatalf("booked bytes = %d, want 100 (committed batch must not double-book)", booked)
	}
	if requests != 2 || !reflect.DeepEqual(seqs, []uint64{1, 1}) {
		t.Fatalf("requests=%d seqs=%v, want 2 and [1 1] (idle replay of committed batch)", requests, seqs)
	}
	if sequence.pending != nil || sequence.last != 1 {
		t.Fatalf("durable state after idle replay: pending=%v last=%d, want cleared and last 1", sequence.pending != nil, sequence.last)
	}
}

// TestIdleRestartSettlesThenFreshTrafficReportsNextSequence proves an idle
// restart settles the persisted batch first and normal post-restart traffic is
// then reported under the next sequence without being merged into or lost
// behind the replayed batch.
func TestIdleRestartSettlesThenFreshTrafficReportsNextSequence(t *testing.T) {
	ctx := context.Background()
	central := newIdleUsageCentral(t)
	central.fail.Store(true)
	sequence := &fakeSequenceStore{incarnation: "abcdef12"}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(ctx, usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(ctx, first)
	if sequence.pending == nil {
		t.Fatal("precondition: failed report did not persist pending usage")
	}

	central.fail.Store(false)
	second := first.Add(60 * time.Second)
	m2 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	m2.now = func() time.Time { return second }
	m2.report(ctx, second)
	if central.requests.Load() != 2 || sequence.pending != nil || sequence.last != 1 {
		t.Fatalf("idle tick before fresh traffic: requests=%d pending=%v last=%d, want 2/false/1",
			central.requests.Load(), sequence.pending != nil, sequence.last)
	}

	// Normal traffic resumes after the idle settle.
	m2.handle(ctx, usageEvent("fedcba9876543210", 1, hostSample("host-1", 2, 200, 0, 1)))
	third := second.Add(60 * time.Second)
	m2.now = func() time.Time { return third }
	m2.report(ctx, third)

	if central.requests.Load() != 3 || sequence.pending != nil || sequence.last != 2 {
		t.Fatalf("fresh traffic after idle settle: requests=%d pending=%v last=%d, want 3/false/2",
			central.requests.Load(), sequence.pending != nil, sequence.last)
	}
	payloads := central.recorded()
	if len(payloads) != 3 || payloads[0].Seq != 1 || payloads[1].Seq != 1 || payloads[2].Seq != 2 {
		t.Fatalf("reported sequences = %+v, want failed seq 1, replayed seq 1, fresh seq 2", payloads)
	}
	var booked uint64
	for _, sample := range payloads[1].Samples {
		booked += sample.BytesIn + sample.BytesOut
	}
	for _, sample := range payloads[2].Samples {
		booked += sample.BytesIn + sample.BytesOut
	}
	if booked != 300 {
		t.Fatalf("booked bytes after replay + fresh traffic = %d, want 300", booked)
	}
}

// TestIdleRestartRunDrainsPendingAtStartup proves the meter run loop drains a
// durable pending batch when the process starts, without waiting for the next
// report interval or for any new traffic to enter m.windows.
func TestIdleRestartRunDrainsPendingAtStartup(t *testing.T) {
	ctx := context.Background()
	central := newIdleUsageCentral(t)
	central.fail.Store(true)
	sequence := &fakeSequenceStore{incarnation: "abcdef12"}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(ctx, usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(ctx, first)
	if sequence.pending == nil {
		t.Fatal("precondition: failed report did not persist pending usage")
	}

	central.fail.Store(false)
	m2 := newIdleDrainMeter(t, central.server.URL, sequence, resolver)
	runCtx, cancel := context.WithCancel(ctx)
	done := make(chan error, 1)
	go func() { done <- m2.Run(runCtx) }()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		sequence.mu.Lock()
		pendingCleared := sequence.pending == nil
		sequence.mu.Unlock()
		if pendingCleared && central.requests.Load() == 2 {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("Run returned %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Run did not stop after cancel")
	}
	sequence.mu.Lock()
	pendingCleared := sequence.pending == nil
	last := sequence.last
	sequence.mu.Unlock()
	if central.requests.Load() != 2 || !pendingCleared || last != 1 {
		t.Fatalf("startup Run did not drain durable pending usage: requests=%d pending=%v last=%d, want 2/false/1",
			central.requests.Load(), !pendingCleared, last)
	}
}
