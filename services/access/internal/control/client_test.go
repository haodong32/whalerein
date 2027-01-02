package control

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/blocks"
	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
)

type fakeSnapshotStore struct {
	enrollments []store.ExternalEnrollment
	grants      []store.CloudDeviceGrantSnapshot
	revCounts   map[string]int
	sequence    *atomic.Uint64
	calls       *atomic.Uint64
}

func (f fakeSnapshotStore) HeartbeatSnapshot(context.Context) (store.HeartbeatSnapshot, error) {
	if f.calls != nil {
		f.calls.Add(1)
	}
	return store.HeartbeatSnapshot{Enrollments: f.enrollments, DeviceGrants: f.grants}, nil
}
func (f fakeSnapshotStore) EnrollmentRevocationCount(_ context.Context, hostID string) (int, error) {
	return f.revCounts[hostID], nil
}
func (f fakeSnapshotStore) NextNodeSequenceAt(_ context.Context, at time.Time) (uint64, error) {
	if f.sequence == nil {
		return 1, nil
	}
	for {
		previous := f.sequence.Load()
		next := previous + 1
		if wall := at.UnixMilli(); wall > 0 && uint64(wall) > next {
			next = uint64(wall)
		}
		if f.sequence.CompareAndSwap(previous, next) {
			return next, nil
		}
	}
}

type failingSequenceStore struct {
	fakeSnapshotStore
	calls atomic.Uint64
	first uint64
}

func (f *failingSequenceStore) NextNodeSequenceAt(context.Context, time.Time) (uint64, error) {
	if f.calls.Add(1) == 1 {
		return f.first, nil
	}
	return 0, errors.New("sequence store unavailable")
}

type fakePresence struct {
	online  map[string]bool
	devices map[string]bool
}

func (f fakePresence) HostPresence(hostID string) (bool, bool) { return f.online[hostID], true }
func (f fakePresence) ConnectedDeviceIDs() map[string]bool     { return f.devices }

type fakeBlockApplier struct {
	mu      sync.Mutex
	applied []store.WorkspaceBlock
}

func (f *fakeBlockApplier) ApplyWorkspaceBlock(_ context.Context, b store.WorkspaceBlock) (bool, error) {
	f.mu.Lock()
	f.applied = append(f.applied, b)
	f.mu.Unlock()
	return true, nil
}

