package meter

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync"
	"testing"
	"time"
)

// usageCentral models Central's /api/v1/nodes/usage contract at the
// meter/reporter seam: the batch identity is (incarnation, seq), a repeated
// batch id is a duplicate booking that adds no bytes, and a committed booking
// can lose its response (a 5xx after commit). A duplicate that carries changed
// samples is the exact undercount this effort fixes; the fake records the
// violation instead of silently dropping the delta.
type usageCentral struct {
	t               *testing.T
	server          *httptest.Server
	failAfterCommit map[int]bool

	mu         sync.Mutex
	seen       map[string][]UsageSample
	booked     int64
	bookedByWS map[string]int64
	seqs       []uint64
	payloads   []usageReportPayload
}

func newUsageCentral(t *testing.T, failAfterCommit map[int]bool) *usageCentral {
	t.Helper()
	central := &usageCentral{
		t:               t,
		failAfterCommit: failAfterCommit,
		seen:            map[string][]UsageSample{},
		bookedByWS:      map[string]int64{},
	}
	central.server = httptest.NewServer(http.HandlerFunc(central.handle))
	t.Cleanup(central.server.Close)
	return central
}

func (c *usageCentral) handle(w http.ResponseWriter, r *http.Request) {
	if r.URL.Path != "/api/v1/nodes/usage" || r.Header.Get("Authorization") != "Bearer token" {
		c.t.Errorf("request = %s %q", r.URL.Path, r.Header.Get("Authorization"))
		w.WriteHeader(http.StatusBadRequest)
		return
	}
	var payload usageReportPayload
	if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
		c.t.Errorf("decode: %v", err)
		w.WriteHeader(http.StatusBadRequest)
		return
	}
	c.mu.Lock()
	index := len(c.payloads)
	c.payloads = append(c.payloads, payload)
	c.seqs = append(c.seqs, payload.Seq)
	batchID := fmt.Sprintf("%s-%d", payload.Incarnation, payload.Seq)
	if firstSamples, ok := c.seen[batchID]; !ok {
		c.seen[batchID] = append([]UsageSample(nil), payload.Samples...)
		for _, sample := range payload.Samples {
			bytes := int64(sample.BytesIn + sample.BytesOut)
			c.booked += bytes
			c.bookedByWS[sample.WorkspaceID] += bytes
		}
	} else if !reflect.DeepEqual(firstSamples, payload.Samples) {
		c.t.Errorf("duplicate batch %s carried changed samples: first=%+v retry=%+v", batchID, firstSamples, payload.Samples)
	}
	fail := c.failAfterCommit[index]
	c.mu.Unlock()
	if fail {
		// Central committed the batch but the node never sees a response.
		w.WriteHeader(http.StatusInternalServerError)
		return
	}
	_ = json.NewEncoder(w).Encode(usageReportResponse{Accepted: len(payload.Samples)})
}

func (c *usageCentral) totals() (booked int64, byWorkspace map[string]int64, seqs []uint64, requests int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	byWorkspace = make(map[string]int64, len(c.bookedByWS))
	for workspace, bytes := range c.bookedByWS {
		byWorkspace[workspace] = bytes
	}
	return c.booked, byWorkspace, append([]uint64(nil), c.seqs...), len(c.payloads)
}

func newMeterWithHTTPReporter(t *testing.T, central *usageCentral, resolver WorkspaceResolver, cfg Config) *Meter {
	t.Helper()
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: central.server.URL, NodeID: "node-1", Token: "token",
		Sequence: &fakeSequenceStore{incarnation: "abcdef12"},
	})
	if err != nil {
		t.Fatal(err)
	}
	m, err := New(cfg, resolver, reporter, nil, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	return m
}

// TestLostReportResponseRetriesFrozenBatchAndReportsGrowth covers a lost
// response for a report whose in-flight minute window keeps growing before the
// retry. Central books the first payload under sequence 1 and deduplicates the
// retry, so the retry must carry that exact payload; the bytes accrued after
// the first attempt must follow under a new sequence instead of disappearing
// as part of the duplicate batch.
func TestLostReportResponseRetriesFrozenBatchAndReportsGrowth(t *testing.T) {
	central := newUsageCentral(t, map[int]bool{0: true})
	m := newMeterWithHTTPReporter(t, central, &fakeResolver{hosts: map[string]string{"host-1": "ws-1"}}, Config{})
	clock := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return clock }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1, hostSample("host-1", 1, 100, 0, 1)))
	// Sequence 1 books 100 bytes; the response is lost.
	m.report(context.Background(), clock)
	// More traffic lands in the same UTC minute before the retry.
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 300, 0, 2)))
	// The retry replays 100 bytes under sequence 1 and reports 200 under sequence 2.
	m.report(context.Background(), clock.Add(30*time.Second))

	booked, _, seqs, requests := central.totals()
	if booked != 300 {
		t.Fatalf("booked bytes = %d, want 300 (traffic accrued before the retry was lost)", booked)
	}
	if want := []uint64{1, 1, 2}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v", seqs, want)
	}
	if requests != 3 {
		t.Fatalf("requests = %d, want 3", requests)
	}
	if len(m.windows) != 0 {
		t.Fatalf("windows after accepted retry = %+v", m.windows)
	}
}

