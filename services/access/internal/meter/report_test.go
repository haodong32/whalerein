package meter

import (
	"context"
	"errors"
	"fmt"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
)

func TestReportSplitsLargeSnapshotsAndClearsWindows(t *testing.T) {
	reporter := &fakeReporter{}
	m, _ := testMeter(t, Config{SamplesPerBatch: 256}, &fakeResolver{}, reporter)
	base := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	for index := 0; index < 300; index++ {
		m.mu.Lock()
		m.addLocked("workspace-"+string(rune('a'+index%26)), RelayMeter, 10, 20, base.Add(time.Duration(index)*time.Minute))
		m.mu.Unlock()
	}
	m.report(context.Background(), base)
	if len(reporter.batches) != 2 {
		t.Fatalf("batches = %d", len(reporter.batches))
	}
	if len(reporter.batches[0].Samples) != 256 || len(reporter.batches[1].Samples) != 44 {
		t.Fatalf("sample counts = %d, %d", len(reporter.batches[0].Samples), len(reporter.batches[1].Samples))
	}
	if reporter.keys[0] != reporter.batches[0].BatchId || reporter.keys[1] != reporter.batches[1].BatchId {
		t.Fatalf("event keys %v do not match batch ids", reporter.keys)
	}
	if reporter.batches[0].Sequence != 1 || reporter.batches[1].Sequence != 2 {
		t.Fatalf("sequences = %d, %d", reporter.batches[0].Sequence, reporter.batches[1].Sequence)
	}
	sample := reporter.batches[0].Samples[0]
	if sample.WindowStartUnixMs%60000 != 0 || sample.WindowEndUnixMs-sample.WindowStartUnixMs != 60000 {
		t.Fatalf("window is not minute aligned: %+v", sample)
	}
	if len(m.windows) != 0 {
		t.Fatalf("windows after successful report = %+v", m.windows)
	}
}

func TestReportKeepsWindowsWhenEnqueueFails(t *testing.T) {
	reporter := &fakeReporter{enqueueErr: errors.New("sync unavailable")}
	m, metrics := testMeter(t, Config{}, &fakeResolver{}, reporter)
	base := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	m.mu.Lock()
	m.addLocked("workspace", RelayMeter, 10, 20, base)
	m.mu.Unlock()
	m.report(context.Background(), base)
	if len(m.windows) != 1 {
		t.Fatalf("windows after failed report = %+v", m.windows)
	}
	if value := testutil.ToFloat64(metrics.MeterBatches.WithLabelValues("failed")); value != 1 {
		t.Fatalf("failed batches = %v", value)
	}

	reporter.enqueueErr = nil
	m.report(context.Background(), base)
	if len(m.windows) != 0 {
		t.Fatalf("windows after retry = %+v", m.windows)
	}
	if len(reporter.batches) != 1 || reporter.batches[0].Samples[0].BytesIn != 10 {
		t.Fatalf("batches = %+v", reporter.batches)
	}
}

func TestReportKeepsWindowsWhenBatchIDFails(t *testing.T) {
	reporter := &fakeReporter{}
	m, metrics := testMeter(t, Config{}, &fakeResolver{}, reporter)
	m.newID = func() (string, error) { return "", errors.New("entropy unavailable") }
	base := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	m.mu.Lock()
	m.addLocked("workspace", RelayMeter, 1, 2, base)
	m.mu.Unlock()
	m.report(context.Background(), base)
	if len(m.windows) != 1 || reporter.attempts != 0 {
		t.Fatalf("windows = %+v attempts = %d", m.windows, reporter.attempts)
	}
	if value := testutil.ToFloat64(metrics.MeterBatches.WithLabelValues("failed")); value != 1 {
		t.Fatalf("failed batches = %v", value)
	}
}

func TestReportWithoutTrafficDoesNothing(t *testing.T) {
	reporter := &fakeReporter{}
	m, _ := testMeter(t, Config{}, &fakeResolver{}, reporter)
	m.report(context.Background(), time.Now().UTC())
	if reporter.attempts != 0 {
		t.Fatalf("attempts = %d", reporter.attempts)
	}
}

func TestReportSubtractsOnlyTheSnapshottedBytes(t *testing.T) {
	reporter := &fakeReporter{}
	m, _ := testMeter(t, Config{}, &fakeResolver{}, reporter)
	base := time.Date(2026, 1, 1, 0, 1, 0, 0, time.UTC)
	key := windowKey{workspace: "workspace", meter: RelayMeter, start: base}
	m.mu.Lock()
	m.addLocked("workspace", RelayMeter, 10, 20, base)
	m.mu.Unlock()
	reporter.onEnqueue = func() {
		m.mu.Lock()
		m.addLocked("workspace", RelayMeter, 5, 5, base)
		m.mu.Unlock()
	}
	m.report(context.Background(), base)
	if len(reporter.batches) != 1 || reporter.batches[0].Samples[0].BytesIn != 10 {
		t.Fatalf("batches = %+v", reporter.batches)
	}
	current := m.windows[key]
	if current == nil || current.in != 5 || current.out != 5 {
		t.Fatalf("window after report = %+v", current)
	}
}

func TestReportDiscardsWindowsWhenCentralBooksNothing(t *testing.T) {
	reporter := &fakeReporter{enqueueErr: fmt.Errorf("%w: booked 0 of 2 samples", ErrUsageTerminal)}
	m, metrics := testMeter(t, Config{}, &fakeResolver{}, reporter)
	base := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	m.mu.Lock()
	m.addLocked("workspace", RelayMeter, 10, 20, base)
	m.mu.Unlock()
	m.report(context.Background(), base)
	if len(m.windows) != 0 {
		t.Fatalf("windows after terminally rejected report = %+v", m.windows)
	}
	if value := testutil.ToFloat64(metrics.MeterBatches.WithLabelValues("dropped")); value != 1 {
		t.Fatalf("dropped batches = %v", value)
	}
}
