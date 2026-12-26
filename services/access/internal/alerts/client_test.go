package alerts

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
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

// TestEnqueueCoalescesByHostAndRouteKeyKeepingNewest pins the direction where a
// terminal transition supersedes a pending attention state for the same pair
// (one terminal signal leaves). The reverse direction, retaining an undelivered
// terminal against a newer running/attention state, is pinned by
// TestEnqueueCoalescesStateSignalsButNeverWithdrawsATerminalAlert.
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

func eventHex(ordinal int) string { return fmt.Sprintf("%032x", ordinal) }

// terminalBacklogCap is the independently expected per-pair bound on pending
// signals (one terminal barrier per completed/failed transition plus the latest
// state signal).
const terminalBacklogCap = 8

// phaseSignal builds one validated signal for a route with a distinct event id
// derived from ordinal, so tests can assert which transition was delivered.
func phaseSignal(hostID, route, phase string, ordinal int) Signal {
	signal := validSignal(hostID, route)
	signal.Phase = phase
	signal.EventID = eventHex(ordinal)
	return signal
}

// TestEnqueueCoalescesStateSignalsButNeverWithdrawsATerminalAlert pins the
// coalescing contract: running/attention are latest-state signals, but an
// undelivered terminal transition is an alert event that a later signal must not
// replace. A terminal is only superseded by nothing; only state signals waiting
// behind it coalesce.
func TestEnqueueCoalescesStateSignalsButNeverWithdrawsATerminalAlert(t *testing.T) {
	route := strings.Repeat("a", 32)
	type step struct {
		phase   string
		ordinal int
	}
	terminalFirst := []step{{PhaseCompleted, 1}, {PhaseRunning, 2}}
	cases := []struct {
		name  string
		input []step
		want  []step
	}{
		{
			// The reported failure: a completed alert is still pending when
			// the next turn's running heartbeat arrives.
			name:  "terminal then running keeps both in order",
			input: []step{{PhaseCompleted, 1}, {PhaseRunning, 2}},
			want:  terminalFirst,
		},
		{
			name:  "failed then attention keeps both in order",
			input: []step{{PhaseFailed, 1}, {PhaseAwaitingApproval, 2}},
			want:  []step{{PhaseFailed, 1}, {PhaseAwaitingApproval, 2}},
		},
		{
			name:  "two terminal transitions are both delivered",
			input: []step{{PhaseCompleted, 1}, {PhaseCompleted, 2}},
			want:  []step{{PhaseCompleted, 1}, {PhaseCompleted, 2}},
		},
		{
			name:  "attention then attention coalesces to the latest",
			input: []step{{PhaseAwaitingApproval, 1}, {PhaseAwaitingQuestion, 2}},
			want:  []step{{PhaseAwaitingQuestion, 2}},
		},
		{
			// A running signal after an attention phase is the documented
			// desktop-resolved withdrawal; the stale attention is not sent.
			name:  "attention then running is the withdrawal",
			input: []step{{PhaseAwaitingApproval, 1}, {PhaseRunning, 2}},
			want:  []step{{PhaseRunning, 2}},
		},
		{
			name:  "running then running coalesces to the latest",
			input: []step{{PhaseRunning, 1}, {PhaseRunning, 2}},
			want:  []step{{PhaseRunning, 2}},
		},
		{
			name:  "attention then terminal supersedes the state",
			input: []step{{PhaseAwaitingQuestion, 1}, {PhaseFailed, 2}},
			want:  []step{{PhaseFailed, 2}},
		},
		{
			name:  "running then terminal supersedes the state",
			input: []step{{PhaseRunning, 1}, {PhaseCompleted, 2}},
			want:  []step{{PhaseCompleted, 2}},
		},
		{
			name:  "running after a terminal coalesces with the later state",
			input: []step{{PhaseCompleted, 1}, {PhaseRunning, 2}, {PhaseRunning, 3}},
			want:  []step{{PhaseCompleted, 1}, {PhaseRunning, 3}},
		},
		{
			name:  "attention after a terminal replaces the later running state",
			input: []step{{PhaseCompleted, 1}, {PhaseRunning, 2}, {PhaseAwaitingApproval, 3}},
			want:  []step{{PhaseCompleted, 1}, {PhaseAwaitingApproval, 3}},
		},
		{
			name:  "terminal after terminal and running replaces only the state",
			input: []step{{PhaseCompleted, 1}, {PhaseRunning, 2}, {PhaseFailed, 3}},
			want:  []step{{PhaseCompleted, 1}, {PhaseFailed, 3}},
		},
		{
			name:  "withdrawal after a terminal keeps the terminal",
			input: []step{{PhaseFailed, 1}, {PhaseAwaitingQuestion, 2}, {PhaseRunning, 3}},
			want:  []step{{PhaseFailed, 1}, {PhaseRunning, 3}},
		},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
			for _, input := range test.input {
				if !client.Enqueue(phaseSignal("h", route, input.phase, input.ordinal)) {
					t.Fatalf("enqueue %s(%d) rejected", input.phase, input.ordinal)
				}
			}
			var got []step
			for {
				signal, ok := client.next()
				if !ok {
					break
				}
				got = append(got, step{phase: signal.Phase, ordinal: ordinalFromEventHex(t, signal.EventID)})
			}
			if len(got) != len(test.want) {
				t.Fatalf("delivered %v, want %v", got, test.want)
			}
			for index := range test.want {
				if got[index] != test.want[index] {
					t.Fatalf("delivered %v, want %v", got, test.want)
				}
			}
			if client.Pending() != 0 || client.Dropped() != 0 {
				t.Fatalf("pending=%d dropped=%d after drain", client.Pending(), client.Dropped())
			}
		})
	}
}

