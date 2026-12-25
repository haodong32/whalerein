package alerts

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

func validSignal(hostID, routeKey string) Signal {
	return Signal{
		HostID:          hostID,
		RouteKey:        routeKey,
		EventID:         strings.Repeat("b", 32),
		Phase:           PhaseAwaitingApproval,
		PendingCount:    1,
		TimestampUnixMs: 1_798_000_000_123,
		RelayVersion:    RelayVersion,
	}
}

func testClient(t *testing.T, cfg Config) *Client {
	t.Helper()
	cfg.Sleep = func(context.Context, time.Duration) {}
	client, err := New(cfg)
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	return client
}

func TestValidateRejectsMalformedSignals(t *testing.T) {
	base := validSignal("h", strings.Repeat("a", 32))
	cases := []struct {
		name   string
		mutate func(*Signal)
	}{
		{"empty host", func(s *Signal) { s.HostID = " " }},
		{"short route key", func(s *Signal) { s.RouteKey = "abc" }},
		{"uppercase route key", func(s *Signal) { s.RouteKey = strings.Repeat("A", 32) }},
		{"non-hex event id", func(s *Signal) { s.EventID = strings.Repeat("g", 32) }},
		{"unknown phase", func(s *Signal) { s.Phase = "started" }},
		{"old epoch", func(s *Signal) { s.RelayVersion = 5 }},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			signal := base
			test.mutate(&signal)
			if err := signal.Validate(); !errors.Is(err, ErrInvalidSignal) {
				t.Fatalf("error = %v", err)
			}
		})
	}
	if err := base.Validate(); err != nil {
		t.Fatalf("valid signal rejected: %v", err)
	}
}

func TestNewRejectsMissingConfiguration(t *testing.T) {
	if _, err := New(Config{}); err == nil {
		t.Fatal("empty config accepted")
	}
	if _, err := New(Config{BaseURL: "not-a-url", Token: "t"}); err == nil {
		t.Fatal("relative base URL accepted")
	}
	if _, err := New(Config{BaseURL: "ftp://cloud", Token: "t"}); err == nil {
		t.Fatal("non-http base URL accepted")
	}
	if _, err := New(Config{BaseURL: "https://cloud"}); err == nil {
		t.Fatal("missing token accepted")
	}
}

func TestEnqueueCoalescesByHostAndRouteKeyKeepingNewest(t *testing.T) {
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
	route := strings.Repeat("a", 32)
	if !client.Enqueue(validSignal("h", route)) {
		t.Fatal("first enqueue rejected")
	}
	updated := validSignal("h", route)
	updated.Phase = PhaseCompleted
	updated.PendingCount = 0
	if !client.Enqueue(updated) {
		t.Fatal("coalesced enqueue rejected")
	}
	if client.Pending() != 1 {
		t.Fatalf("pending = %d, want 1", client.Pending())
	}
	next, ok := client.next()
	if !ok || next.Phase != PhaseCompleted || next.PendingCount != 0 {
		t.Fatalf("coalesced signal = %+v", next)
	}
	if client.Pending() != 0 {
		t.Fatalf("pending after take = %d", client.Pending())
	}
	// A different host or route key is a distinct entry.
	if !client.Enqueue(validSignal("h2", route)) || !client.Enqueue(validSignal("h", strings.Repeat("c", 32))) {
		t.Fatal("distinct enqueue rejected")
	}
	if client.Pending() != 2 {
		t.Fatalf("pending = %d, want 2", client.Pending())
	}
}

func TestEnqueueDropsOnOverflowAndInvalidInput(t *testing.T) {
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t", QueueLimit: 2})
	if !client.Enqueue(validSignal("h", strings.Repeat("a", 32))) {
		t.Fatal("first enqueue rejected")
	}
	if !client.Enqueue(validSignal("h", strings.Repeat("b", 32))) {
		t.Fatal("second enqueue rejected")
	}
	if client.Enqueue(validSignal("h", strings.Repeat("c", 32))) {
		t.Fatal("overflow enqueue accepted")
	}
	if client.Pending() != 2 || client.Dropped() != 1 {
		t.Fatalf("pending=%d dropped=%d", client.Pending(), client.Dropped())
	}
	// Replacing an existing key still fits at the limit.
	if !client.Enqueue(validSignal("h", strings.Repeat("a", 32))) {
		t.Fatal("coalescing enqueue rejected at the limit")
	}
	bad := validSignal("h", "short")
	if client.Enqueue(bad) {
		t.Fatal("invalid signal accepted")
	}
	if client.Dropped() != 2 {
		t.Fatalf("dropped = %d", client.Dropped())
	}
}

