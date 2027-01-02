package meter

import (
	"context"
	"testing"
	"time"
)

func TestCurrentEpochFirstSeenAfterConnSeq1OverflowChargesInitialBytes(t *testing.T) {
	t.Run("current_epoch_conn_seq_2_charges_initial_bytes_and_subsequent_delta", func(t *testing.T) {
		resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
		m, _ := testMeter(t, Config{Epoch: "epoch-current"}, resolver, &fakeReporter{})
		now := time.Date(2027, time.January, 2, 12, 0, 30, 0, time.UTC)
		m.now = func() time.Time { return now }

		// Fill the ingest buffer so a ConnSeq==1 batch overflows and is dropped.
		for i := 0; i < defaultIngestBuffer; i++ {
			m.Observe([]Sample{{Kind: KindHost, HostID: "other", Epoch: "epoch-current", Reference: "epoch-current:999", ConnSeq: 1}})
		}
		m.Observe([]Sample{{
			Kind:      KindHost,
			HostID:    "host-1",
			Epoch:     "epoch-current",
			Reference: "epoch-current:1",
			ConnSeq:   1,
			InBytes:   1000,
			OutBytes:  2000,
		}})

		// First sample actually reaching applyLocked is ConnSeq==2 with cumulative
		// bytes (1500, 3000) for the current process epoch.
		m.handle(context.Background(), []Sample{{
			Kind:      KindHost,
			HostID:    "host-1",
			Epoch:     "epoch-current",
			Reference: "epoch-current:1",
			ConnSeq:   2,
			InBytes:   1500,
			OutBytes:  3000,
		}})

		window := m.windows[windowKey{workspace: "ws-1", meter: RelayMeter, start: atMinute(now)}]
		if window == nil || window.in != 1500 || window.out != 3000 {
			t.Fatalf("first-seen ConnSeq==2 sample after ConnSeq==1 overflow charged %+v, want {in:1500 out:3000}", window)
		}

		// Subsequent ConnSeq==3 charges only the delta (500, 700).
		m.handle(context.Background(), []Sample{{
			Kind:      KindHost,
			HostID:    "host-1",
			Epoch:     "epoch-current",
			Reference: "epoch-current:1",
			ConnSeq:   3,
			InBytes:   2000,
			OutBytes:  3700,
		}})
		window = m.windows[windowKey{workspace: "ws-1", meter: RelayMeter, start: atMinute(now)}]
		if window == nil || window.in != 2000 || window.out != 3700 {
			t.Fatalf("after ConnSeq==3 window = %+v, want {in:2000 out:3700}", window)
		}
	})

	t.Run("foreign_epoch_conn_seq_gt_1_remains_baseline", func(t *testing.T) {
		resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
		m, _ := testMeter(t, Config{Epoch: "epoch-current"}, resolver, &fakeReporter{})
		now := time.Date(2027, time.January, 2, 12, 0, 30, 0, time.UTC)
		m.now = func() time.Time { return now }

		m.handle(context.Background(), []Sample{{
			Kind:      KindHost,
			HostID:    "host-1",
			Epoch:     "epoch-previous",
			Reference: "epoch-previous:1",
			ConnSeq:   2,
			InBytes:   1500,
			OutBytes:  3000,
		}})
		if len(m.windows) != 0 {
			t.Fatalf("foreign epoch ConnSeq==2 charged bytes %+v, want baseline (0)", m.windows)
		}
	})

	t.Run("unset_epoch_conn_seq_gt_1_remains_baseline", func(t *testing.T) {
		resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}
		m, _ := testMeter(t, Config{}, resolver, &fakeReporter{})
		now := time.Date(2027, time.January, 2, 12, 0, 30, 0, time.UTC)
		m.now = func() time.Time { return now }

		m.handle(context.Background(), []Sample{{
			Kind:      KindHost,
			HostID:    "host-1",
			Epoch:     "epoch-any",
			Reference: "epoch-any:1",
			ConnSeq:   2,
			InBytes:   1500,
			OutBytes:  3000,
		}})
		if len(m.windows) != 0 {
			t.Fatalf("unset epoch ConnSeq==2 charged bytes %+v, want baseline (0)", m.windows)
		}
	})

	t.Run("current_epoch_after_archive_eviction_does_not_double_charge", func(t *testing.T) {
		resolver := &fakeResolver{hosts: map[string]string{
			"host-1": "ws-1", "host-2": "ws-2", "host-3": "ws-3", "host-4": "ws-4", "host-5": "ws-5",
		}}
		m, _ := testMeter(t, Config{MaxRefs: 2, Epoch: "epoch-current"}, resolver, &fakeReporter{})
		base := time.Date(2027, time.January, 2, 12, 0, 0, 0, time.UTC)
		now := base
		m.now = func() time.Time { return now }

		m.handle(context.Background(), usageEvent("epoch-current", 1, hostSample("host-1", 1, 100, 0, 1)))
		for i, host := range []string{"host-2", "host-3", "host-4", "host-5"} {
			now = base.Add(time.Duration(i+1) * 10 * time.Second)
			m.handle(context.Background(), usageEvent("epoch-current", uint64(i+2), hostSample(host, uint64(i+2), 10, 0, 1)))
			m.expire(now)
		}
		if _, ok := m.archive["epoch-current:1"]; ok {
			t.Fatalf("precondition: archived baseline was not evicted: %v", m.archive)
		}

		// After archive eviction, an unknown ConnSeq>1 must re-baseline rather
		// than re-charging the cumulative 300 bytes.
		now = base.Add(60 * time.Second)
		m.handle(context.Background(), usageEvent("epoch-current", 9, hostSample("host-1", 1, 300, 0, 5)))
		if charged := chargedBytes(m, "ws-1"); charged != 100 {
			t.Fatalf("ws-1 charged = %d, want 100 (no double charge after archive eviction)", charged)
		}
	})
}
