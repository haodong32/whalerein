package meter

import (
	"context"
	"sync"
	"testing"
	"time"
)

func TestRecordObjectDownloadAddsToTheObjectMinuteWindow(t *testing.T) {
	reporter := &fakeReporter{}
	m, _ := testMeter(t, Config{}, &fakeResolver{}, reporter)
	base := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)

	m.RecordObjectDownload(context.Background(), "workspace", 100, base)
	m.RecordObjectDownload(context.Background(), "workspace", 25, base.Add(time.Second))
	window := m.windows[windowKey{workspace: "workspace", meter: ObjectMeter, start: atMinute(base)}]
	if window == nil || window.in != 0 || window.out != 125 {
		t.Fatalf("window = %+v", window)
	}

	// A later minute opens its own object window, independent of relay windows.
	m.RecordObjectDownload(context.Background(), "workspace", 5, base.Add(time.Minute))
	if len(m.windows) != 2 {
		t.Fatalf("windows = %+v", m.windows)
	}
	m.report(context.Background(), base.Add(2*time.Minute))
	if len(reporter.batches) != 1 {
		t.Fatalf("batches = %d", len(reporter.batches))
	}
	var objectOut uint64
	for _, sample := range reporter.batches[0].GetSamples() {
		if sample.GetMeter() != ObjectMeter {
			continue
		}
		if sample.GetBytesIn() != 0 {
			t.Fatalf("object bytes_in = %d", sample.GetBytesIn())
		}
		objectOut += sample.GetBytesOut()
	}
	if objectOut != 130 {
		t.Fatalf("object reported = %d, want 130", objectOut)
	}
	if len(m.windows) != 0 {
		t.Fatalf("accepted windows were not drained: %+v", m.windows)
	}
}

func TestRecordObjectDownloadIgnoresMissingWorkspaceAndZeroBytes(t *testing.T) {
	reporter := &fakeReporter{}
	m, _ := testMeter(t, Config{}, &fakeResolver{}, reporter)
	now := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.RecordObjectDownload(context.Background(), "", 10, now)
	m.RecordObjectDownload(context.Background(), "workspace", 0, now)
	if len(m.windows) != 0 {
		t.Fatalf("windows = %+v", m.windows)
	}

	// A zero timestamp uses the meter clock.
	m.RecordObjectDownload(context.Background(), "workspace", 7, time.Time{})
	window := m.windows[windowKey{workspace: "workspace", meter: ObjectMeter, start: atMinute(now)}]
	if window == nil || window.out != 7 {
		t.Fatalf("zero-time window = %+v", window)
	}

	var nilMeter *Meter
	nilMeter.RecordObjectDownload(context.Background(), "workspace", 1, now)
}

func TestRecordObjectDownloadIsConcurrencySafe(t *testing.T) {
	m, _ := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)

	var wait sync.WaitGroup
	for range 8 {
		wait.Add(1)
		go func() {
			defer wait.Done()
			for range 100 {
				m.RecordObjectDownload(context.Background(), "workspace", 3, now)
			}
		}()
	}
	wait.Wait()
	window := m.windows[windowKey{workspace: "workspace", meter: ObjectMeter, start: atMinute(now)}]
	if window == nil || window.out != 2400 {
		t.Fatalf("window = %+v", window)
	}
}
