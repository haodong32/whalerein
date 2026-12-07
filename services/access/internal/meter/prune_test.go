package meter

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// fakeChargePruner implements both the meter's resolver seam and its optional
// retention seam, so New wires it exactly like the node store.
type fakeChargePruner struct {
	*fakeResolver
	mu     sync.Mutex
	counts []int64
	err    error
	calls  int
	times  []time.Time
}

func (f *fakeChargePruner) PruneObjectDownloadCharges(_ context.Context, now time.Time) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls++
	f.times = append(f.times, now)
	if f.err != nil {
		return 0, f.err
	}
	if len(f.counts) == 0 {
		return 0, nil
	}
	count := f.counts[0]
	if len(f.counts) > 1 {
		f.counts = f.counts[1:]
	}
	return count, nil
}

func (f *fakeChargePruner) callCount() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.calls
}

func TestPruneObjectDownloadChargesDrainsBoundedBatches(t *testing.T) {
	pruner := &fakeChargePruner{fakeResolver: &fakeResolver{}, counts: []int64{store.ObjectDownloadChargePruneBatch, 5}}
	m, _ := testMeter(t, Config{}, pruner, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)

	m.pruneObjectDownloadCharges(context.Background(), now)
	if calls := pruner.callCount(); calls != 2 {
		t.Fatalf("prune calls = %d", calls)
	}
	if len(pruner.times) != 2 || !pruner.times[0].Equal(now) || !pruner.times[1].Equal(now) {
		t.Fatalf("prune times = %v", pruner.times)
	}
}

func TestPruneObjectDownloadChargesIsQuietWhenNothingExpired(t *testing.T) {
	pruner := &fakeChargePruner{fakeResolver: &fakeResolver{}, counts: []int64{0}}
	var output bytes.Buffer
	m, _ := testMeter(t, Config{}, pruner, &fakeReporter{})
	m.logger = slog.New(slog.NewTextHandler(&output, nil))

	m.pruneObjectDownloadCharges(context.Background(), time.Now().UTC())
	if calls := pruner.callCount(); calls != 1 {
		t.Fatalf("prune calls = %d", calls)
	}
	if strings.Contains(output.String(), "pruned") {
		t.Fatalf("zero count was logged: %s", output.String())
	}
}

func TestPruneObjectDownloadChargesLogsCountsAndStopsOnError(t *testing.T) {
	pruner := &fakeChargePruner{fakeResolver: &fakeResolver{}, counts: []int64{3}}
	var output bytes.Buffer
	m, _ := testMeter(t, Config{}, pruner, &fakeReporter{})
	m.logger = slog.New(slog.NewTextHandler(&output, nil))

	m.pruneObjectDownloadCharges(context.Background(), time.Now().UTC())
	if !strings.Contains(output.String(), "count=3") {
		t.Fatalf("pruned count not logged: %s", output.String())
	}

	pruner.err = errors.New("synthetic prune failure")
	output.Reset()
	m.pruneObjectDownloadCharges(context.Background(), time.Now().UTC())
	if !strings.Contains(output.String(), "synthetic prune failure") {
		t.Fatalf("prune failure not logged: %s", output.String())
	}
	if calls := pruner.callCount(); calls != 2 {
		t.Fatalf("prune calls after failure = %d", calls)
	}
}

func TestPruneObjectDownloadChargesBoundsItsRoundLimit(t *testing.T) {
	// A pruner that always reports a full batch models a backlog larger than
	// one tick may drain.
	pruner := &fakeChargePruner{fakeResolver: &fakeResolver{}, counts: []int64{store.ObjectDownloadChargePruneBatch}}
	var output bytes.Buffer
	m, _ := testMeter(t, Config{}, pruner, &fakeReporter{})
	m.logger = slog.New(slog.NewTextHandler(&output, nil))

	m.pruneObjectDownloadCharges(context.Background(), time.Now().UTC())
	if calls := pruner.callCount(); calls != defaultChargePruneRounds {
		t.Fatalf("prune calls = %d", calls)
	}
	if !strings.Contains(output.String(), "round limit") {
		t.Fatalf("round limit was not logged: %s", output.String())
	}
}

func TestPruneObjectDownloadChargesStopsWhenContextEnds(t *testing.T) {
	pruner := &fakeChargePruner{fakeResolver: &fakeResolver{}, counts: []int64{store.ObjectDownloadChargePruneBatch}}
	m, _ := testMeter(t, Config{}, pruner, &fakeReporter{})
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	m.pruneObjectDownloadCharges(ctx, time.Now().UTC())
	if calls := pruner.callCount(); calls != 0 {
		t.Fatalf("prune calls with canceled context = %d", calls)
	}
}

func TestPruneObjectDownloadChargesWithoutRetentionSeam(t *testing.T) {
	m, _ := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	if m.pruner != nil {
		t.Fatal("read-only resolver unexpectedly enabled pruning")
	}
	m.pruneObjectDownloadCharges(context.Background(), time.Now().UTC())
	if interval := m.chargePruneInterval(); interval != time.Hour {
		t.Fatalf("default prune interval = %s", interval)
	}
	m.pruneEvery = 0
	if interval := m.chargePruneInterval(); interval != time.Hour {
		t.Fatalf("zero prune interval = %s", interval)
	}
}

func TestRunPrunesOnTheRetentionCadence(t *testing.T) {
	pruner := &fakeChargePruner{fakeResolver: &fakeResolver{}, counts: []int64{0}}
	reporter := &fakeReporter{interval: time.Hour}
	m, _ := testMeter(t, Config{}, pruner, reporter)
	m.pruneEvery = time.Millisecond
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- m.Run(ctx) }()

	deadline := time.Now().Add(3 * time.Second)
	for pruner.callCount() == 0 && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}
	cancel()
	if err := <-done; err != nil {
		t.Fatalf("Run returned %v", err)
	}
	if pruner.callCount() == 0 {
		t.Fatal("Run never pruned expired charges")
	}
}