func TestRunOncePostsExactlyTheCloudPayload(t *testing.T) {
	type captured struct {
		method      string
		path        string
		authoriz    string
		contentType string
		body        map[string]any
	}
	requests := make(chan captured, 1)
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		raw, _ := io.ReadAll(request.Body)
		var body map[string]any
		if err := json.Unmarshal(raw, &body); err != nil {
			t.Errorf("body is not JSON: %v", err)
		}
		requests <- captured{
			method: request.Method, path: request.URL.Path,
			authoriz:    request.Header.Get("Authorization"),
			contentType: request.Header.Get("Content-Type"),
			body:        body,
		}
		writer.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()

	client := testClient(t, Config{BaseURL: server.URL + "/", Token: "node-secret"})
	signal := validSignal("host-1", strings.Repeat("a", 32))
	signal.Phase = PhaseAwaitingQuestion
	signal.PendingCount = 3
	if !client.Enqueue(signal) {
		t.Fatal("enqueue rejected")
	}
	if !client.RunOnce(context.Background()) {
		t.Fatal("RunOnce delivered nothing")
	}
	if client.Sent() != 1 {
		t.Fatalf("sent = %d", client.Sent())
	}
	got := <-requests
	if got.method != http.MethodPost || got.path != "/api/v1/nodes/session-alerts" {
		t.Fatalf("request = %s %s", got.method, got.path)
	}
	if got.authoriz != "Bearer node-secret" {
		t.Fatalf("authorization = %q", got.authoriz)
	}
	if got.contentType != "application/json" {
		t.Fatalf("content type = %q", got.contentType)
	}
	want := map[string]any{
		"host_id":           "host-1",
		"route_key":         strings.Repeat("a", 32),
		"event_id":          strings.Repeat("b", 32),
		"phase":             "awaiting_question",
		"pending_count":     float64(3),
		"timestamp_unix_ms": float64(1_798_000_000_123),
		"relay_version":     float64(6),
	}
	if len(got.body) != len(want) {
		t.Fatalf("payload keys = %v", got.body)
	}
	for key, value := range want {
		if got.body[key] != value {
			t.Fatalf("%s = %v, want %v", key, got.body[key], value)
		}
	}
	if client.RunOnce(context.Background()) {
		t.Fatal("RunOnce drained a non-empty queue")
	}
}

func serverReturning(status int) *httptest.Server {
	return httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		writer.WriteHeader(status)
	}))
}

func TestDeliveryRetriesOnceOnlyForAttentionAndTerminal(t *testing.T) {
	for _, test := range []struct {
		phase        string
		wantRequests int32
	}{
		{PhaseAwaitingApproval, 2},
		{PhaseAwaitingQuestion, 2},
		{PhaseCompleted, 2},
		{PhaseFailed, 2},
		{PhaseRunning, 1},
	} {
		t.Run(test.phase, func(t *testing.T) {
			var requests atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
				requests.Add(1)
				writer.WriteHeader(http.StatusServiceUnavailable)
			}))
			defer server.Close()
			client := testClient(t, Config{BaseURL: server.URL, Token: "t"})
			signal := validSignal("h", strings.Repeat("a", 32))
			signal.Phase = test.phase
			client.deliver(context.Background(), signal)
			if requests.Load() != test.wantRequests {
				t.Fatalf("requests = %d, want %d", requests.Load(), test.wantRequests)
			}
			if client.Failed() != 1 {
				t.Fatalf("failed = %d", client.Failed())
			}
		})
	}
}

func TestDeliveryDoesNotRetryDefinitiveClientErrors(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		requests.Add(1)
		writer.WriteHeader(http.StatusBadRequest)
	}))
	defer server.Close()
	client := testClient(t, Config{BaseURL: server.URL, Token: "t"})
	signal := validSignal("h", strings.Repeat("a", 32))
	signal.Phase = PhaseAwaitingApproval
	client.deliver(context.Background(), signal)
	if requests.Load() != 1 || client.Failed() != 1 {
		t.Fatalf("requests = %d failed = %d", requests.Load(), client.Failed())
	}
}

func TestDeliveryTimesOutWithinTheBoundedRequest(t *testing.T) {
	blocked := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(_ http.ResponseWriter, request *http.Request) {
		select {
		case <-blocked:
		case <-request.Context().Done():
		}
	}))
	defer server.Close()
	defer close(blocked)
	client := testClient(t, Config{BaseURL: server.URL, Token: "t", Timeout: 25 * time.Millisecond})
	signal := validSignal("h", strings.Repeat("a", 32))
	signal.Phase = PhaseRunning
	started := time.Now()
	client.deliver(context.Background(), signal)
	if elapsed := time.Since(started); elapsed > time.Second {
		t.Fatalf("delivery exceeded the request timeout: %v", elapsed)
	}
	if client.Failed() != 1 {
		t.Fatalf("failed = %d", client.Failed())
	}
}

func TestEnqueueNeverBlocksWhenTheQueueIsFull(t *testing.T) {
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t", QueueLimit: 1})
	if !client.Enqueue(validSignal("h", strings.Repeat("a", 32))) {
		t.Fatal("first enqueue rejected")
	}
	done := make(chan bool, 1)
	go func() {
		// A full queue must answer immediately with a drop instead of waiting
		// for the worker, which is what keeps the WebSocket data plane free.
		done <- client.Enqueue(validSignal("h", strings.Repeat("b", 32)))
	}()
	select {
	case accepted := <-done:
		if accepted {
			t.Fatal("overflow enqueue accepted")
		}
	case <-time.After(250 * time.Millisecond):
		t.Fatal("Enqueue blocked on a full queue")
	}
}

