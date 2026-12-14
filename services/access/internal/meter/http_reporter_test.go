package meter

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

type fakeSequenceStore struct {
	mu          sync.Mutex
	last        uint64
	incarnation string
	rotations   int
}

func (f *fakeSequenceStore) UsageReportSequence(context.Context) (uint64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.last, nil
}

func (f *fakeSequenceStore) AdvanceUsageReportSequence(_ context.Context, sequence uint64) error {
	f.mu.Lock()
	defer f.mu.Unlock()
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

func usageBatchPayload() *whalereinv1.NodeSyncPayload {
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_UsageBatch{
		UsageBatch: &whalereinv1.UsageBatch{BatchId: "batch-1", Samples: []*whalereinv1.UsageSample{{
			WorkspaceId: "ws-1", Meter: RelayMeter, BytesIn: 10, BytesOut: 20,
			WindowStartUnixMs: 1000, WindowEndUnixMs: 61000,
		}}},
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
	if _, err := reporter.EnqueueEvent(context.Background(), UsageEventKind, usageBatchPayload(), "batch-1"); err != nil {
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
	if _, err := reporter.EnqueueEvent(context.Background(), UsageEventKind, usageBatchPayload(), "batch-1"); err == nil {
		t.Fatal("a 503 must surface as an error")
	}
	if sequence.last != 0 {
		t.Fatalf("sequence advanced after failure: %d", sequence.last)
	}
	if _, err := reporter.EnqueueEvent(context.Background(), UsageEventKind, usageBatchPayload(), "batch-1"); err != nil {
		t.Fatal(err)
	}
	if sequence.last != 1 {
		t.Fatalf("sequence = %d", sequence.last)
	}
}

func TestHTTPReporterRejectsAnEmptyBatchOrForeignKind(t *testing.T) {
	sequence := &fakeSequenceStore{}
	reporter, err := NewHTTPReporter(HTTPReporterConfig{
		BaseURL: "http://127.0.0.1:1", NodeID: "node-a", Token: "token", Sequence: sequence,
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := reporter.EnqueueEvent(context.Background(), "other", usageBatchPayload(), "batch-1"); err == nil {
		t.Fatal("foreign kind accepted")
	}
	if _, err := reporter.EnqueueEvent(context.Background(), UsageEventKind,
		&whalereinv1.NodeSyncPayload{}, "batch-1"); err == nil {
		t.Fatal("empty batch accepted")
	}
	if reporter.ReportInterval() != DefaultReportInterval {
		t.Fatalf("interval = %s", reporter.ReportInterval())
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
	if _, err := reporter.EnqueueEvent(context.Background(), UsageEventKind, usageBatchPayload(), "batch-1"); err == nil {
		t.Fatal("rollback must surface an error")
	}
	if sequence.rotations != 1 || sequence.last != 0 {
		t.Fatalf("rotations = %d last = %d", sequence.rotations, sequence.last)
	}
	if _, err := reporter.EnqueueEvent(context.Background(), UsageEventKind, usageBatchPayload(), "batch-1"); err != nil {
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
	_, err = reporter.EnqueueEvent(context.Background(), UsageEventKind, usageBatchPayload(), "batch-1")
	if !errors.Is(err, ErrUsageTerminal) {
		t.Fatalf("err = %v", err)
	}
	if sequence.last != 2 {
		t.Fatalf("sequence = %d", sequence.last)
	}
}
