package meter

import (
	"context"
	"fmt"
	"log/slog"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/testutil"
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
	batches    [][]UsageSample
	attempts   int
	onEnqueue  func()
}

func (f *fakeReporter) ReportUsage(_ context.Context, samples []UsageSample) error {
	f.attempts++
	if f.enqueueErr != nil {
		return f.enqueueErr
	}
	copied := append([]UsageSample(nil), samples...)
	f.batches = append(f.batches, copied)
	if f.onEnqueue != nil {
		f.onEnqueue()
	}
	return nil
}

func (f *fakeReporter) ReportInterval() time.Duration {
	if f.interval <= 0 {
		return time.Minute
	}
	return f.interval
}

// usageEvent adapts a fixture sample set to the direct in-process ingestion
// path; the epoch and reference are filled exactly as the transport reports.
func usageEvent(epoch string, _ uint64, samples ...Sample) []Sample {
	for index := range samples {
		samples[index].Epoch = epoch
		if samples[index].Reference == "" {
			samples[index].Reference = fmt.Sprintf("%s:%d", epoch, samples[index].ConnID)
		}
	}
	return samples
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
	host := m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	device := m.windows[windowKey{workspace: "workspace-device", meter: RelayMeter, start: atMinute(now)}]
	if host == nil || host.in != 100 || host.out != 200 {
		t.Fatalf("host first flush window = %+v", host)
	}
	if device == nil || device.in != 10 || device.out != 20 {
		t.Fatalf("device first flush window = %+v", device)
	}

	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 3, 150, 260, 2),
		deviceSample("host-1", "device-1", 4, 15, 25, 2)))
	host = m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	device = m.windows[windowKey{workspace: "workspace-device", meter: RelayMeter, start: atMinute(now)}]
	if host == nil || host.in != 150 || host.out != 260 {
		t.Fatalf("host window = %+v", host)
	}
	if device == nil || device.in != 15 || device.out != 25 {
		t.Fatalf("device window = %+v", device)
	}
}

func TestEmptyBatchesAreCountedAsIgnored(t *testing.T) {
	m, metrics := testMeter(t, Config{}, &fakeResolver{}, &fakeReporter{})
	m.handle(context.Background(), nil)
	if value := metricValue(t, metrics.MeterIngest.WithLabelValues("ignored")); value != 1 {
		t.Fatalf("ignored = %v", value)
	}
	m.handle(context.Background(), []Sample{hostSample("host-1", 1, 1, 1, 1)})
	if value := metricValue(t, metrics.MeterIngest.WithLabelValues("accepted")); value != 1 {
		t.Fatalf("accepted = %v", value)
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
	if window == nil || window.in != 170 || window.out != 280 {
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
	// Advance the clock so "oldest" is determined by the pending time, not by
	// map iteration order.
	m.now = func() time.Time { return now.Add(time.Second) }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 1, 110, 220, 2), hostSample("host-2", 2, 10, 20, 2)))
	if m.unresolved != 1 {
		t.Fatalf("unresolved refs = %d", m.unresolved)
	}
	if value := metricValue(t, metrics.MeterUnattributedBytes.WithLabelValues("overflow")); value != 330 {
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
	if window == nil || window.in != 200 || window.out != 200 {
		t.Fatalf("window = %+v", window)
	}
}

