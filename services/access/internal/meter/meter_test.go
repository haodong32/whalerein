package meter

import (
	"context"
	"fmt"
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/testutil"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeResolver struct {
	hosts   map[string]string
	devices map[string]string
	err     error
}

func (f *fakeResolver) Enrollment(_ context.Context, hostID string) (store.ExternalEnrollment, error) {
	if f.err != nil {
		return store.ExternalEnrollment{}, f.err
	}
	workspace, ok := f.hosts[hostID]
	if !ok {
		return store.ExternalEnrollment{}, store.ErrNotFound
	}
	return store.ExternalEnrollment{HostID: hostID, WorkspaceID: workspace}, nil
}

func (f *fakeResolver) WorkspaceForDevice(_ context.Context, hostID, deviceID string) (string, error) {
	if f.err != nil {
		return "", f.err
	}
	workspace, ok := f.devices[deviceID]
	if !ok {
		return "", store.ErrNotFound
	}
	return workspace, nil
}

type fakeReporter struct {
	interval   time.Duration
	enqueueErr error
	batches    []*whalereinv1.UsageBatch
	keys       []string
	payloads   []*whalereinv1.NodeSyncPayload
	attempts   int
	onEnqueue  func()
}

func (f *fakeReporter) EnqueueEvent(_ context.Context, kind string, payload *whalereinv1.NodeSyncPayload, key string) (string, error) {
	f.attempts++
	if f.enqueueErr != nil {
		return "", f.enqueueErr
	}
	if kind != UsageEventKind {
		return "", fmt.Errorf("unexpected event kind %q", kind)
	}
	f.batches = append(f.batches, payload.GetUsageBatch())
	f.payloads = append(f.payloads, payload)
	f.keys = append(f.keys, key)
	if f.onEnqueue != nil {
		f.onEnqueue()
	}
	return key, nil
}

func (f *fakeReporter) ReportInterval() time.Duration {
	if f.interval <= 0 {
		return time.Minute
	}
	return f.interval
}

func usageEvent(epoch string, flush uint64, samples ...Sample) []byte {
	var builder strings.Builder
	builder.WriteString("whalerein/1\nevent usage\n")
	fmt.Fprintf(&builder, "epoch %s\nflush %d\n", epoch, flush)
	for _, sample := range samples {
		host := sample.HostID
		if host == "" {
			host = "-"
		}
		device := sample.DeviceID
		if device == "" {
			device = "-"
		}
		fmt.Fprintf(&builder, "meter %s %s %s %d %s:%d %d %d %d\n",
			sample.Kind, host, device, sample.ConnID, epoch, sample.ConnID,
			sample.InBytes, sample.OutBytes, sample.ConnSeq)
	}
	fmt.Fprintf(&builder, "count %d\n", len(samples))
	return []byte(builder.String())
}

func hostSample(host string, conn uint64, in, out, seq uint64) Sample {
	return Sample{Kind: KindHost, HostID: host, ConnID: conn, InBytes: in, OutBytes: out, ConnSeq: seq}
}

func deviceSample(host, device string, conn uint64, in, out, seq uint64) Sample {
	return Sample{Kind: KindDevice, HostID: host, DeviceID: device, ConnID: conn, InBytes: in, OutBytes: out, ConnSeq: seq}
}

