package meter

import (
	"context"
	"testing"
	"time"
)

func chargedBytes(m *Meter, workspace string) uint64 {
	charged := uint64(0)
	for key, window := range m.windows {
		if key.workspace == workspace && key.meter == RelayMeter {
			charged += window.in + window.out
		}
	}
	return charged
}

func closedHostSample(host string, conn uint64, in, out, seq uint64) Sample {
	sample := hostSample(host, conn, in, out, seq)
	sample.Closed = true
	return sample
}

// TestEvictedLiveBaselineResumesFromArchiveWithoutDoubleCharge is the
// regression for eviction of a live connection's baseline under MaxRefs
// pressure. The transport reports cumulative counters, so the next reading
// after eviction must resume from the archived last-charged counters (only the
// growth since then is charged), never from zero.
func TestEvictedLiveBaselineResumesFromArchiveWithoutDoubleCharge(t *testing.T) {
	reporter := &fakeReporter{}
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1", "host-2": "ws-2", "host-3": "ws-3"}}
	m, _ := testMeter(t, Config{MaxRefs: 2}, resolver, reporter)
	base := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	now := base
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 1, hostSample("host-1", 1, 100, 0, 1)))
	now = base.Add(10 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 2, hostSample("host-2", 2, 1, 0, 1)))
	now = base.Add(20 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 3, hostSample("host-3", 3, 1, 0, 1)))
	if len(m.refs) != 3 {
		t.Fatalf("precondition: refs = %d, want 3", len(m.refs))
	}
	now = base.Add(30 * time.Second)
	m.expire(now)
	if _, ok := m.refs["aaaaaaaaaaaaaaaa:1"]; ok {
		t.Fatalf("precondition: oldest baseline was not evicted from refs: %v", m.refs)
	}
	if _, ok := m.archive["aaaaaaaaaaaaaaaa:1"]; !ok {
		t.Fatalf("evicted live baseline was not archived: %v", m.archive)
	}

	// Connection A is still open; its cumulative counters grew from 100 to 300.
	now = base.Add(40 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 4, hostSample("host-1", 1, 300, 0, 1)))
	if charged := chargedBytes(m, "ws-1"); charged != 300 {
		t.Fatalf("ws-1 charged bytes = %d, want 300 (100 first sample + 200 growth after archived resume)", charged)
	}
	if _, ok := m.archive["aaaaaaaaaaaaaaaa:1"]; ok {
		t.Fatalf("restored baseline still present in archive: %v", m.archive)
	}
}

// TestClosedFinalReadingChargesLastGrowthThenReleasesBaseline proves a closed
// connection keeps its baseline through its final cumulative reading, charges
// the last interval once, and is then dropped by expire instead of competing
// with live baselines for the MaxRefs budget.
func TestClosedFinalReadingChargesLastGrowthThenReleasesBaseline(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
	m, _ := testMeter(t, Config{MaxRefs: 4}, resolver, &fakeReporter{})
	now := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 1, hostSample("host-1", 1, 100, 0, 1)))
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 2, hostSample("host-1", 1, 180, 0, 2)))
	if charged := chargedBytes(m, "ws-1"); charged != 180 {
		t.Fatalf("charged before close = %d, want 180", charged)
	}
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 3, closedHostSample("host-1", 1, 200, 0, 3)))
	if charged := chargedBytes(m, "ws-1"); charged != 200 {
		t.Fatalf("charged after closed reading = %d, want 200", charged)
	}
	now = now.Add(30 * time.Second)
	m.expire(now)
	if len(m.refs) != 0 {
		t.Fatalf("closed baseline retained: %+v", m.refs)
	}
	if len(m.archive) != 0 {
		t.Fatalf("closed baseline archived: %+v", m.archive)
	}
}

// TestClosedConnectionChurnStaysBoundedAndExpires proves dead-connection churn
// does not grow the baseline maps and does not evict a live baseline: each
// closed reference is charged its final cumulative reading once and released
// on the next expiry tick.
func TestClosedConnectionChurnStaysBoundedAndExpires(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1", "host-2": "ws-2"}}
	m, _ := testMeter(t, Config{MaxRefs: 2}, resolver, &fakeReporter{})
	base := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	now := base
	m.now = func() time.Time { return now }

	// One live quiet connection that must keep its baseline through the churn.
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 1, hostSample("host-1", 1, 100, 0, 1)))
	for index := uint64(0); index < 200; index++ {
		now = base.Add(time.Duration(index+1) * time.Second)
		conn := 1000 + index
		m.handle(context.Background(), usageEvent("bbbbbbbbbbbbbbbb", index*3+1, hostSample("host-2", conn, 10, 0, 1)))
		m.handle(context.Background(), usageEvent("bbbbbbbbbbbbbbbb", index*3+2, closedHostSample("host-2", conn, 15, 0, 2)))
		m.expire(now)
		if len(m.refs) > 1 {
			t.Fatalf("iteration %d: refs = %d, want only the live baseline", index, len(m.refs))
		}
		if len(m.archive) != 0 {
			t.Fatalf("iteration %d: archive = %d, want 0 for closed churn", index, len(m.archive))
		}
	}
	if _, ok := m.refs["aaaaaaaaaaaaaaaa:1"]; !ok {
		t.Fatal("closed churn evicted the live baseline")
	}
	// The live baseline was never evicted, so its next reading charges only
	// the growth from 100 to 300.
	now = base.Add(10 * time.Minute)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 2, hostSample("host-1", 1, 300, 0, 2)))
	if charged := chargedBytes(m, "ws-1"); charged != 300 {
		t.Fatalf("live workspace charged = %d, want 300 (100 + 200 growth)", charged)
	}
	if charged := chargedBytes(m, "ws-2"); charged != 200*15 {
		t.Fatalf("churn workspace charged = %d, want %d (final reading once per closed connection)", charged, 200*15)
	}
}