func ordinalFromEventHex(t *testing.T, value string) int {
	t.Helper()
	var ordinal int
	if _, err := fmt.Sscanf(value, "%x", &ordinal); err != nil {
		t.Fatalf("event id %q is not the test ordinal: %v", value, err)
	}
	return ordinal
}

// TestPendingTerminalSurvivesACloudFailureAndRetry reproduces the reported
// user-visible sequence deterministically: the worker's first delivery attempt
// for one route is blocked and fails with 503, so it retries. While it retries,
// a completed transition and then the next turn's running heartbeat arrive for
// a second route. Once Cloud recovers, both transitions for that second route
// must be posted in order; the pending terminal alert must not be replaced by
// the newer running signal.
func TestPendingTerminalSurvivesACloudFailureAndRetry(t *testing.T) {
	routeRetry := strings.Repeat("a", 32)
	routeTerminal := strings.Repeat("b", 32)
	type posted struct {
		route   string
		eventID string
		phase   string
	}
	var (
		mu       sync.Mutex
		attempts = map[string]int{}
		accepted []posted
	)
	firstAttempt := make(chan struct{})
	release := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		raw, _ := io.ReadAll(request.Body)
		var body struct {
			RouteKey string `json:"route_key"`
			EventID  string `json:"event_id"`
			Phase    string `json:"phase"`
		}
		if err := json.Unmarshal(raw, &body); err != nil {
			writer.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		attempts[body.RouteKey]++
		attempt := attempts[body.RouteKey]
		mu.Unlock()
		if body.RouteKey == routeRetry && attempt == 1 {
			close(firstAttempt)
			<-release
			writer.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		mu.Lock()
		accepted = append(accepted, posted{route: body.RouteKey, eventID: body.EventID, phase: body.Phase})
		mu.Unlock()
		writer.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()

	client := testClient(t, Config{BaseURL: server.URL, Token: "t"})
	if !client.Enqueue(phaseSignal("h", routeRetry, PhaseAwaitingApproval, 1)) {
		t.Fatal("retry-route signal rejected")
	}
	runDone := make(chan bool, 1)
	go func() { runDone <- client.RunOnce(context.Background()) }()
	select {
	case <-firstAttempt:
	case <-time.After(5 * time.Second):
		t.Fatal("first delivery attempt did not reach Cloud")
	}
	if !client.Enqueue(phaseSignal("h", routeTerminal, PhaseCompleted, 2)) {
		t.Fatal("terminal signal rejected")
	}
	if !client.Enqueue(phaseSignal("h", routeTerminal, PhaseRunning, 3)) {
		t.Fatal("running signal rejected")
	}
	close(release)
	select {
	case delivered := <-runDone:
		if !delivered {
			t.Fatal("retried signal was not delivered")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("retry did not finish")
	}
	for client.RunOnce(context.Background()) {
	}

	mu.Lock()
	defer mu.Unlock()
	if attempts[routeRetry] != 2 {
		t.Fatalf("retry attempts = %d, want 2", attempts[routeRetry])
	}
	var terminalDelivered []posted
	for _, item := range accepted {
		if item.route == routeTerminal {
			terminalDelivered = append(terminalDelivered, item)
		}
	}
	want := []posted{
		{route: routeTerminal, eventID: eventHex(2), phase: PhaseCompleted},
		{route: routeTerminal, eventID: eventHex(3), phase: PhaseRunning},
	}
	if len(terminalDelivered) != len(want) {
		t.Fatalf("terminal-route deliveries = %+v, want %+v (accepted=%+v)", terminalDelivered, want, accepted)
	}
	for index := range want {
		if terminalDelivered[index] != want[index] {
			t.Fatalf("terminal-route deliveries = %+v, want %+v", terminalDelivered, want)
		}
	}
	if client.Sent() != 3 || client.Failed() != 0 || client.Dropped() != 0 {
		t.Fatalf("sent=%d failed=%d dropped=%d", client.Sent(), client.Failed(), client.Dropped())
	}
}

// TestInFlightRetryDeliversNewerWithdrawalAfterTheOlderSignal pins the ordering
// the previous slice left unasserted: a newer signal enqueued while an older
// attempt is in its retry sleep is delivered after that older attempt, and the
// newer final state is preserved. (The in-flight attempt is never replaced
// because it is not in the pending queue.)
func TestInFlightRetryDeliversNewerWithdrawalAfterTheOlderSignal(t *testing.T) {
	route := strings.Repeat("a", 32)
	var (
		mu       sync.Mutex
		attempts int
		accepted []string
	)
	firstAttempt := make(chan struct{})
	release := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		var body struct {
			EventID string `json:"event_id"`
		}
		_ = json.NewDecoder(request.Body).Decode(&body)
		mu.Lock()
		attempts++
		attempt := attempts
		if attempt > 1 {
			accepted = append(accepted, body.EventID)
		}
		mu.Unlock()
		if attempt == 1 {
			close(firstAttempt)
			<-release
			writer.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		writer.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()

	client := testClient(t, Config{BaseURL: server.URL, Token: "t"})
	if !client.Enqueue(phaseSignal("h", route, PhaseAwaitingApproval, 1)) {
		t.Fatal("attention signal rejected")
	}
	runDone := make(chan bool, 1)
	go func() { runDone <- client.RunOnce(context.Background()) }()
	select {
	case <-firstAttempt:
	case <-time.After(5 * time.Second):
		t.Fatal("first delivery attempt did not reach Cloud")
	}
	if !client.Enqueue(phaseSignal("h", route, PhaseRunning, 2)) {
		t.Fatal("withdrawal signal rejected")
	}
	close(release)
	select {
	case delivered := <-runDone:
		if !delivered {
			t.Fatal("older retry was not delivered")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("retry did not finish")
	}
	for client.RunOnce(context.Background()) {
	}

	mu.Lock()
	defer mu.Unlock()
	if attempts != 3 {
		t.Fatalf("attempts = %d, want 3", attempts)
	}
	want := []string{eventHex(1), eventHex(2)}
	if len(accepted) != len(want) || accepted[0] != want[0] || accepted[1] != want[1] {
		t.Fatalf("accepted events = %v, want %v", accepted, want)
	}
	if client.Sent() != 2 || client.Failed() != 0 || client.Dropped() != 0 {
		t.Fatalf("sent=%d failed=%d dropped=%d", client.Sent(), client.Failed(), client.Dropped())
	}
}

// TestEnqueueBoundsTheTerminalBacklogPerKey proves the retained terminal
// backlog is bounded: overflow evicts the oldest pending signal for that pair
// (and counts it as dropped) instead of growing without limit.
func TestEnqueueBoundsTheTerminalBacklogPerKey(t *testing.T) {
	route := strings.Repeat("a", 32)
	t.Run("terminal overflow drops the oldest terminal", func(t *testing.T) {
		client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
		total := terminalBacklogCap + 2
		for ordinal := 1; ordinal <= total; ordinal++ {
			if !client.Enqueue(phaseSignal("h", route, PhaseCompleted, ordinal)) {
				t.Fatalf("terminal %d rejected", ordinal)
			}
		}
		if client.Pending() != terminalBacklogCap || client.Dropped() != 2 {
			t.Fatalf("pending=%d dropped=%d, want %d/2", client.Pending(), client.Dropped(), terminalBacklogCap)
		}
		for ordinal := 3; ordinal <= total; ordinal++ {
			signal, ok := client.next()
			if !ok {
				t.Fatalf("terminal %d missing", ordinal)
			}
			if signal.EventID != eventHex(ordinal) {
				t.Fatalf("delivered event = %s, want %s", signal.EventID, eventHex(ordinal))
			}
		}
		if _, ok := client.next(); ok {
			t.Fatal("queue delivered an evicted terminal")
		}
	})
	t.Run("newer state after a full backlog evicts the oldest terminal", func(t *testing.T) {
		client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
		for ordinal := 1; ordinal <= terminalBacklogCap; ordinal++ {
			if !client.Enqueue(phaseSignal("h", route, PhaseCompleted, ordinal)) {
				t.Fatalf("terminal %d rejected", ordinal)
			}
		}
		if !client.Enqueue(phaseSignal("h", route, PhaseRunning, terminalBacklogCap+1)) {
			t.Fatal("running signal rejected")
		}
		if client.Pending() != terminalBacklogCap || client.Dropped() != 1 {
			t.Fatalf("pending=%d dropped=%d, want %d/1", client.Pending(), client.Dropped(), terminalBacklogCap)
		}
		for ordinal := 2; ordinal <= terminalBacklogCap; ordinal++ {
			signal, ok := client.next()
			if !ok || signal.EventID != eventHex(ordinal) {
				t.Fatalf("delivered = %+v, want terminal %d", signal, ordinal)
			}
		}
		last, ok := client.next()
		if !ok || last.Phase != PhaseRunning || last.EventID != eventHex(terminalBacklogCap+1) {
			t.Fatalf("last signal = %+v, want running %s", last, eventHex(terminalBacklogCap+1))
		}
	})
}

// TestQueuedSignalsForOnePairDoNotCountAsNewPairs pins the two bounds: the
// queue limit caps distinct (host_id, route_key) pairs, while an undelivered
// terminal plus its newer running state are two signals for one pair.
func TestQueuedSignalsForOnePairDoNotCountAsNewPairs(t *testing.T) {
	route := strings.Repeat("a", 32)
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t", QueueLimit: 1})
	if !client.Enqueue(phaseSignal("h", route, PhaseCompleted, 1)) {
		t.Fatal("terminal signal rejected")
	}
	if !client.Enqueue(phaseSignal("h", route, PhaseRunning, 2)) {
		t.Fatal("running signal rejected")
	}
	if client.Enqueue(phaseSignal("h", strings.Repeat("b", 32), PhaseRunning, 3)) {
		t.Fatal("new pair accepted beyond the distinct-pair limit")
	}
	if client.Pending() != 2 || client.Dropped() != 1 {
		t.Fatalf("pending=%d dropped=%d, want 2/1", client.Pending(), client.Dropped())
	}
	first, ok := client.next()
	if !ok || first.Phase != PhaseCompleted {
		t.Fatalf("first signal = %+v, want completed", first)
	}
	second, ok := client.next()
	if !ok || second.Phase != PhaseRunning {
		t.Fatalf("second signal = %+v, want running", second)
	}
}

// TestRetainedPairOrderInterleavesWithOtherPairs pins the scheduling rule: a
// pair with a retained terminal transition keeps its own signals in order, while
// another pair's signal is not starved behind that backlog.
func TestRetainedPairOrderInterleavesWithOtherPairs(t *testing.T) {
	routeA := strings.Repeat("a", 32)
	routeB := strings.Repeat("b", 32)
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t"})
	for _, signal := range []Signal{
		phaseSignal("h", routeA, PhaseCompleted, 1),
		phaseSignal("h", routeA, PhaseRunning, 2),
		phaseSignal("h", routeB, PhaseAwaitingApproval, 3),
	} {
		if !client.Enqueue(signal) {
			t.Fatalf("enqueue %s rejected", signal.Phase)
		}
	}
	var got []int
	for {
		signal, ok := client.next()
		if !ok {
			break
		}
		got = append(got, ordinalFromEventHex(t, signal.EventID))
	}
	want := []int{1, 3, 2}
	if len(got) != len(want) {
		t.Fatalf("delivered ordinals = %v, want %v", got, want)
	}
	for index := range want {
		if got[index] != want[index] {
			t.Fatalf("delivered ordinals = %v, want %v", got, want)
		}
	}
	client.mu.Lock()
	defer client.mu.Unlock()
	if len(client.pending) != 0 || client.order != nil {
		t.Fatalf("drained queue retained state: pending=%d order=%v", len(client.pending), client.order)
	}
}

func decodeLogRecords(t *testing.T, raw string) []map[string]any {
	t.Helper()
	var records []map[string]any
	for _, line := range strings.Split(strings.TrimSpace(raw), "\n") {
		if line == "" {
			continue
		}
		var record map[string]any
		if err := json.Unmarshal([]byte(line), &record); err != nil {
			t.Fatalf("log line is not JSON: %q (%v)", line, err)
		}
		records = append(records, record)
	}
	return records
}

func findLogRecord(records []map[string]any, event string) map[string]any {
	for _, record := range records {
		if record["event"] == event {
			return record
		}
	}
	return nil
}

func assertNoAlertIdentifiers(t *testing.T, logged string, forbidden ...string) {
	t.Helper()
	for _, value := range forbidden {
		if strings.Contains(logged, value) {
			t.Fatalf("alert log carried identifier %q: %s", value, logged)
		}
	}
}

// TestSessionAlertDropsAndExhaustedDeliveriesReachTheLogger proves that
// operationally significant alert outcomes reach the injected production
// logger with bounded fields and no host, route or event identifier. The old
// client accepted a Logger but never used it, so overflow, backlog eviction and
// retry exhaustion were silent.
func TestSessionAlertDropsAndExhaustedDeliveriesReachTheLogger(t *testing.T) {
	const (
		hostMarker  = "host-hidden-marker"
		routeMarker = "0123456789abcdef0123456789abcdef"
		eventMarker = "fedcba9876543210fedcba9876543210"
	)
	newClient := func(t *testing.T, baseURL string, queueLimit int) (*Client, *bytes.Buffer) {
		t.Helper()
		var buffer bytes.Buffer
		logger := slog.New(slog.NewJSONHandler(&buffer, &slog.HandlerOptions{Level: slog.LevelDebug}))
		client := testClient(t, Config{BaseURL: baseURL, Token: "t", QueueLimit: queueLimit, Logger: logger})
		return client, &buffer
	}
	markerSignal := func(phase string) Signal {
		signal := validSignal(hostMarker, routeMarker)
		signal.Phase = phase
		signal.EventID = eventMarker
		return signal
	}

	t.Run("queue overflow logs a bounded drop", func(t *testing.T) {
		client, buffer := newClient(t, "https://cloud", 1)
		if !client.Enqueue(markerSignal(PhaseCompleted)) {
			t.Fatal("first enqueue rejected")
		}
		if client.Enqueue(phaseSignal("h2", strings.Repeat("b", 32), PhaseRunning, 2)) {
			t.Fatal("overflow enqueue accepted")
		}
		record := findLogRecord(decodeLogRecords(t, buffer.String()), "access.session_alert.dropped")
		if record == nil {
			t.Fatalf("overflow drop was not logged; logs = %q", buffer.String())
		}
		if record["reason"] != "queue_full" || record["phase"] != PhaseRunning {
			t.Fatalf("drop record = %v", record)
		}
		assertNoAlertIdentifiers(t, buffer.String(), hostMarker, routeMarker, eventMarker)
	})

	t.Run("backlog eviction logs a bounded drop", func(t *testing.T) {
		client, buffer := newClient(t, "https://cloud", 16)
		for ordinal := 1; ordinal <= terminalBacklogCap+1; ordinal++ {
			if !client.Enqueue(phaseSignal(hostMarker, routeMarker, PhaseCompleted, ordinal)) {
				t.Fatalf("enqueue %d rejected", ordinal)
			}
		}
		record := findLogRecord(decodeLogRecords(t, buffer.String()), "access.session_alert.dropped")
		if record == nil {
			t.Fatalf("backlog eviction was not logged; logs = %q", buffer.String())
		}
		if record["reason"] != "backlog_full" || record["phase"] != PhaseCompleted {
			t.Fatalf("drop record = %v", record)
		}
		assertNoAlertIdentifiers(t, buffer.String(), hostMarker, routeMarker, eventMarker)
	})

	t.Run("invalid signal logs a bounded drop without the raw phase", func(t *testing.T) {
		client, buffer := newClient(t, "https://cloud", 1)
		invalid := markerSignal("phase-secret-marker")
		invalid.RouteKey = "not-hex"
		if client.Enqueue(invalid) {
			t.Fatal("invalid signal accepted")
		}
		record := findLogRecord(decodeLogRecords(t, buffer.String()), "access.session_alert.dropped")
		if record == nil {
			t.Fatalf("invalid signal drop was not logged; logs = %q", buffer.String())
		}
		if record["reason"] != "invalid" {
			t.Fatalf("drop record = %v", record)
		}
		if _, present := record["phase"]; present {
			t.Fatalf("invalid drop logged the raw phase: %v", record)
		}
		assertNoAlertIdentifiers(t, buffer.String(), hostMarker, routeMarker, eventMarker, "phase-secret-marker")
	})

	t.Run("exhausted attention delivery logs a failure", func(t *testing.T) {
		server := serverReturning(http.StatusServiceUnavailable)
		defer server.Close()
		client, buffer := newClient(t, server.URL, 16)
		if !client.Enqueue(markerSignal(PhaseAwaitingApproval)) {
			t.Fatal("attention enqueue rejected")
		}
		client.RunOnce(context.Background())
		record := findLogRecord(decodeLogRecords(t, buffer.String()), "access.session_alert.failed")
		if record == nil {
			t.Fatalf("exhausted delivery was not logged; logs = %q", buffer.String())
		}
		if record["phase"] != PhaseAwaitingApproval || record["status"] != float64(http.StatusServiceUnavailable) {
			t.Fatalf("failure record = %v", record)
		}
		assertNoAlertIdentifiers(t, buffer.String(), hostMarker, routeMarker, eventMarker)
	})
}

type recordingAlertMetrics struct {
	mu      sync.Mutex
	sent    int
	dropped map[string]int
	failed  map[string]int
}

func (m *recordingAlertMetrics) SessionAlertSent() {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.sent++
}

func (m *recordingAlertMetrics) SessionAlertDropped(reason string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.dropped[reason]++
}

func (m *recordingAlertMetrics) SessionAlertFailed(phase string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.failed[phase]++
}

// TestSessionAlertCountersReachMetrics proves every bounded counter outcome is
// reported to the configured metrics sink: accepted delivery, each drop reason
// and exhausted delivery by phase.
func TestSessionAlertCountersReachMetrics(t *testing.T) {
	metrics := &recordingAlertMetrics{dropped: map[string]int{}, failed: map[string]int{}}

	accepted := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		writer.WriteHeader(http.StatusNoContent)
	}))
	defer accepted.Close()
	delivering := testClient(t, Config{BaseURL: accepted.URL, Token: "t", Metrics: metrics})
	if !delivering.Enqueue(phaseSignal("h", strings.Repeat("a", 32), PhaseCompleted, 1)) {
		t.Fatal("completed signal rejected")
	}
	delivering.RunOnce(context.Background())

	failing := serverReturning(http.StatusServiceUnavailable)
	defer failing.Close()
	exhausting := testClient(t, Config{BaseURL: failing.URL, Token: "t", Metrics: metrics})
	if !exhausting.Enqueue(phaseSignal("h", strings.Repeat("b", 32), PhaseAwaitingApproval, 2)) {
		t.Fatal("attention signal rejected")
	}
	exhausting.RunOnce(context.Background())

	dropping := testClient(t, Config{BaseURL: "https://cloud", Token: "t", QueueLimit: 1, Metrics: metrics})
	if !dropping.Enqueue(phaseSignal("h", strings.Repeat("c", 32), PhaseCompleted, 3)) {
		t.Fatal("first pair rejected")
	}
	if dropping.Enqueue(phaseSignal("h", strings.Repeat("d", 32), PhaseRunning, 4)) {
		t.Fatal("overflow pair accepted")
	}
	if dropping.Enqueue(phaseSignal("h", "not-a-route", PhaseCompleted, 5)) {
		t.Fatal("invalid signal accepted")
	}

	backlog := testClient(t, Config{BaseURL: "https://cloud", Token: "t", Metrics: metrics})
	for ordinal := 1; ordinal <= terminalBacklogCap+1; ordinal++ {
		if !backlog.Enqueue(phaseSignal("h", strings.Repeat("e", 32), PhaseCompleted, ordinal)) {
			t.Fatalf("backlog terminal %d rejected", ordinal)
		}
	}

	shuttingDown := testClient(t, Config{BaseURL: "https://cloud", Token: "t", Metrics: metrics})
	if !shuttingDown.Enqueue(phaseSignal("h", strings.Repeat("f", 32), PhaseCompleted, 6)) {
		t.Fatal("shutdown signal rejected")
	}
	cancelledCtx, cancel := context.WithCancel(context.Background())
	cancel()
	shuttingDown.Run(cancelledCtx)

	metrics.mu.Lock()
	defer metrics.mu.Unlock()
	if metrics.sent != 1 {
		t.Fatalf("sent = %d, want 1", metrics.sent)
	}
	wantDropped := map[string]int{"queue_full": 1, "invalid": 1, "backlog_full": 1, "shutdown": 1}
	if len(metrics.dropped) != len(wantDropped) {
		t.Fatalf("dropped = %v, want %v", metrics.dropped, wantDropped)
	}
	for reason, want := range wantDropped {
		if metrics.dropped[reason] != want {
			t.Fatalf("dropped[%q] = %d, want %d (all=%v)", reason, metrics.dropped[reason], want, metrics.dropped)
		}
	}
	if metrics.failed[PhaseAwaitingApproval] != 1 || len(metrics.failed) != 1 {
		t.Fatalf("failed = %v, want awaiting_approval=1", metrics.failed)
	}
}

// TestRunDropsPendingSignalsOnCancelledContext proves shutdown stops the worker
// instead of attempting every still-queued signal with an already-cancelled
// context and counting it as an exhausted delivery attempt. Pending signals are
// dropped as a shutdown outcome with one bounded warning, and no Cloud request
// is attempted after cancellation.
func TestRunDropsPendingSignalsOnCancelledContext(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		requests.Add(1)
		writer.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()
	var buffer bytes.Buffer
	logger := slog.New(slog.NewJSONHandler(&buffer, &slog.HandlerOptions{Level: slog.LevelDebug}))
	client := testClient(t, Config{BaseURL: server.URL, Token: "t", Logger: logger})
	if !client.Enqueue(phaseSignal("h", strings.Repeat("a", 32), PhaseCompleted, 1)) {
		t.Fatal("first signal rejected")
	}
	if !client.Enqueue(phaseSignal("h", strings.Repeat("b", 32), PhaseAwaitingApproval, 2)) {
		t.Fatal("second signal rejected")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	finished := make(chan struct{})
	go func() {
		client.Run(ctx)
		close(finished)
	}()
	select {
	case <-finished:
	case <-time.After(2 * time.Second):
		t.Fatal("Run did not return after cancellation")
	}
	if requests.Load() != 0 {
		t.Fatalf("HTTP requests after cancellation = %d, want 0", requests.Load())
	}
	if client.Sent() != 0 || client.Failed() != 0 || client.Dropped() != 2 || client.Pending() != 0 {
		t.Fatalf("sent=%d failed=%d dropped=%d pending=%d, want 0/0/2/0",
			client.Sent(), client.Failed(), client.Dropped(), client.Pending())
	}
	records := decodeLogRecords(t, buffer.String())
	record := findLogRecord(records, "access.session_alert.dropped")
	if record == nil {
		t.Fatalf("shutdown drop was not logged; logs = %q", buffer.String())
	}
	if record["reason"] != "shutdown" || record["count"] != float64(2) {
		t.Fatalf("shutdown drop record = %v", record)
	}
	if findLogRecord(records, "access.session_alert.failed") != nil {
		t.Fatalf("shutdown drop was logged as a delivery failure: %s", buffer.String())
	}
}

// TestShutdownCancelsInFlightDeliveryAndDropsOnlyPendingSignals pins the other
// shutdown shape: one signal is already in flight when the context is cancelled.
// Its single attempt is counted as a cancelled delivery (no retry is started),
// and the signal still queued behind it is counted as a shutdown drop without
// any Cloud request.
func TestShutdownCancelsInFlightDeliveryAndDropsOnlyPendingSignals(t *testing.T) {
	type posted struct {
		eventID string
		phase   string
	}
	var (
		mu       sync.Mutex
		requests []posted
	)
	firstAttempt := make(chan struct{})
	release := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		var body struct {
			EventID string `json:"event_id"`
			Phase   string `json:"phase"`
		}
		_ = json.NewDecoder(request.Body).Decode(&body)
		mu.Lock()
		requests = append(requests, posted{eventID: body.EventID, phase: body.Phase})
		mu.Unlock()
		close(firstAttempt)
		<-release
		writer.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer server.Close()

	var buffer bytes.Buffer
	logger := slog.New(slog.NewJSONHandler(&buffer, &slog.HandlerOptions{Level: slog.LevelDebug}))
	metrics := &recordingAlertMetrics{dropped: map[string]int{}, failed: map[string]int{}}
	client, err := New(Config{BaseURL: server.URL, Token: "t", Logger: logger, Metrics: metrics})
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	if !client.Enqueue(phaseSignal("h", strings.Repeat("a", 32), PhaseAwaitingApproval, 1)) {
		t.Fatal("in-flight signal rejected")
	}
	if !client.Enqueue(phaseSignal("h", strings.Repeat("b", 32), PhaseCompleted, 2)) {
		t.Fatal("pending signal rejected")
	}
	ctx, cancel := context.WithCancel(context.Background())
	finished := make(chan struct{})
	go func() {
		client.Run(ctx)
		close(finished)
	}()
	select {
	case <-firstAttempt:
	case <-time.After(5 * time.Second):
		t.Fatal("first delivery did not reach Cloud")
	}
	cancel()
	close(release)
	select {
	case <-finished:
	case <-time.After(5 * time.Second):
		t.Fatal("Run did not return after cancellation")
	}

	mu.Lock()
	attempted := append([]posted(nil), requests...)
	mu.Unlock()
	if len(attempted) != 1 {
		t.Fatalf("Cloud requests = %+v, want one in-flight attempt", attempted)
	}
	if client.Sent() != 0 || client.Failed() != 1 || client.Dropped() != 1 || client.Pending() != 0 {
		t.Fatalf("sent=%d failed=%d dropped=%d pending=%d, want 0/1/1/0",
			client.Sent(), client.Failed(), client.Dropped(), client.Pending())
	}
	records := decodeLogRecords(t, buffer.String())
	failure := findLogRecord(records, "access.session_alert.failed")
	if failure == nil || failure["phase"] != PhaseAwaitingApproval || failure["attempts"] != float64(1) {
		t.Fatalf("cancelled in-flight failure record = %v; logs = %q", failure, buffer.String())
	}
	drop := findLogRecord(records, "access.session_alert.dropped")
	if drop == nil || drop["reason"] != "shutdown" || drop["count"] != float64(1) {
		t.Fatalf("shutdown drop record = %v; logs = %q", drop, buffer.String())
	}
	metrics.mu.Lock()
	defer metrics.mu.Unlock()
	if metrics.failed[PhaseAwaitingApproval] != 1 || metrics.dropped["shutdown"] != 1 || metrics.sent != 0 {
		t.Fatalf("metrics sent=%d failed=%v dropped=%v", metrics.sent, metrics.failed, metrics.dropped)
	}
}

// TestEnqueueAfterShutdownDropsWithShutdownReason proves that once Run has
// drained pending signals on shutdown, any subsequent Enqueue is rejected and
// recorded as a shutdown drop instead of being silently stranded in memory.
func TestEnqueueAfterShutdownDropsWithShutdownReason(t *testing.T) {
	metrics := &recordingAlertMetrics{dropped: map[string]int{}, failed: map[string]int{}}
	client := testClient(t, Config{BaseURL: "https://cloud", Token: "t", Metrics: metrics})

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	client.Run(ctx)

	if client.Enqueue(phaseSignal("h", strings.Repeat("a", 32), PhaseAwaitingApproval, 1)) {
		t.Fatal("post-shutdown Enqueue accepted")
	}
	if client.Pending() != 0 {
		t.Fatalf("pending = %d, want 0", client.Pending())
	}
	if client.Dropped() != 1 {
		t.Fatalf("dropped = %d, want 1", client.Dropped())
	}
	metrics.mu.Lock()
	defer metrics.mu.Unlock()
	if metrics.dropped["shutdown"] != 1 || len(metrics.dropped) != 1 {
		t.Fatalf("metrics dropped = %v, want shutdown=1", metrics.dropped)
	}
}