// The WebSocket transport reports one cumulative counter reading per
// connection reference on each usage drain and keeps ConnSeq at 1 for the
// life of that reference: a new connection starts a new reference whose
// sequence begins at 1. Two successive drains of the same live connection
// therefore carry the same sequence with larger cumulative byte counters.
// Both intervals belong to the windows, and the final reading after close must
// charge the last interval exactly once.
func TestCumulativeReadingsWithConstantConnSeqChargeEveryDelta(t *testing.T) {
	resolver := &fakeResolver{devices: map[string]string{"device-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	reference := "0123456789abcdef:7"
	reading := func(in, out uint64) []Sample {
		return []Sample{{
			Kind: KindDevice, HostID: "host-1", DeviceID: "device-1", Epoch: "0123456789abcdef",
			ConnID: 7, InBytes: in, OutBytes: out, ConnSeq: 1, Reference: reference,
		}}
	}

	m.handle(context.Background(), reading(100, 200))
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 100 || window.out != 200 {
		t.Fatalf("first drain window = %+v", window)
	}
	// A repeated drain with the same cumulative counters is idempotent: it must
	// not charge the same bytes twice.
	m.handle(context.Background(), reading(100, 200))
	window = m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 100 || window.out != 200 {
		t.Fatalf("unchanged duplicate drain window = %+v", window)
	}
	// Equal-sequence growth in only one direction still charges that direction.
	m.handle(context.Background(), reading(140, 200))
	window = m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 140 || window.out != 200 {
		t.Fatalf("inbound-only growth window = %+v", window)
	}
	// A second drain of the same connection reports larger cumulative counters
	// with the same per-reference sequence.
	m.handle(context.Background(), reading(150, 260))
	window = m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 150 || window.out != 260 {
		t.Fatalf("second drain window = %+v", window)
	}
	// Outbound-only growth is charged without counting the unchanged inbound
	// counter again.
	m.handle(context.Background(), reading(150, 300))
	window = m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 150 || window.out != 300 {
		t.Fatalf("outbound-only growth window = %+v", window)
	}
	// The final closed-connection reading is the same sequence again and must
	// charge the remaining interval.
	m.handle(context.Background(), reading(180, 300))
	window = m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 180 || window.out != 300 {
		t.Fatalf("closed reading window = %+v", window)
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
	if window == nil || window.in != 110 || window.out != 260 {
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

func TestEpochChangeChargesTheNewProcessesFirstFlush(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 200, 1)))
	m.handle(context.Background(), usageEvent("fedcba9876543210", 2, hostSample("host-1", 1, 500, 600, 1)))
	window := m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 600 || window.out != 800 {
		t.Fatalf("new-epoch window = %+v", window)
	}
	m.handle(context.Background(), usageEvent("fedcba9876543210", 3, hostSample("host-1", 1, 510, 620, 2)))
	window = m.windows[windowKey{workspace: "workspace", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 610 || window.out != 820 {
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
		m.Observe(usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 0, 0, 1)))
	}
	if value := metricValue(t, metrics.MeterIngest.WithLabelValues("overflow")); value != 1 {
		t.Fatalf("overflow = %v", value)
	}
}

func TestRunConsumesAndReportsThenStops(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace"}}
	reporter := &fakeReporter{interval: time.Millisecond}
	m, _ := testMeter(t, Config{}, resolver, reporter)
	// Signal a completed enqueue instead of reading the fake's slice while the
	// Run goroutine appends to it.
	reported := make(chan struct{}, 1)
	reporter.onEnqueue = func() {
		select {
		case reported <- struct{}{}:
		default:
		}
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- m.Run(ctx) }()
	m.Observe(usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 0, 0, 1)))
	m.Observe(usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 10, 20, 2)))
	select {
	case <-reported:
	case <-time.After(3 * time.Second):
		t.Fatal("no usage batch was reported")
	}
	cancel()
	if err := <-done; err != nil {
		t.Fatalf("Run returned %v", err)
	}
	if len(reporter.batches) == 0 || reporter.batches[0][0].BytesIn != 10 {
		t.Fatalf("batches = %+v", reporter.batches)
	}
}

func metricValue(t *testing.T, collector prometheus.Collector) float64 {
	t.Helper()
	return testutil.ToFloat64(collector)
}

