package meter

import (
	"context"
	"errors"
	"log/slog"
	"path/filepath"
	"reflect"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func newRestartMeter(t *testing.T, central *usageCentral, sequence SequenceStore, resolver WorkspaceResolver) *Meter {
	t.Helper()
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: central.server.URL, NodeID: "node-1", Token: "token",
		Sequence: sequence,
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

// TestRestartReplaysPersistedPendingBatchBeforePostRestartTraffic is the
// regression for the booked-but-unacknowledged restart window. Central books a
// batch, its response is lost, and Access restarts before advancing the local
// sequence. The new process must settle the persisted batch under its original
// (incarnation, seq) — which Central deduplicates — and only then report the
// post-restart windows under the next sequence. Reporting the fresh windows
// under the booked identity loses them.
func TestRestartReplaysPersistedPendingBatchBeforePostRestartTraffic(t *testing.T) {
	central := newUsageCentral(t, map[int]bool{0: true})
	sequence := &fakeSequenceStore{incarnation: "abcdef12"}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}

	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newRestartMeter(t, central, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(context.Background(), first)
	if sequence.last != 0 {
		t.Fatalf("precondition: durable sequence = %d, want 0", sequence.last)
	}
	if got, _, _, _ := central.totals(); got != 100 {
		t.Fatalf("precondition: central booked = %d, want 100", got)
	}

	// --- Access restarts: the frozen pending batch is reloaded from the store. ---
	second := first.Add(60 * time.Second)
	m2 := newRestartMeter(t, central, sequence, resolver)
	m2.now = func() time.Time { return second }
	m2.handle(context.Background(), usageEvent("fedcba9876543210", 1, hostSample("host-1", 2, 500, 0, 1)))
	m2.report(context.Background(), second)

	booked, _, seqs, _ := central.totals()
	if booked != 600 {
		t.Fatalf("booked bytes = %d, want 600 (100 pre-restart + 500 post-restart); sequences=%v", booked, seqs)
	}
	if want := []uint64{1, 1, 2}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v (settle persisted batch under its identity, then fresh traffic)", seqs, want)
	}
	if sequence.last != 2 {
		t.Fatalf("durable sequence = %d, want 2", sequence.last)
	}
	if sequence.pending != nil {
		t.Fatalf("pending batch left after acceptance: %+v", sequence.pending)
	}
}

// TestRestartAfterFailedAdvanceReplaysTheFrozenBatch covers a 2xx response
// whose durable sequence advance failed before the restart. Central stored the
// original samples; the restarted process must replay that exact payload first
// rather than sending post-restart traffic under the same batch id.
func TestRestartAfterFailedAdvanceReplaysTheFrozenBatch(t *testing.T) {
	central := newUsageCentral(t, nil)
	sequence := &fakeSequenceStore{incarnation: "abcdef12", advanceErr: errors.New("disk full")}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}

	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newRestartMeter(t, central, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(context.Background(), first)
	if sequence.last != 0 {
		t.Fatalf("precondition: durable sequence = %d, want 0 after the failed advance", sequence.last)
	}

	sequence.mu.Lock()
	sequence.advanceErr = nil
	sequence.mu.Unlock()
	second := first.Add(60 * time.Second)
	m2 := newRestartMeter(t, central, sequence, resolver)
	m2.now = func() time.Time { return second }
	m2.handle(context.Background(), usageEvent("fedcba9876543210", 1, hostSample("host-1", 2, 500, 0, 1)))
	m2.report(context.Background(), second)

	booked, _, seqs, _ := central.totals()
	if booked != 600 {
		t.Fatalf("booked bytes = %d, want 600; sequences=%v", booked, seqs)
	}
	if want := []uint64{1, 1, 2}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v", seqs, want)
	}
}

// TestRestartAfterAdvanceBeforePendingCleanupDoesNotDoubleCharge covers a
// crash after the durable sequence advanced but before the pending record was
// deleted. Replaying the stale record is a Central duplicate; the fresh batch
// must still follow under the next sequence and no byte may be booked twice.
func TestRestartAfterAdvanceBeforePendingCleanupDoesNotDoubleCharge(t *testing.T) {
	central := newUsageCentral(t, nil)
	sequence := &fakeSequenceStore{incarnation: "abcdef12", deleteErr: errors.New("disk full")}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}

	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newRestartMeter(t, central, sequence, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(context.Background(), first)
	if sequence.last != 1 {
		t.Fatalf("precondition: durable sequence = %d, want 1 (advance committed before cleanup)", sequence.last)
	}
	if sequence.pending == nil {
		t.Fatal("precondition: pending record should remain after the failed cleanup")
	}

	sequence.mu.Lock()
	sequence.deleteErr = nil
	sequence.mu.Unlock()
	second := first.Add(60 * time.Second)
	m2 := newRestartMeter(t, central, sequence, resolver)
	m2.now = func() time.Time { return second }
	m2.handle(context.Background(), usageEvent("fedcba9876543210", 1, hostSample("host-1", 2, 500, 0, 1)))
	m2.report(context.Background(), second)

	booked, _, seqs, _ := central.totals()
	if booked != 600 {
		t.Fatalf("booked bytes = %d, want 600; sequences=%v", booked, seqs)
	}
	if want := []uint64{1, 1, 2}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v", seqs, want)
	}
	if sequence.last != 2 || sequence.pending != nil {
		t.Fatalf("durable state after recovery: last=%d pending=%+v", sequence.last, sequence.pending)
	}
}

// TestRestartWithSQLitePendingStoreBooksBothIntervals exercises the durable
// outbox against the real SQLite-backed node store and a reopened database
// handle, so the probe relies on the production persistence rather than a fake.
func TestRestartWithSQLitePendingStoreBooksBothIntervals(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	data, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	if err := data.Migrate(ctx); err != nil {
		data.Close()
		t.Fatal(err)
	}
	central := newUsageCentral(t, map[int]bool{0: true})
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}

	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m1 := newRestartMeter(t, central, data, resolver)
	m1.now = func() time.Time { return first }
	m1.handle(ctx, usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	m1.report(ctx, first)
	if got, _, _, _ := central.totals(); got != 100 {
		t.Fatalf("precondition: central booked = %d, want 100", got)
	}
	if sequence, err := data.UsageReportSequence(ctx); err != nil || sequence != 0 {
		t.Fatalf("precondition: durable sequence = %d, %v; want 0", sequence, err)
	}
	data.Close()

	reopened, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	if err := reopened.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	second := first.Add(60 * time.Second)
	m2 := newRestartMeter(t, central, reopened, resolver)
	m2.now = func() time.Time { return second }
	m2.handle(ctx, usageEvent("fedcba9876543210", 1, hostSample("host-1", 2, 500, 0, 1)))
	m2.report(ctx, second)

	booked, _, seqs, _ := central.totals()
	if booked != 600 {
		t.Fatalf("booked bytes = %d, want 600; sequences=%v", booked, seqs)
	}
	if want := []uint64{1, 1, 2}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v", seqs, want)
	}
	if pending, ok, err := reopened.PendingUsageReport(ctx); err != nil || ok {
		t.Fatalf("durable pending after acceptance = %+v, %v, %v", pending, ok, err)
	}
	if sequence, err := reopened.UsageReportSequence(ctx); err != nil || sequence != 2 {
		t.Fatalf("durable sequence = %d, %v; want 2", sequence, err)
	}
}