func TestHeartbeatAndRouteEndpoints(t *testing.T) {
	var mu sync.Mutex
	var gotHeartbeat HeartbeatRequest
	var gotAttach whalereinv1.HostRouteAttach
	var gotClose whalereinv1.HostRouteClose
	var gotInv whalereinv1.NodeInventory

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer tok-1" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		mu.Lock()
		defer mu.Unlock()
		raw, _ := io.ReadAll(r.Body)
		switch r.URL.Path {
		case "/api/v1/nodes/heartbeat":
			if err := json.Unmarshal(raw, &gotHeartbeat); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			_ = json.NewEncoder(w).Encode(HeartbeatResponse{
				PlacementEligible: true,
				ReportIntervalMs:  5000,
				ActiveWorkspaceBlocks: []blocks.BlockUpdate{{
					WorkspaceID: "ws-1", Meter: "relay", Blocked: true,
					Reason: "quota", UntilUnixMs: time.Now().Add(time.Hour).UnixMilli(), Revision: 3,
				}},
			})
		case "/api/v1/nodes/routes/attach":
			_ = protojson.Unmarshal(raw, &gotAttach)
			w.WriteHeader(http.StatusOK)
		case "/api/v1/nodes/routes/close":
			_ = protojson.Unmarshal(raw, &gotClose)
			w.WriteHeader(http.StatusOK)
		case "/api/v1/nodes/routes/inventory":
			_ = protojson.Unmarshal(raw, &gotInv)
			out, _ := protojson.Marshal(&whalereinv1.NodeInventoryAck{
				InventorySequence: 7,
				Routes:            gotInv.GetRoutes(),
			})
			_, _ = w.Write(out)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	applier := &fakeBlockApplier{}
	blockHandler, _ := blocks.NewBlockHandler(applier, nil)
	client, err := New(Config{
		BaseURL:     srv.URL,
		Token:       "tok-1",
		NodeID:      "node-1",
		Incarnation: "inc-1",
		RegionID:    "us-east",
		HTTPSURL:    "https://node.example",
		WSURL:       "wss://node.example/v1/ws",
		Version:     "v1",
		Capacity:    100,
		Health:      func(context.Context) Health { return Health{Ready: true, HostCount: 1} },
		Store: fakeSnapshotStore{
			enrollments: []store.ExternalEnrollment{{
				HostID: "h1", WorkspaceID: "ws-1", State: "enrollment_ready", EnrollmentRevision: "1",
			}},
			grants: []store.CloudDeviceGrantSnapshot{{
				WorkspaceID: "ws-1", HostID: "h1", DeviceID: "d1", EnrollmentRevision: "1", State: "ready", Confirmed: true,
			}},
		},
		Presence: fakePresence{online: map[string]bool{"h1": true}, devices: map[string]bool{"d1": true}},
		Blocks:   blockHandler,
	})
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	resp, err := client.Heartbeat(context.Background())
	if err != nil || !resp.PlacementEligible {
		t.Fatalf("Heartbeat: resp=%+v err=%v", resp, err)
	}
	if len(gotHeartbeat.Enrollments) != 1 || gotHeartbeat.Enrollments[0].Presence != "online" ||
		len(gotHeartbeat.Enrollments[0].ConnectedDeviceIDs) != 1 {
		t.Fatalf("heartbeat enrollments = %+v", gotHeartbeat.Enrollments)
	}
	if len(applier.applied) != 1 || applier.applied[0].WorkspaceID != "ws-1" {
		t.Fatalf("applied blocks = %+v", applier.applied)
	}
	if err := client.Attach(context.Background(), &whalereinv1.HostRouteAttach{HostId: "h1", NodeId: "node-1", Generation: 2}); err != nil {
		t.Fatalf("Attach: %v", err)
	}
	if gotAttach.GetHostId() != "h1" || gotAttach.GetGeneration() != 2 {
		t.Fatalf("attach = %+v", &gotAttach)
	}
	if err := client.Close(context.Background(), &whalereinv1.HostRouteClose{HostId: "h1", NodeId: "node-1", Generation: 2}); err != nil {
		t.Fatalf("Close: %v", err)
	}
	if gotClose.GetHostId() != "h1" {
		t.Fatalf("close = %+v", &gotClose)
	}
	ack, err := client.Inventory(context.Background(), "node-1", "inc-1", []*whalereinv1.HostRoute{{HostId: "h1", Generation: 2}})
	if err != nil || ack.GetInventorySequence() != 7 || len(ack.GetRoutes()) != 1 {
		t.Fatalf("Inventory: ack=%+v err=%v", ack, err)
	}
}

func TestAttachAndCloseMapRefusedOutcomesAndStatuses(t *testing.T) {
	var mode atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/api/v1/nodes/routes/attach":
			switch mode.Load() {
			case 0:
				out, _ := protojson.Marshal(&whalereinv1.HostRouteAttachReceipt{
					Outcome: whalereinv1.RouteOutcome_ROUTE_REFUSED,
				})
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write(out)
			case 1:
				http.Error(w, "conflict", http.StatusConflict)
			case 2:
				http.Error(w, "forbidden", http.StatusForbidden)
			case 3:
				http.Error(w, "unavailable", http.StatusServiceUnavailable)
			}
		case "/api/v1/nodes/routes/close":
			out, _ := protojson.Marshal(&whalereinv1.HostRouteCloseReceipt{
				Outcome: whalereinv1.RouteOutcome_ROUTE_CONFLICT,
			})
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(out)
		}
	}))
	defer srv.Close()

	client, err := New(Config{BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1"})
	if err != nil {
		t.Fatal(err)
	}
	req := &whalereinv1.HostRouteAttach{HostId: "h1", NodeId: "node-1", Generation: 1}
	for _, m := range []int32{0, 1, 2} {
		mode.Store(m)
		if err := client.Attach(context.Background(), req); !errors.Is(err, route.ErrRouteAttachRefused) {
			t.Fatalf("mode %d: err = %v, want ErrRouteAttachRefused", m, err)
		}
	}
	mode.Store(3)
	if err := client.Attach(context.Background(), req); err == nil || errors.Is(err, route.ErrRouteAttachRefused) {
		t.Fatalf("503 attach should be transient, got %v", err)
	}
	if err := client.Close(context.Background(), &whalereinv1.HostRouteClose{HostId: "h1", NodeId: "node-1", Generation: 1}); err == nil {
		t.Fatal("conflict close receipt must return error")
	}
}

func TestRunTriggerAndSetDraining(t *testing.T) {
	var mu sync.Mutex
	var seen []HeartbeatRequest
	gotDrain := make(chan struct{}, 1)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var hb HeartbeatRequest
		_ = json.NewDecoder(r.Body).Decode(&hb)
		mu.Lock()
		seen = append(seen, hb)
		mu.Unlock()
		if hb.Draining {
			select {
			case gotDrain <- struct{}{}:
			default:
			}
		}
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{PlacementEligible: !hb.Draining, ReportIntervalMs: 600000})
	}))
	defer srv.Close()

	client, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Interval: time.Hour,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		client.Run(ctx)
		close(done)
	}()

	client.SetDraining(true)
	select {
	case <-gotDrain:
	case <-time.After(2 * time.Second):
		t.Fatal("SetDraining did not trigger heartbeat")
	}
	cancel()
	<-done

	mu.Lock()
	defer mu.Unlock()
	if len(seen) == 0 || !seen[len(seen)-1].Draining {
		t.Fatalf("seen heartbeats = %+v", seen)
	}
}