// TestLostReportResponseRetriesMultipleWindowsWithoutDoubleBooking retries a
// batch that contains multiple workspace windows. Some windows grow in place, a
// new minute window appears, and the retry must book the original payload once
// while later reporting every byte of growth and every new window.
func TestLostReportResponseRetriesMultipleWindowsWithoutDoubleBooking(t *testing.T) {
	central := newUsageCentral(t, map[int]bool{0: true})
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1", "host-2": "ws-2"}}
	m := newMeterWithHTTPReporter(t, central, resolver, Config{})
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return first }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1,
		hostSample("host-1", 1, 100, 0, 1),
		hostSample("host-2", 2, 200, 0, 1)))
	// One batch with both windows books 300 bytes; the response is lost.
	m.report(context.Background(), first)

	// ws-1 grows within the same minute; ws-2 stays quiet; ws-1 opens a new minute.
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2, hostSample("host-1", 1, 150, 0, 2)))
	second := first.Add(40 * time.Second)
	m.now = func() time.Time { return second }
	m.handle(context.Background(), usageEvent("0123456789abcdef", 3, hostSample("host-1", 1, 180, 0, 3)))
	m.report(context.Background(), second)

	booked, byWorkspace, seqs, _ := central.totals()
	if booked != 380 {
		t.Fatalf("booked bytes = %d, want 380", booked)
	}
	if byWorkspace["ws-1"] != 180 || byWorkspace["ws-2"] != 200 {
		t.Fatalf("booked by workspace = %v, want ws-1=180 ws-2=200", byWorkspace)
	}
	if want := []uint64{1, 1, 2}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v", seqs, want)
	}
	if len(m.windows) != 0 {
		t.Fatalf("windows after accepted retry = %+v", m.windows)
	}
}

// TestPartialBatchFailureRetriesOnlyTheFailedBatch covers a snapshot split
// across batches where the first batch is accepted and the second fails after
// Central booked it. The retry must replay only the failed batch's frozen
// payload; new traffic in the already-accepted window must go under a fresh
// sequence instead of reusing the failed sequence or double-booking.
func TestPartialBatchFailureRetriesOnlyTheFailedBatch(t *testing.T) {
	central := newUsageCentral(t, map[int]bool{1: true})
	resolver := &fakeResolver{hosts: map[string]string{"host-1": "ws-1", "host-2": "ws-2"}}
	m := newMeterWithHTTPReporter(t, central, resolver, Config{SamplesPerBatch: 1})
	first := time.Date(2027, time.February, 20, 12, 0, 30, 0, time.UTC)
	m.now = func() time.Time { return first }

	m.handle(context.Background(), usageEvent("0123456789abcdef", 1,
		hostSample("host-1", 1, 100, 0, 1),
		hostSample("host-2", 2, 200, 0, 1)))
	// ws-1's batch is accepted; ws-2's batch books 200 and loses its response.
	m.report(context.Background(), first)

	// Both windows grow before the retry.
	m.handle(context.Background(), usageEvent("0123456789abcdef", 2,
		hostSample("host-1", 1, 110, 0, 2),
		hostSample("host-2", 2, 240, 0, 2)))
	m.report(context.Background(), first.Add(30*time.Second))

	booked, byWorkspace, seqs, requests := central.totals()
	if booked != 350 {
		t.Fatalf("booked bytes = %d, want 350", booked)
	}
	if byWorkspace["ws-1"] != 110 || byWorkspace["ws-2"] != 240 {
		t.Fatalf("booked by workspace = %v, want ws-1=110 ws-2=240", byWorkspace)
	}
	if want := []uint64{1, 2, 2, 3, 4}; !reflect.DeepEqual(seqs, want) {
		t.Fatalf("sequences = %v, want %v", seqs, want)
	}
	if requests != 5 {
		t.Fatalf("requests = %d, want 5", requests)
	}
	if len(m.windows) != 0 {
		t.Fatalf("windows after accepted retry = %+v", m.windows)
	}
}