func TestRunDeliversQueuedSignalsUntilCancelled(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		requests.Add(1)
		writer.WriteHeader(http.StatusOK)
	}))
	defer server.Close()
	client := testClient(t, Config{BaseURL: server.URL, Token: "t"})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	finished := make(chan struct{})
	go func() {
		client.Run(ctx)
		close(finished)
	}()
	for _, route := range []string{strings.Repeat("a", 32), strings.Repeat("b", 32)} {
		if !client.Enqueue(validSignal("h", route)) {
			t.Fatal("enqueue rejected")
		}
	}
	deadline := time.Now().Add(2 * time.Second)
	for client.Sent() < 2 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	if client.Sent() != 2 || requests.Load() != 2 {
		t.Fatalf("sent = %d requests = %d", client.Sent(), requests.Load())
	}
	cancel()
	select {
	case <-finished:
	case <-time.After(2 * time.Second):
		t.Fatal("Run did not stop after cancellation")
	}
}

func TestSignalFromProtoMapsTheWirePhaseAndVerifiedHost(t *testing.T) {
	cases := map[whalereinv1.SessionAlertPhase]string{
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING:           PhaseRunning,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_APPROVAL: PhaseAwaitingApproval,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_QUESTION: PhaseAwaitingQuestion,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_COMPLETED:         PhaseCompleted,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_FAILED:            PhaseFailed,
	}
	for phase, name := range cases {
		converted, ok := SignalFromProto("verified-host", &whalereinv1.SessionAlertSignal{
			// The frame field is ignored in favor of the authenticated principal.
			HostId: "frame-host", RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
			Phase: phase, PendingCount: 2, TimestampUnixMs: 7, RelayVersion: RelayVersion,
		})
		if !ok {
			t.Fatalf("phase %s rejected", name)
		}
		if converted.HostID != "verified-host" || converted.Phase != name {
			t.Fatalf("converted = %+v", converted)
		}
	}
	for _, signal := range []*whalereinv1.SessionAlertSignal{
		nil,
		{Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_UNSPECIFIED},
		{
			HostId: "h", RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
			Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING, RelayVersion: 5,
		},
	} {
		if _, ok := SignalFromProto("h", signal); ok {
			t.Fatalf("invalid signal accepted: %+v", signal)
		}
	}
}

// TestConcurrentEnqueueCoalesceIsRaceFree exercises the queue from many
// producers while one consumer drains it; -race covers the locking contract.
func TestConcurrentEnqueueCoalesceIsRaceFree(t *testing.T) {
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
	var wait sync.WaitGroup
	for producer := 0; producer < 8; producer++ {
		wait.Add(1)
		go func(producer int) {
			defer wait.Done()
			for index := 0; index < 100; index++ {
				signal := validSignal("h", strings.Repeat("a", 32))
				signal.PendingCount = uint32(producer*100 + index)
				client.Enqueue(signal)
			}
		}(producer)
	}
	wait.Add(1)
	go func() {
		defer wait.Done()
		for index := 0; index < 100; index++ {
			client.next()
		}
	}()
	wait.Wait()
	if client.Pending() > 1 {
		t.Fatalf("coalesced pending = %d", client.Pending())
	}
}

func TestHandleEnqueuesOnlyValidatedSignals(t *testing.T) {
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
	valid := &whalereinv1.SessionAlertSignal{
		HostId: "frame-host", RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
		Phase:        whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_APPROVAL,
		PendingCount: 1, TimestampUnixMs: 9, RelayVersion: RelayVersion,
	}
	client.Handle(context.Background(), "verified-host", valid)
	if client.Pending() != 1 || client.Dropped() != 0 {
		t.Fatalf("pending = %d dropped = %d", client.Pending(), client.Dropped())
	}
	next, ok := client.next()
	if !ok || next.HostID != "verified-host" || next.Phase != PhaseAwaitingApproval {
		t.Fatalf("handled signal = %+v", next)
	}
	client.Handle(context.Background(), "verified-host", &whalereinv1.SessionAlertSignal{
		HostId: "h", RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
		Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_UNSPECIFIED, RelayVersion: RelayVersion,
	})
	client.Handle(context.Background(), "verified-host", nil)
	if client.Dropped() != 2 {
		t.Fatalf("dropped = %d", client.Dropped())
	}
	var absent *Client
	absent.Handle(context.Background(), "h", valid)
}

func TestNextReleasesOrderBackingArrayWhenDrained(t *testing.T) {
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
	for _, ch := range []string{"a", "b", "c"} {
		if !client.Enqueue(validSignal("h", strings.Repeat(ch, 32))) {
			t.Fatalf("enqueue %s rejected", ch)
		}
	}
	for i := 0; i < 3; i++ {
		if _, ok := client.next(); !ok {
			t.Fatalf("expected signal %d", i)
		}
	}
	client.mu.Lock()
	orderCap := cap(client.order)
	orderNil := client.order == nil
	client.mu.Unlock()
	if !orderNil || orderCap != 0 {
		t.Fatalf("order not released after drain: nil=%v cap=%d", orderNil, orderCap)
	}
}