func TestControlValidationNilAndErrorPaths(t *testing.T) {
	if _, err := New(Config{}); err == nil {
		t.Fatal("expected error for empty config")
	}
	if _, err := New(Config{BaseURL: "ftp://bad", Token: "t", NodeID: "n"}); err == nil {
		t.Fatal("expected error for non-http URL")
	}
	var nilClient *Client
	nilClient.SetDraining(true)
	nilClient.Trigger()

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/api/v1/nodes/heartbeat":
			_ = json.NewEncoder(w).Encode(HeartbeatResponse{PlacementEligible: true})
		default:
			http.Error(w, "boom", http.StatusInternalServerError)
		}
	}))
	defer srv.Close()

	enforcedAt := time.Date(2026, 5, 1, 0, 0, 0, 0, time.UTC)
	onSuccessCalled := false
	client, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1",
		Store: fakeSnapshotStore{
			enrollments: []store.ExternalEnrollment{{
				HostID: "h-offline", WorkspaceID: "ws-1", State: "disabled", RemovalEnforcedAt: &enforcedAt,
			}},
		},
		Presence:  fakePresence{online: map[string]bool{"h-offline": false}},
		OnSuccess: func(time.Time) { onSuccessCalled = true },
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Register(context.Background()); err != nil || !onSuccessCalled {
		t.Fatalf("Register err=%v onSuccess=%v", err, onSuccessCalled)
	}
	if err := client.Attach(context.Background(), nil); err == nil {
		t.Fatal("expected error for nil attach")
	}
	if err := client.Close(context.Background(), nil); err == nil {
		t.Fatal("expected error for nil close")
	}
	if _, err := client.Inventory(context.Background(), "node-1", "inc-1", nil); err == nil {
		t.Fatal("expected 500 inventory error")
	}
}

// TestRunClampsTheReportedIntervalAndStopsDuringTriggerDebounce proves an
// oversized Central interval is clamped and a cancellation during the
// coalescing window ends Run without an extra heartbeat.
func TestRunClampsTheReportedIntervalAndStopsDuringTriggerDebounce(t *testing.T) {
	var mu sync.Mutex
	heartbeats := 0
	first := make(chan struct{}, 1)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		heartbeats++
		mu.Unlock()
		select {
		case first <- struct{}{}:
		default:
		}
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{PlacementEligible: true, ReportIntervalMs: 999999999})
	}))
	defer srv.Close()

	healthCalls := 0
	evictErr := errors.New("evict failed")
	client, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Interval: time.Hour,
		Health:       func(context.Context) Health { healthCalls++; return Health{Ready: true} },
		OnEvictHosts: func(context.Context, []string, time.Time) error { return evictErr },
		OnSuccess:    func(time.Time) {},
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		client.Run(ctx)
		close(done)
	}()
	select {
	case <-first:
	case <-time.After(3 * time.Second):
		t.Fatal("Run did not send the first heartbeat")
	}
	// Coalesce a burst, then cancel inside the debounce window.
	client.Trigger()
	time.Sleep(20 * time.Millisecond)
	cancel()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("Run did not stop during the debounce")
	}
	if healthCalls == 0 {
		t.Fatal("health sampler was not called")
	}
	mu.Lock()
	defer mu.Unlock()
	if heartbeats != 1 {
		t.Fatalf("heartbeats = %d, want one before the debounce", heartbeats)
	}
}