// TestArchivedBaselineChargesClosedFinalReadingThenReleases covers a
// connection evicted into the archive before it closes: its final Closed
// reading still resumes from the archived counters and is then released.
func TestArchivedBaselineChargesClosedFinalReadingThenReleases(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{
		"host-1": "ws-1", "host-2": "ws-2", "host-3": "ws-3",
	}}
	m, _ := testMeter(t, Config{MaxRefs: 2}, resolver, &fakeReporter{})
	base := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	now := base
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 1, hostSample("host-1", 1, 100, 0, 1)))
	now = base.Add(10 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 2, hostSample("host-2", 2, 10, 0, 1)))
	now = base.Add(20 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 3, hostSample("host-3", 3, 10, 0, 1)))
	now = base.Add(30 * time.Second)
	m.expire(now)
	if _, ok := m.archive["aaaaaaaaaaaaaaaa:1"]; !ok {
		t.Fatalf("precondition: live baseline not archived: %v", m.archive)
	}
	now = base.Add(40 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 4, closedHostSample("host-1", 1, 250, 0, 4)))
	if charged := chargedBytes(m, "ws-1"); charged != 250 {
		t.Fatalf("ws-1 charged = %d, want 250 (100 first sample + 150 growth on archived closed reading)", charged)
	}
	now = base.Add(50 * time.Second)
	m.expire(now)
	if _, ok := m.refs["aaaaaaaaaaaaaaaa:1"]; ok {
		t.Fatalf("closed restored baseline retained: %v", m.refs)
	}
	if len(m.archive) != 0 {
		t.Fatalf("archive not empty after closed restore: %v", m.archive)
	}
}

// TestLostArchivedBaselineNeverRechargesCumulativeBytes covers the second
// eviction tier: when the archive itself is under pressure and forgets a
// baseline, the monotonic transport sequence makes the next reading a fresh
// baseline (zero charge) instead of re-charging the cumulative counter.
func TestLostArchivedBaselineNeverRechargesCumulativeBytes(t *testing.T) {
	resolver := &fakeResolver{hosts: map[string]string{
		"host-1": "ws-1", "host-2": "ws-2", "host-3": "ws-3", "host-4": "ws-4", "host-5": "ws-5",
	}}
	m, _ := testMeter(t, Config{MaxRefs: 2}, resolver, &fakeReporter{})
	base := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	now := base
	m.now = func() time.Time { return now }

	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 1, hostSample("host-1", 1, 100, 0, 1)))
	for index, host := range []string{"host-2", "host-3", "host-4", "host-5"} {
		now = base.Add(time.Duration(index+1) * 10 * time.Second)
		m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", uint64(index+2), hostSample(host, uint64(index+2), 10, 0, 1)))
		m.expire(now)
	}
	if _, ok := m.archive["aaaaaaaaaaaaaaaa:1"]; ok {
		t.Fatalf("precondition: archived baseline was not forgotten under archive pressure: %v", m.archive)
	}
	if len(m.archive) > 2 {
		t.Fatalf("archive = %d, want bounded by MaxRefs=2", len(m.archive))
	}
	// Connection A reports again with a later transport sequence. Its baseline
	// was lost, so the reading only establishes a fresh baseline and charges
	// nothing; it must never re-charge the cumulative 300.
	now = base.Add(60 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 9, hostSample("host-1", 1, 300, 0, 5)))
	if charged := chargedBytes(m, "ws-1"); charged != 100 {
		t.Fatalf("ws-1 charged = %d, want 100 (no re-charge after the archived baseline was lost)", charged)
	}
	now = base.Add(70 * time.Second)
	m.handle(context.Background(), usageEvent("aaaaaaaaaaaaaaaa", 10, hostSample("host-1", 1, 340, 0, 6)))
	if charged := chargedBytes(m, "ws-1"); charged != 140 {
		t.Fatalf("ws-1 charged after resumed growth = %d, want 140 (100 + 40)", charged)
	}
}