func testMeter(t *testing.T, cfg Config, resolver WorkspaceResolver, reporter *fakeReporter) (*Meter, *diagnostics.Metrics) {
	t.Helper()
	metrics := diagnostics.NewMetrics()
	m, err := New(cfg, resolver, reporter, metrics, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	return m, metrics
}

func atMinute(t time.Time) time.Time { return t.UTC().Truncate(time.Minute) }

func TestNewRequiresAResolverAndReporter(t *testing.T) {
	if _, err := New(Config{}, nil, &fakeReporter{}, nil, nil); err == nil {
		t.Fatal("nil resolver accepted")
	}
	if _, err := New(Config{}, &fakeResolver{}, nil, nil, nil); err == nil {
		t.Fatal("nil reporter accepted")
	}
}

func TestHandleAttributesHostAndDeviceAndChargesOnlyDeltas(t *testing.T) {
	resolver := &fakeResolver{
		hosts:   map[string]string{"host-1": "workspace-host"},
		devices: map[string]string{"device-1": "workspace-device"},
	}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1,
		hostSample("host-1", 3, 100, 200, 1),
		deviceSample("host-1", "device-1", 4, 10, 20, 1)))
	if len(m.windows) != 0 {
		t.Fatalf("first observation charged bytes: %+v", m.windows)
	}

	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 3, 150, 260, 2),
		deviceSample("host-1", "device-1", 4, 15, 25, 2)))
	host := m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	device := m.windows[windowKey{workspace: "workspace-device", meter: RelayMeter, start: atMinute(now)}]
	if host == nil || host.in != 50 || host.out != 60 {
		t.Fatalf("host window = %+v", host)
	}
	if device == nil || device.in != 5 || device.out != 5 {
		t.Fatalf("device window = %+v", device)
	}
}

func TestInvalidAndNonUsageEventsAreCounted(t *testing.T) {
	m, metrics := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	m.handle(context.Background(), []byte("not an event"))
	m.handle(context.Background(), []byte("whalerein/1\nevent disconnected\n"))
	if value := metricValue(t, metrics.MeterIngest.WithLabelValues("malformed")); value != 1 {
		t.Fatalf("malformed = %v", value)
	}
	if value := metricValue(t, metrics.MeterIngest.WithLabelValues("ignored")); value != 1 {
		t.Fatalf("ignored = %v", value)
	}
}

func TestUnresolvedDeltaIsBufferedAndFlushedOnceResolved(t *testing.T) {
	resolver := &fakeResolver{devices: map[string]string{"device-1": "workspace-device"}, err: store.ErrNotFound}
	m, metrics := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, deviceSample("host-1", "device-1", 4, 100, 200, 1)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, deviceSample("host-1", "device-1", 4, 150, 260, 2)))
	if m.unresolved != 1 || metricValue(t, metrics.MeterUnresolvedRefs) != 1 {
		t.Fatalf("unresolved refs = %d gauge = %v", m.unresolved, metricValue(t, metrics.MeterUnresolvedRefs))
	}
	resolver.err = nil
	m.handle(context.Background(), usageEvent("0123456789abcdef", 3, deviceSample("host-1", "device-1", 4, 170, 280, 3)))
	if m.unresolved != 0 {
		t.Fatalf("unresolved refs after resolution = %d", m.unresolved)
	}
	window := m.windows[windowKey{workspace: "workspace-device", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 70 || window.out != 80 {
		t.Fatalf("window = %+v", window)
	}
}

func TestUnresolvedOverflowDropsTheOldestReference(t *testing.T) {
	resolver := &fakeResolver{err: store.ErrNotFound}
	m, metrics := testMeter(t, Config{MaxUnresolvedRefs: 1}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1,
		hostSample("host-1", 1, 100, 200, 1), hostSample("host-2", 2, 0, 0, 1)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 1, 110, 220, 2), hostSample("host-2", 2, 10, 20, 2)))
	if m.unresolved != 1 {
		t.Fatalf("unresolved refs = %d", m.unresolved)
	}
	if value := metricValue(t, metrics.MeterUnattributedBytes.WithLabelValues("overflow")); value != 30 {
		t.Fatalf("overflow bytes = %v", value)
	}
}

func TestUnresolvedExpiryDropsBufferedBytes(t *testing.T) {
	resolver := &fakeResolver{err: store.ErrNotFound}
	m, metrics := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 0, 0, 1)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 5, 7, 2)))
	m.expire(now.Add(5 * time.Minute))
	if m.unresolved != 0 {
		t.Fatalf("unresolved refs = %d", m.unresolved)
	}
	if value := metricValue(t, metrics.MeterUnattributedBytes.WithLabelValues("expired")); value != 12 {
		t.Fatalf("expired bytes = %v", value)
	}
}