func TestHeartbeatSequenceAdvancesAcrossRestarts(t *testing.T) {
	var sequences []uint64
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req HeartbeatRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Errorf("decode heartbeat: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		sequences = append(sequences, req.Health.Sequence)
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{ReportIntervalMs: 30_000})
	}))
	defer srv.Close()

	clock := time.Date(2026, 12, 15, 16, 0, 0, 0, time.UTC)
	first, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Incarnation: "1",
		Now: func() time.Time { return clock },
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := first.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}
	if _, err := first.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}

	// A restarted process with the same incarnation starts after the previous
	// process's sequence instead of resetting to 1.
	clock = clock.Add(5 * time.Second)
	restarted, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Incarnation: "1",
		Now: func() time.Time { return clock },
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := restarted.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(sequences) != 3 {
		t.Fatalf("sequences = %v, want 3 entries", sequences)
	}
	if !(sequences[0] < sequences[1] && sequences[1] < sequences[2]) {
		t.Fatalf("sequences not strictly increasing across restart: %v", sequences)
	}
}

func TestHeartbeatSequenceUsesDurableStoreAcrossClockRollback(t *testing.T) {
	var sequences []uint64
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req HeartbeatRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Errorf("decode heartbeat: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		sequences = append(sequences, req.Health.Sequence)
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{ReportIntervalMs: 30_000})
	}))
	defer srv.Close()

	sequence := &atomic.Uint64{}
	store := fakeSnapshotStore{sequence: sequence}
	clock := time.Date(2026, 12, 15, 16, 0, 0, 0, time.UTC)
	first, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Incarnation: "1",
		Now:   func() time.Time { return clock },
		Store: store,
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := first.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}

	// A restart with the same incarnation but a backdated wall clock must use
	// the durable sequence instead of regressing below the previous report.
	clock = clock.Add(-5 * time.Minute)
	restarted, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Incarnation: "1",
		Now:   func() time.Time { return clock },
		Store: store,
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := restarted.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(sequences) != 2 || !(sequences[0] < sequences[1]) {
		t.Fatalf("durable heartbeat sequence regressed across clock rollback: %v", sequences)
	}
}

