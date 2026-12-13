package meter

import (
	"context"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestRecordRelayBytesAddsToTheOpenMinuteWindow(t *testing.T) {
	reporter := &fakeReporter{}
	m, _ := testMeter(t, Config{}, &fakeResolver{}, reporter)
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.RecordRelayBytes(context.Background(), "workspace", 10, 20)
	m.RecordRelayBytes(context.Background(), "workspace", 1, 2)
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 11 || window.out != 22 {
		t.Fatalf("window = %+v", window)
	}

	// A later minute opens its own window; the closed one keeps its bytes.
	now = now.Add(time.Minute)
	m.RecordRelayBytes(context.Background(), "workspace", 5, 0)
	if len(m.windows) != 2 {
		t.Fatalf("windows = %+v", m.windows)
	}

	// The recorded HTTPS bytes drain through the same durable report as WebSocket.
	m.report(context.Background(), now)
	if len(reporter.batches) != 1 {
		t.Fatalf("batches = %d", len(reporter.batches))
	}
	var totalIn, totalOut uint64
	for _, sample := range reporter.batches[0].GetSamples() {
		if sample.GetWorkspaceId() != "workspace" || sample.GetMeter() != RelayMeter {
			t.Fatalf("sample = %+v", sample)
		}
		totalIn += sample.GetBytesIn()
		totalOut += sample.GetBytesOut()
	}
	if totalIn != 16 || totalOut != 22 {
		t.Fatalf("reported = %d/%d", totalIn, totalOut)
	}
	if len(m.windows) != 0 {
		t.Fatalf("accepted windows were not drained: %+v", m.windows)
	}
}

func TestRecordRelayBytesIgnoresMissingWorkspaceAndZeroBytes(t *testing.T) {
	m, _ := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	m.now = func() time.Time { return time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC) }

	m.RecordRelayBytes(context.Background(), "", 10, 10)
	m.RecordRelayBytes(context.Background(), "workspace", 0, 0)
	if len(m.windows) != 0 {
		t.Fatalf("windows = %+v", m.windows)
	}

	var nilMeter *Meter
	nilMeter.RecordRelayBytes(context.Background(), "workspace", 1, 1)
	if len(m.windows) != 0 {
		t.Fatalf("nil meter recorded: %+v", m.windows)
	}
}

func TestRecordRelayBytesIsConcurrencySafe(t *testing.T) {
	m, _ := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	m.now = func() time.Time { return now }

	var wait sync.WaitGroup
	for range 8 {
		wait.Add(1)
		go func() {
			defer wait.Done()
			for range 100 {
				m.RecordRelayBytes(context.Background(), "workspace", 1, 2)
			}
		}()
	}
	wait.Wait()
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 800 || window.out != 1600 {
		t.Fatalf("window = %+v", window)
	}
}

func TestWorkspaceForIdentityUsesTheMeterResolver(t *testing.T) {
	resolver := &fakeResolver{
		hosts:   map[string]string{"host-1": "workspace-host"},
		devices: map[string]string{"device-1": "workspace-device"},
	}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})

	workspace, err := m.WorkspaceForDevice(context.Background(), "host-1", "device-1")
	if err != nil || workspace != "workspace-device" {
		t.Fatalf("device workspace = %q, %v", workspace, err)
	}
	workspace, err = m.WorkspaceForHost(context.Background(), "host-1")
	if err != nil || workspace != "workspace-host" {
		t.Fatalf("host workspace = %q, %v", workspace, err)
	}

	if workspace, err := m.WorkspaceForDevice(context.Background(), "", "missing"); workspace != "" || err == nil {
		t.Fatalf("unknown device = %q, %v", workspace, err)
	}
	if workspace, err := m.WorkspaceForHost(context.Background(), "missing"); workspace != "" || err == nil {
		t.Fatalf("unknown host = %q, %v", workspace, err)
	}
	if workspace, err := m.WorkspaceForDevice(context.Background(), "", ""); workspace != "" || err != nil {
		t.Fatalf("empty device = %q, %v", workspace, err)
	}
	if workspace, err := m.WorkspaceForHost(context.Background(), ""); workspace != "" || err != nil {
		t.Fatalf("empty host = %q, %v", workspace, err)
	}

	resolver.err = store.ErrNotFound
	if workspace, err := m.WorkspaceForDevice(context.Background(), "", "device-1"); workspace != "" || err == nil {
		t.Fatalf("resolver error device = %q, %v", workspace, err)
	}
	if workspace, err := m.WorkspaceForHost(context.Background(), "host-1"); workspace != "" || err == nil {
		t.Fatalf("resolver error host = %q, %v", workspace, err)
	}

	var nilMeter *Meter
	if workspace, err := nilMeter.WorkspaceForDevice(context.Background(), "", "device-1"); workspace != "" || err != nil {
		t.Fatalf("nil meter device = %q, %v", workspace, err)
	}
	if workspace, err := nilMeter.WorkspaceForHost(context.Background(), "host-1"); workspace != "" || err != nil {
		t.Fatalf("nil meter host = %q, %v", workspace, err)
	}
	if workspace, err := (&Meter{}).WorkspaceForDevice(context.Background(), "", "device-1"); workspace != "" || err != nil {
		t.Fatalf("resolver-less device = %q, %v", workspace, err)
	}
	if workspace, err := (&Meter{}).WorkspaceForHost(context.Background(), "host-1"); workspace != "" || err != nil {
		t.Fatalf("resolver-less host = %q, %v", workspace, err)
	}
}