func TestDuplicateConnectionSequenceIsIdempotent(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 100, 1)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 200, 200, 2)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 3, hostSample("host-1", 1, 200, 200, 2)))
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 100 || window.out != 100 {
		t.Fatalf("window = %+v", window)
	}
}

func TestDecreasedCounterStartsANewBaseline(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 200, 1)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 80, 250, 2)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 3, hostSample("host-1", 1, 90, 260, 3)))
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 10 || window.out != 60 {
		t.Fatalf("window = %+v", window)
	}
}

func TestConnectionSequenceResetStartsANewBaseline(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 200, 5)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 10, 20, 2)))
	if len(m.windows) != 0 {
		t.Fatalf("reset charged bytes: %+v", m.windows)
	}
	m.handle(context.Background(), usageEvent("0123456789abcdef", 3, hostSample("host-1", 1, 15, 25, 3)))
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 5 || window.out != 5 {
		t.Fatalf("window = %+v", window)
	}
}

func TestEpochChangeStartsANewBaseline(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 200, 1)))
	m.handle(context.Background(), usageEvent("fedcba9876543210", 2, hostSample("host-1", 1, 500, 600, 1)))
	if len(m.windows) != 0 {
		t.Fatalf("epoch change charged bytes: %+v", m.windows)
	}
	m.handle(context.Background(), usageEvent("fedcba9876543210", 3, hostSample("host-1", 1, 510, 620, 2)))
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 10 || window.out != 20 {
		t.Fatalf("window = %+v", window)
	}
}

func TestWindowsAreUTCAlignedMinutes(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	clock := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return clock }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 0, 0, 1)))
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 10, 10, 2)))
	clock = clock.Add(40 * time.Second)
	m.handle(context.Background(), usageEvent("0123456789abcdef", 3, hostSample("host-1", 1, 25, 25, 3)))
	if len(m.windows) != 2 {
		t.Fatalf("windows = %+v", m.windows)
	}
	first := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)}]
	second := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: time.Date(2026, 1, 1, 0, 1, 0, 0, time.UTC)}]
	if first == nil || first.in != 10 || second == nil || second.in != 15 {
		t.Fatalf("windows = %+v", m.windows)
	}
}

func TestIngestOverflowIsCounted(t *testing.T) {
	m, metrics := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	for index := 0; index < defaultIngestBuffer+1; index++ {
		m.Ingest([]byte("payload"))
	}
	if value := metricValue(t, metrics.MeterIngest.WithLabelValues("overflow")); value != 1 {
		t.Fatalf("overflow = %v", value)
	}
}

func TestRunConsumesAndReportsThenStops(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	reporter := &fakeReporter{interval: time.Millisecond}
	m, metrics := testMeter(t, Config{}, resolver, reporter)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- m.Run(ctx) }()
	m.Ingest(usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 0, 0, 1)))
	deadline := time.Now().Add(3 * time.Second)
	for metricValue(t, metrics.MeterIngest.WithLabelValues("accepted")) < 1 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	m.Ingest(usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 10, 20, 2)))
	for len(reporter.batches) == 0 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	cancel()
	if err := <-done; err != nil {
		t.Fatalf("Run returned %v", err)
	}
	if len(reporter.batches) == 0 || reporter.batches[0].Samples[0].BytesIn != 10 {
		t.Fatalf("batches = %+v", reporter.batches)
	}
}

func TestNewBatchIDIsRandomHex(t *testing.T) {
	first, err := newBatchID()
	if err != nil {
		t.Fatal(err)
	}
	second, err := newBatchID()
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 32 || first == second || strings.ContainsAny(first, "ghijklmnopqrstuvwxyz") {
		t.Fatalf("ids = %q %q", first, second)
	}
}

func metricValue(t *testing.T, collector prometheus.Collector) float64 {
	t.Helper()
	return testutil.ToFloat64(collector)
}