func TestHeartbeatSequenceFallsBackWhenStoreFails(t *testing.T) {
	var sequences []uint64
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req HeartbeatRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Errorf("decode heartbeat: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		sequences = append(sequences, req.Health.Sequence)
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{ReportIntervalMs: 30_000})
	}))
	defer srv.Close()

	clock := time.Date(2026, 12, 15, 16, 0, 0, 0, time.UTC)
	store := &failingSequenceStore{first: uint64(clock.UnixMilli() + 1_000_000)}
	var logs bytes.Buffer
	client, err := New(Config{
		BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1", Incarnation: "1",
		Now:    func() time.Time { return clock },
		Store:  store,
		Logger: slog.New(slog.NewTextHandler(&logs, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := client.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}
	// The store fails from the second call on and the wall clock rolls back.
	// The heartbeat must still go out, with a sequence above the last durable
	// one, and the failure must surface as a warning rather than an error.
	clock = clock.Add(-5 * time.Minute)
	if _, err := client.Heartbeat(context.Background()); err != nil {
		t.Fatalf("heartbeat failed after the sequence store error: %v", err)
	}
	if len(sequences) != 2 {
		t.Fatalf("heartbeats after the sequence store error = %v, want 2", sequences)
	}
	if sequences[1] <= sequences[0] {
		t.Fatalf("fallback sequence %d did not advance past %d", sequences[1], sequences[0])
	}
	logged := logs.String()
	if !strings.Contains(logged, "level=WARN") ||
		!strings.Contains(logged, "sequence store failed") ||
		!strings.Contains(logged, "using in-process sequence") {
		t.Fatalf("sequence-store failure was not logged as a fallback warning: %q", logged)
	}
}

// TestHeartbeatStoresTheAdvertisedUsageReportInterval proves a heartbeat's
// reportIntervalMs is retained for the meter reporter, so the near-quota
// tightening Central advertises actually reaches the usage report cadence.
func TestHeartbeatStoresTheAdvertisedUsageReportInterval(t *testing.T) {
	var mu sync.Mutex
	advertised := int64(0)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		mu.Lock()
		interval := advertised
		mu.Unlock()
		_ = json.NewEncoder(w).Encode(HeartbeatResponse{PlacementEligible: true, ReportIntervalMs: interval})
	}))
	defer srv.Close()

	client, err := New(Config{BaseURL: srv.URL, Token: "tok-1", NodeID: "node-1"})
	if err != nil {
		t.Fatal(err)
	}
	var nilClient *Client
	if got := nilClient.ReportIntervalHint(); got != 0 {
		t.Fatalf("nil client usage report hint = %s, want 0", got)
	}
	if got := client.ReportIntervalHint(); got != 0 {
		t.Fatalf("initial usage report hint = %s, want 0", got)
	}
	set := func(ms int64) {
		t.Helper()
		mu.Lock()
		advertised = ms
		mu.Unlock()
		if _, err := client.Heartbeat(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	set(60_000)
	if got := client.ReportIntervalHint(); got != time.Minute {
		t.Fatalf("default usage report hint = %s, want 1m", got)
	}
	set(10_000)
	if got := client.ReportIntervalHint(); got != 10*time.Second {
		t.Fatalf("near-quota usage report hint = %s, want 10s", got)
	}
	set(0)
	if got := client.ReportIntervalHint(); got != 10*time.Second {
		t.Fatalf("usage report hint after an absent value = %s, want the last 10s", got)
	}
	set(999_999_999)
	if got := client.ReportIntervalHint(); got != 5*time.Minute {
		t.Fatalf("clamped usage report hint = %s, want 5m", got)
	}
	set(500)
	if got := client.ReportIntervalHint(); got != 5*time.Minute {
		t.Fatalf("sub-second usage report hint = %s, want the last 5m", got)
	}
}

// TestHeartbeatStaleSequenceRejectionReturnsErrorAndSkipsOnSuccess proves that
// a 200 OK heartbeat carrying rejectionReason="stale_sequence" is treated as a
// rejected state sync (logging a warning, returning an error, and skipping
// OnSuccess) rather than a healthy success.
func TestHeartbeatStaleSequenceRejectionReturnsErrorAndSkipsOnSuccess(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"placementEligible":false,"rejectionReason":"stale_sequence"}`))
	}))
	defer srv.Close()

	var logs bytes.Buffer
	onSuccessCalled := false
	client, err := New(Config{
		BaseURL:   srv.URL,
		Token:     "tok-1",
		NodeID:    "node-1",
		Logger:    slog.New(slog.NewTextHandler(&logs, nil)),
		OnSuccess: func(time.Time) { onSuccessCalled = true },
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.Heartbeat(context.Background())
	if !errors.Is(err, ErrHeartbeatRejected) {
		t.Fatalf("Heartbeat err = %v, want ErrHeartbeatRejected for stale_sequence", err)
	}
	if onSuccessCalled {
		t.Fatal("OnSuccess fired despite stale_sequence rejection")
	}
	if !strings.Contains(logs.String(), "level=WARN") || !strings.Contains(logs.String(), "stale_sequence") {
		t.Fatalf("expected warning log mentioning stale_sequence, got %q", logs.String())
	}

	// Non-stale placement eligibility reasons (e.g. draining) are still
	// accepted heartbeats and must fire OnSuccess.
	drainSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"placementEligible":false,"rejectionReason":"draining"}`))
	}))
	defer drainSrv.Close()
	drainSuccess := false
	drainClient, err := New(Config{
		BaseURL:   drainSrv.URL,
		Token:     "tok-1",
		NodeID:    "node-1",
		OnSuccess: func(time.Time) { drainSuccess = true },
	})
	if err != nil {
		t.Fatal(err)
	}
	resp, err := drainClient.Heartbeat(context.Background())
	if err != nil || resp.PlacementEligible || resp.RejectionReason != "draining" || !drainSuccess {
		t.Fatalf("draining heartbeat: resp=%+v err=%v onSuccess=%v", resp, err, drainSuccess)
	}
}