func TestFirstEmittedFlushChargesTheCountersSinceConnect(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace-host"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	// The relay's connection counters start at zero, and it omits a line
	// until the first flush with traffic. The first line it sends therefore
	// carries the whole first interval; its sequence starts at 1.
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1,
		hostSample("host-1", 3, 100, 200, 1)))
	window := m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 100 || window.out != 200 {
		t.Fatalf("first flush window = %+v", window)
	}

	// Later lines are cumulative too, so only the delta is charged.
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 3, 150, 260, 2)))
	window = m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 150 || window.out != 260 {
		t.Fatalf("second flush window = %+v", window)
	}
}

func TestResumedReferenceEstablishesABaselineWithoutDoubleCharging(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace-host"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	// An Access restart can first observe a reference at sequence 5. Its
	// cumulative counters include bytes a previous process already booked, so
	// they must not be charged again.
	m.handle(context.Background(), usageEvent("0123456789abcdef", 1,
		hostSample("host-1", 3, 1000, 2000, 5)))
	if len(m.windows) != 0 {
		t.Fatalf("resumed reference charged its cumulative counters: %+v", m.windows)
	}
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 3, 1010, 2020, 6)))
	window := m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 10 || window.out != 20 {
		t.Fatalf("resumed reference window = %+v", window)
	}
}

func TestAQuietResolvedConnectionKeepsItsBaseline(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "workspace-host"}}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 3, 100, 200, 1)))
	// A quiet connection is still live; the idle pass must not drop its
	// cumulative baseline.
	now = now.Add(11 * time.Minute)
	m.expire(now)
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 3, 150, 260, 2)))
	window := m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now)}]
	if window == nil || window.in != 50 || window.out != 60 {
		t.Fatalf("quiet connection delta window = %+v", window)
	}
	first := m.windows[windowKey{workspace: "workspace-host", meter: RelayMeter, start: atMinute(now.Add(-11 * time.Minute))}]
	if first == nil || first.in != 100 || first.out != 200 {
		t.Fatalf("first interval window = %+v", first)
	}
}

func TestAnUnresolvedReferenceWithNothingBufferedIsDropped(t *testing.T) {
	resolver := &fakeResolver{err: store.ErrNotFound}
	m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, deviceSample("host-1", "device-1", 4, 100, 200, 1)))
	if m.unresolved != 1 {
		t.Fatalf("unresolved refs = %d", m.unresolved)
	}
	// The buffered bytes expire, leaving a zero-pending unresolved reference.
	m.expire(now.Add(defaultUnresolvedTTL))
	if m.unresolved != 0 {
		t.Fatalf("unresolved refs after expiry = %d", m.unresolved)
	}
	m.expire(now.Add(defaultUnresolvedTTL + defaultRefIdleTimeout))
	if len(m.refs) != 0 {
		t.Fatalf("idle unresolved reference leaked: %+v", m.refs)
	}
}

// TestResolvedBaselineEvictionIsBoundedAndOldestFirst proves the retained
// baseline map is evicted down to MaxRefs without dropping the newest ones.
func TestResolvedBaselineEvictionIsBoundedAndOldestFirst(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{
		"host-1": "workspace-1", "host-2": "workspace-2", "host-3": "workspace-3",
	}}
	m, _ := testMeter(t, Config{MaxRefs: 2}, resolver, &fakeReporter{})
	now := time.Date(2026, 1, 1, 0, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return now }
	for index, host := range []string{"host-1", "host-2", "host-3"} {
		now = now.Add(time.Second)
		m.now = func() time.Time { return now }
		m.handle(context.Background(), usageEvent("0123456789abcdef", uint64(index+1), hostSample(host, uint64(index+1), 100, 200, 1)))
	}
	if len(m.refs) != 3 {
		t.Fatalf("refs before eviction = %d", len(m.refs))
	}
	m.expire(now)
	if len(m.refs) != 2 {
		t.Fatalf("refs after eviction = %d", len(m.refs))
	}
	if _, ok := m.refs["0123456789abcdef:1"]; ok {
		t.Fatal("the oldest resolved baseline was not evicted")
	}
}
