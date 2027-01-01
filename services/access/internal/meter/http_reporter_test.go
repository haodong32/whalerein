package meter

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeSequenceStore struct {
	mu          sync.Mutex
	last        uint64
	incarnation string
	rotations   int
	pending     *store.PendingUsageReport
	advanceErr  error
	deleteErr   error
}

func (f *fakeSequenceStore) UsageReportSequence(context.Context) (uint64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.last, nil
}

func (f *fakeSequenceStore) AdvanceUsageReportSequence(_ context.Context, sequence uint64) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.advanceErr != nil {
		return f.advanceErr
	}
	if sequence > f.last {
		f.last = sequence
	}
	return nil
}

func (f *fakeSequenceStore) UsageReportIncarnation(context.Context) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.incarnation == "" {
		f.incarnation = "inc00001"
	}
	return f.incarnation, nil
}

func (f *fakeSequenceStore) RotateUsageReportIncarnation(context.Context) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.rotations++
	f.incarnation = "inc0000" + string(rune('1'+f.rotations))
	f.last = 0
	return f.incarnation, nil
}

// PendingUsageReport, SavePendingUsageReport and DeletePendingUsageReport make
// the fake a durable outbox: a restarted reporter sharing this store sees the
// batch a previous process persisted before its POST.
func (f *fakeSequenceStore) PendingUsageReport(context.Context) (store.PendingUsageReport, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.pending == nil {
		return store.PendingUsageReport{}, false, nil
	}
	copied := *f.pending
	copied.Samples = append([]store.PendingUsageSample(nil), f.pending.Samples...)
	return copied, true, nil
}

func (f *fakeSequenceStore) SavePendingUsageReport(_ context.Context, pending store.PendingUsageReport) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	copied := pending
	copied.Samples = append([]store.PendingUsageSample(nil), pending.Samples...)
	f.pending = &copied
	return nil
}

func (f *fakeSequenceStore) DeletePendingUsageReport(context.Context) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.deleteErr != nil {
		return f.deleteErr
	}
	f.pending = nil
	return nil
}

func usageBatchSamples() []UsageSample {
	return []UsageSample{{
		WorkspaceID: "ws-1", Meter: RelayMeter, BytesIn: 10, BytesOut: 20,
		WindowStartUnixMs: 1000, WindowEndUnixMs: 61000,
	}}
}

func TestHTTPReporterPostsTheNodeSequenceAndAdvancesAfterAcceptance(t *testing.T) {
	var body usageReportPayload
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/usage" || r.Header.Get("Authorization") != "Bearer token" {
			t.Errorf("request = %s %q", r.URL.Path, r.Header.Get("Authorization"))
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Errorf("decode: %v", err)
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()
	sequence := &fakeSequenceStore{last: 4}
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: server.URL, NodeID: "node-a", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := reporter.ReportUsage(context.Background(), usageBatchSamples()); err != nil {
		t.Fatal(err)
	}
	if body.NodeID != "node-a" || body.Seq != 5 || body.Incarnation != "inc00001" {
		t.Fatalf("report = %+v", body)
	}
	if len(body.Samples) != 1 || body.Samples[0].WorkspaceID != "ws-1" || body.Samples[0].BytesIn != 10 {
		t.Fatalf("samples = %+v", body.Samples)
	}
	if sequence.last != 5 {
		t.Fatalf("sequence = %d", sequence.last)
	}
}

func TestHTTPReporterRetriesTheSameSequenceAfterAFailure(t *testing.T) {
	attempts := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		attempts++
		if attempts == 1 {
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()
	sequence := &fakeSequenceStore{}
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: server.URL, NodeID: "node-a", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := reporter.ReportUsage(context.Background(), usageBatchSamples()); err == nil {
		t.Fatal("a 503 must surface as an error")
	}
	if sequence.last != 0 {
		t.Fatalf("sequence advanced after failure: %d", sequence.last)
	}
	if err := reporter.ReportUsage(context.Background(), usageBatchSamples()); err != nil {
		t.Fatal(err)
	}
	if sequence.last != 1 {
		t.Fatalf("sequence = %d", sequence.last)
	}
}

func TestHTTPReporterRejectsAnEmptyBatch(t *testing.T) {
	sequence := &fakeSequenceStore{}
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: "http://127.0.0.1:1", NodeID: "node-a", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := reporter.ReportUsage(context.Background(), nil); err == nil {
		t.Fatal("empty batch accepted")
	}
	if reporter.ReportInterval() != DefaultReportInterval {
		t.Fatalf("interval = %s", reporter.ReportInterval())
	}
}

func TestHTTPReporterHonorsTheCloudReportIntervalHint(t *testing.T) {
	hint := time.Duration(0)
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: "http://127.0.0.1:1", NodeID: "node-a", Token: "token",
		Interval:           90 * time.Second,
		ReportIntervalHint: func() time.Duration { return hint },
		Sequence:           &fakeSequenceStore{},
	})
	if err != nil {
		t.Fatal(err)
	}
	if got := reporter.ReportInterval(); got != 90*time.Second {
		t.Fatalf("interval before a hint = %s, want 1m30s", got)
	}
	hint = 10 * time.Second
	if got := reporter.ReportInterval(); got != 10*time.Second {
		t.Fatalf("near-quota interval = %s, want 10s", got)
	}
	hint = 2 * time.Minute
	if got := reporter.ReportInterval(); got != 2*time.Minute {
		t.Fatalf("relaxed interval = %s, want 2m", got)
	}
	hint = 0
	if got := reporter.ReportInterval(); got != 90*time.Second {
		t.Fatalf("interval without a hint = %s, want configured 1m30s", got)
	}
}

func TestHTTPReporterRotatesTheIncarnationOnSequenceRollback(t *testing.T) {
	attempts := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		attempts++
		if attempts == 1 {
			w.WriteHeader(http.StatusConflict)
			return
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"accepted":1,"dropped":0}`))
	}))
	defer server.Close()
	sequence := &fakeSequenceStore{last: 9}
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: server.URL, NodeID: "node-a", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := reporter.ReportUsage(context.Background(), usageBatchSamples()); err == nil {
		t.Fatal("rollback must surface an error")
	}
	if sequence.rotations != 1 || sequence.last != 0 {
		t.Fatalf("rotations = %d last = %d", sequence.rotations, sequence.last)
	}
	if err := reporter.ReportUsage(context.Background(), usageBatchSamples()); err != nil {
		t.Fatalf("retry after rotation: %v", err)
	}
}

func TestHTTPReporterReportsAnAllDroppedBatchAsTerminal(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"accepted":0,"dropped":2}`))
	}))
	defer server.Close()
	sequence := &fakeSequenceStore{last: 1}
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: server.URL, NodeID: "node-a", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	err = reporter.ReportUsage(context.Background(), usageBatchSamples())
	if !errors.Is(err, ErrUsageTerminal) {
		t.Fatalf("err = %v", err)
	}
	if sequence.last != 2 {
		t.Fatalf("sequence = %d", sequence.last)
	}
}
