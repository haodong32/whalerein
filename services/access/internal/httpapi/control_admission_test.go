package httpapi

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"google.golang.org/protobuf/encoding/protojson"
)

// wantControlSlotsPerSource is the per-source share of the public control
// admission pool the tests require. It is a literal so the regression suite
// compiles against the unfixed server as well.
const wantControlSlotsPerSource = 8

// newControlTestFixture builds the public HTTP server with an explicit trusted
// proxy configuration. The real TCP peer is httptest's loopback client, so a
// trusted proxy deployment supplies distinct client addresses through the
// ingress-established header; with no trusted proxy the header is ignored.
func newControlTestFixture(t *testing.T, trustedProxies []string) (*Server, *fakePairing, *httptest.Server) {
	t.Helper()
	now := time.Date(2026, 11, 9, 12, 0, 0, 0, time.UTC)
	fa := &fakeAuth{
		adminToken: "admin-token", deviceToken: "device-token", deviceID: "d1",
		activeHosts: map[string]bool{"h1": true},
		list:        []auth.HostView{{HostID: "h1", Fingerprint: "fp", ProtocolVersion: 1, Online: true}},
	}
	fp := &fakePairing{
		invitation: &whalereinv1.PairingInvitation{Token: "pair-token", HostId: "h1", ExpiresAtUnixMs: now.Add(time.Minute).UnixMilli(), PairingUri: "whalerein://pair?v=1"},
		claim:      &whalereinv1.PairingClaimResponse{ClaimId: "c1", HostId: "h1", DeviceId: "d1", DeviceToken: "device-token"},
	}
	readiness := diagnostics.NewReadiness()
	readiness.Add("database", func(context.Context) error { return nil })
	resolver, err := clientaddr.NewResolver(trustedProxies)
	if err != nil {
		t.Fatal(err)
	}
	server, err := New(Dependencies{
		Auth: fa, Pairing: fp, Readiness: readiness,
		Metrics:       diagnostics.NewMetrics(),
		Masker:        diagnostics.NewMasker(),
		Logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		MaxBodyBytes:  1 << 20,
		ClientAddress: resolver,
	})
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.PublicHandler())
	t.Cleanup(httpServer.Close)
	return server, fp, httpServer
}

func newControlTestClient(t *testing.T) *http.Client {
	t.Helper()
	transport := &http.Transport{MaxIdleConnsPerHost: 64}
	t.Cleanup(transport.CloseIdleConnections)
	return &http.Client{Transport: transport}
}

func validInvitationBody() []byte {
	return []byte(`{"hostId":"h1","signedAtUnixMs":"1700000000000","signature":"` + testEdSignature + `","pqSignature":"` + testPqSignature + `"}`)
}

type recordedResponse struct {
	status     int
	retryAfter string
	code       whalereinv1.ErrorCode
	reason     string
	token      string
}

func recordControlResponse(status int, header http.Header, raw []byte) recordedResponse {
	out := recordedResponse{status: status, retryAfter: header.Get("Retry-After")}
	var errorBody whalereinv1.ErrorResponse
	if err := protojson.Unmarshal(raw, &errorBody); err == nil &&
		errorBody.GetCode() != whalereinv1.ErrorCode_error_code_unspecified {
		out.code = errorBody.GetCode()
		out.reason = errorBody.GetReason()
	}
	var invitation whalereinv1.PairingInvitation
	if status == http.StatusOK && protojson.Unmarshal(raw, &invitation) == nil {
		out.token = invitation.GetToken()
	}
	return out
}

func postControl(t *testing.T, client *http.Client, baseURL, source string, body []byte) recordedResponse {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, baseURL+"/v1/pairing/invitations", bytes.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Content-Type", "application/json")
	if source != "" {
		request.Header.Set(clientaddr.ClientHeader, source)
	}
	response, err := client.Do(request)
	if err != nil {
		t.Fatalf("control request from %q: %v", source, err)
	}
	defer response.Body.Close()
	raw, err := io.ReadAll(response.Body)
	if err != nil {
		t.Fatalf("read control response from %q: %v", source, err)
	}
	return recordControlResponse(response.StatusCode, response.Header, raw)
}

func assertControlShed(t *testing.T, response recordedResponse) {
	t.Helper()
	if response.status != http.StatusTooManyRequests ||
		response.code != whalereinv1.ErrorCode_rate_limited ||
		response.reason != "admission_limit" ||
		response.retryAfter != "1" {
		t.Errorf("shed control response = %+v, want 429 rate_limited reason=admission_limit Retry-After=1", response)
	}
}

func assertInvitationProcessed(t *testing.T, pairing *fakePairing, response recordedResponse, context string) {
	t.Helper()
	if response.status != http.StatusOK || response.token != "pair-token" || pairing.invited != "h1" {
		t.Errorf("%s = %+v invited=%q, want 200 processed pair-token", context, response, pairing.invited)
	}
}

type slowResult struct {
	response recordedResponse
	err      error
}

type slowControlCall struct {
	writer *io.PipeWriter
	result chan slowResult
}

// startSlowControl starts a real HTTP request whose body stays incomplete until
// the test releases or aborts the pipe. It therefore holds a control slot while
// the handler waits in its body read, exactly like a slow or stalled client.
func startSlowControl(t *testing.T, client *http.Client, baseURL, source string) *slowControlCall {
	t.Helper()
	reader, writer := io.Pipe()
	request, err := http.NewRequest(http.MethodPost, baseURL+"/v1/pairing/invitations", reader)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Content-Type", "application/json")
	if source != "" {
		request.Header.Set(clientaddr.ClientHeader, source)
	}
	call := &slowControlCall{writer: writer, result: make(chan slowResult, 1)}
	go func() {
		response, err := client.Do(request)
		if err != nil {
			call.result <- slowResult{err: err}
			return
		}
		defer response.Body.Close()
		raw, readErr := io.ReadAll(response.Body)
		if readErr != nil {
			call.result <- slowResult{err: readErr}
			return
		}
		call.result <- slowResult{response: recordControlResponse(response.StatusCode, response.Header, raw)}
	}()
	t.Cleanup(func() {
		_ = writer.Close()
		_ = reader.Close()
	})
	return call
}

// waitForSlowRequests waits until every launched request is either holding a
// control slot (blocked reading its incomplete body) or has completed. It
// returns the completed responses and the calls still holding slots.
func waitForSlowRequests(t *testing.T, server *Server, calls []*slowControlCall, timeout time.Duration) ([]recordedResponse, []*slowControlCall) {
	t.Helper()
	completed := make([]recordedResponse, 0, len(calls))
	pending := append([]*slowControlCall(nil), calls...)
	deadline := time.Now().Add(timeout)
	for {
		remaining := make([]*slowControlCall, 0, len(pending))
		for _, call := range pending {
			select {
			case result := <-call.result:
				if result.err != nil {
					t.Fatalf("slow control request failed before its body was released: %v", result.err)
				}
				completed = append(completed, result.response)
			default:
				remaining = append(remaining, call)
			}
		}
		pending = remaining
		if len(completed)+len(server.controlRequests) >= len(calls) {
			return completed, pending
		}
		if time.Now().After(deadline) {
			t.Fatalf("slow control requests did not settle: completed=%d in_flight=%d launched=%d",
				len(completed), len(server.controlRequests), len(calls))
		}
		time.Sleep(time.Millisecond)
	}
}

func collectSlowRequests(t *testing.T, calls []*slowControlCall, timeout time.Duration) []slowResult {
	t.Helper()
	results := make([]slowResult, 0, len(calls))
	deadline := time.After(timeout)
	for _, call := range calls {
		select {
		case result := <-call.result:
			results = append(results, result)
		case <-deadline:
			t.Fatalf("slow control request did not finish after its body was closed")
		}
	}
	return results
}

// finishSlowRequests closes each incomplete body cleanly and collects the
// responses. Every admitted handler observes an empty body and answers 400.
func finishSlowRequests(t *testing.T, calls []*slowControlCall, timeout time.Duration) []recordedResponse {
	t.Helper()
	for _, call := range calls {
		_ = call.writer.Close()
	}
	responses := make([]recordedResponse, 0, len(calls))
	for _, result := range collectSlowRequests(t, calls, timeout) {
		if result.err != nil {
			t.Fatalf("slow control request failed after its body was closed: %v", result.err)
		}
		responses = append(responses, result.response)
	}
	return responses
}

func waitForControlSlots(t *testing.T, server *Server, want int, timeout time.Duration) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for {
		if held := len(server.controlRequests); held == want {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("held control slots = %d, want %d", len(server.controlRequests), want)
		}
		time.Sleep(time.Millisecond)
	}
}

// TestSlowControlBodiesFromOneSourceDoNotStarveAnotherSource is the core
// BP-059 regression: 32 incomplete unauthenticated bodies from one resolved
// source must not deny control traffic from a different source, while the same
// source is still bounded to its share of the global pool.
func TestSlowControlBodiesFromOneSourceDoNotStarveAnotherSource(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, []string{"127.0.0.0/8"})
	client := newControlTestClient(t)
	const (
		sourceA  = "203.0.113.10"
		sourceB  = "203.0.113.20"
		launched = 32
	)
	calls := make([]*slowControlCall, 0, launched)
	for range launched {
		calls = append(calls, startSlowControl(t, client, httpServer.URL, sourceA))
	}
	completed, pending := waitForSlowRequests(t, server, calls, 10*time.Second)
	admitted := len(server.controlRequests)
	if admitted != wantControlSlotsPerSource {
		t.Errorf("one source admitted %d concurrent slow bodies, want per-source budget %d (global ceiling %d)",
			admitted, wantControlSlotsPerSource, cap(server.controlRequests))
	}
	if wantShed := launched - wantControlSlotsPerSource; len(completed) != wantShed {
		t.Errorf("over-budget slow responses = %d, want %d", len(completed), wantShed)
	}
	for _, response := range completed {
		assertControlShed(t, response)
	}

	// The offending source itself is shed while its budget is held, even for a
	// complete request.
	assertControlShed(t, postControl(t, client, httpServer.URL, sourceA, validInvitationBody()))
	// A genuinely different source still reaches the handler and is processed.
	other := postControl(t, client, httpServer.URL, sourceB, validInvitationBody())
	assertInvitationProcessed(t, pairing, other, "control request from another source while source A holds slow bodies")

	// Releasing the incomplete bodies returns every slot and both sources can
	// make a normal control request again.
	released := finishSlowRequests(t, pending, 10*time.Second)
	for _, response := range released {
		if response.status != http.StatusBadRequest || response.code != whalereinv1.ErrorCode_invalid_argument {
			t.Errorf("response after releasing an incomplete body = %+v, want 400 invalid_argument", response)
		}
	}
	waitForControlSlots(t, server, 0, 5*time.Second)
	for _, source := range []string{sourceA, sourceB} {
		pairing.invited = ""
		response := postControl(t, client, httpServer.URL, source, validInvitationBody())
		assertInvitationProcessed(t, pairing, response, "post-release control request from "+source)
	}
}

// TestControlBudgetBindsBeforeGlobalPoolIsFull proves the per-source budget is
// enforced while the global pool still has free capacity: eight slow bodies
// from source A must already shed a ninth request from A, without affecting B.
func TestControlBudgetBindsBeforeGlobalPoolIsFull(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, []string{"127.0.0.0/8"})
	client := newControlTestClient(t)
	const (
		sourceA = "203.0.113.10"
		sourceB = "203.0.113.20"
	)
	calls := make([]*slowControlCall, 0, wantControlSlotsPerSource)
	for range wantControlSlotsPerSource {
		calls = append(calls, startSlowControl(t, client, httpServer.URL, sourceA))
	}
	waitForControlSlots(t, server, wantControlSlotsPerSource, 10*time.Second)

	assertControlShed(t, postControl(t, client, httpServer.URL, sourceA, validInvitationBody()))
	other := postControl(t, client, httpServer.URL, sourceB, validInvitationBody())
	assertInvitationProcessed(t, pairing, other, "control request from another source while the global pool has room")

	finishSlowRequests(t, calls, 10*time.Second)
	waitForControlSlots(t, server, 0, 5*time.Second)
	pairing.invited = ""
	recovered := postControl(t, client, httpServer.URL, sourceA, validInvitationBody())
	assertInvitationProcessed(t, pairing, recovered, "control request from source A after its slow bodies release")
}

// TestControlBudgetUsesResolvedAddressNotSpoofedHeader proves a direct
// deployment ignores an inbound client-IP header for admission accounting.
func TestControlBudgetUsesResolvedAddressNotSpoofedHeader(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, nil)
	client := newControlTestClient(t)
	calls := make([]*slowControlCall, 0, wantControlSlotsPerSource)
	for index := range wantControlSlotsPerSource {
		calls = append(calls, startSlowControl(t, client, httpServer.URL, fmt.Sprintf("203.0.113.%d", index+1)))
	}
	waitForControlSlots(t, server, wantControlSlotsPerSource, 10*time.Second)

	// The untrusted header is ignored: every request is the direct loopback peer
	// and shares the same per-source budget.
	assertControlShed(t, postControl(t, client, httpServer.URL, "198.51.100.77", validInvitationBody()))

	finishSlowRequests(t, calls, 10*time.Second)
	waitForControlSlots(t, server, 0, 5*time.Second)
	recovered := postControl(t, client, httpServer.URL, "198.51.100.77", validInvitationBody())
	assertInvitationProcessed(t, pairing, recovered, "direct control request after release")
}

// TestControlBudgetSharesFailClosedBucketForUnavailableClient proves a trusted
// proxy that fails to supply the ingress-established client header maps every
// such request into one shared, bounded bucket instead of an unlimited one.
func TestControlBudgetSharesFailClosedBucketForUnavailableClient(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, []string{"127.0.0.0/8"})
	client := newControlTestClient(t)
	calls := make([]*slowControlCall, 0, wantControlSlotsPerSource)
	for range wantControlSlotsPerSource {
		calls = append(calls, startSlowControl(t, client, httpServer.URL, ""))
	}
	waitForControlSlots(t, server, wantControlSlotsPerSource, 10*time.Second)

	// Trusted proxy omitted the client header: unresolved sources share one
	// fail-closed budget.
	assertControlShed(t, postControl(t, client, httpServer.URL, "", validInvitationBody()))
	// A resolved source remains independent of the shared bucket.
	other := postControl(t, client, httpServer.URL, "203.0.113.20", validInvitationBody())
	assertInvitationProcessed(t, pairing, other, "resolved control request while the shared bucket is full")

	finishSlowRequests(t, calls, 10*time.Second)
	waitForControlSlots(t, server, 0, 5*time.Second)
	pairing.invited = ""
	recovered := postControl(t, client, httpServer.URL, "", validInvitationBody())
	assertInvitationProcessed(t, pairing, recovered, "unresolved control request after release")
}

// TestControlAdmissionReleasesBudgetOnPanic proves a handler panic unwinds
// through the release defer: neither the global slot nor the per-source unit
// stays held, and the source can again use its full share.
func TestControlAdmissionReleasesBudgetOnPanic(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, []string{"127.0.0.0/8"})
	client := newControlTestClient(t)
	const (
		sourceA = "203.0.113.10"
		sourceB = "203.0.113.20"
	)
	panicking := server.limitControl(func(http.ResponseWriter, *http.Request, map[string]string) {
		panic("control handler panic")
	})
	handler := server.observe(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		panicking(w, r, nil)
	}))
	for range wantControlSlotsPerSource {
		request := httptest.NewRequest(http.MethodPost, "/v1/pairing/invitations", nil)
		request.RemoteAddr = "127.0.0.1:12345"
		request.Header.Set("Content-Type", "application/json")
		request.Header.Set(clientaddr.ClientHeader, sourceA)
		recorder := httptest.NewRecorder()
		handler.ServeHTTP(recorder, request)
		if recorder.Code != http.StatusInternalServerError {
			t.Fatalf("panicking control handler status = %d, want 500", recorder.Code)
		}
	}
	if held := len(server.controlRequests); held != 0 {
		t.Fatalf("control slots held after panics = %d, want 0", held)
	}

	// All per-source units from the panicking source were returned: the source
	// can still occupy its full share of slow bodies.
	calls := make([]*slowControlCall, 0, wantControlSlotsPerSource)
	for range wantControlSlotsPerSource {
		calls = append(calls, startSlowControl(t, client, httpServer.URL, sourceA))
	}
	waitForControlSlots(t, server, wantControlSlotsPerSource, 10*time.Second)
	other := postControl(t, client, httpServer.URL, sourceB, validInvitationBody())
	assertInvitationProcessed(t, pairing, other, "control request from another source after source A panics")
	finishSlowRequests(t, calls, 10*time.Second)
	waitForControlSlots(t, server, 0, 5*time.Second)
}

// TestControlAdmissionReleasesBudgetOnAbortedBodies proves an aborted
// incomplete body (write error / client disconnect) still releases both the
// global slot and the per-source unit.
func TestControlAdmissionReleasesBudgetOnAbortedBodies(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, []string{"127.0.0.0/8"})
	client := newControlTestClient(t)
	const sourceA = "203.0.113.10"
	calls := make([]*slowControlCall, 0, wantControlSlotsPerSource)
	for range wantControlSlotsPerSource {
		calls = append(calls, startSlowControl(t, client, httpServer.URL, sourceA))
	}
	waitForControlSlots(t, server, wantControlSlotsPerSource, 10*time.Second)

	for _, call := range calls {
		_ = call.writer.CloseWithError(io.ErrUnexpectedEOF)
	}
	for _, result := range collectSlowRequests(t, calls, 10*time.Second) {
		if result.err != nil {
			// Aborting the client write may surface as a transport error.
			continue
		}
		if result.response.status == http.StatusTooManyRequests {
			t.Errorf("already-admitted slow request was answered 429 after abort: %+v", result.response)
		}
	}
	waitForControlSlots(t, server, 0, 5*time.Second)
	recovered := postControl(t, client, httpServer.URL, sourceA, validInvitationBody())
	assertInvitationProcessed(t, pairing, recovered, "control request from source A after aborted slow bodies")
}

// TestControlAdmissionReleasesBudgetOnCanceledRequest proves a client that
// cancels/disconnects while its body is still incomplete frees both the global
// slot and the per-source unit.
func TestControlAdmissionReleasesBudgetOnCanceledRequest(t *testing.T) {
	server, pairing, httpServer := newControlTestFixture(t, []string{"127.0.0.0/8"})
	client := newControlTestClient(t)
	const sourceA = "203.0.113.10"
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	reader, writer := io.Pipe()
	defer func() {
		_ = writer.Close()
		_ = reader.Close()
	}()
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, httpServer.URL+"/v1/pairing/invitations", reader)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set(clientaddr.ClientHeader, sourceA)
	done := make(chan struct{})
	go func() {
		defer close(done)
		response, err := client.Do(request)
		if err != nil {
			return
		}
		_, _ = io.Copy(io.Discard, response.Body)
		_ = response.Body.Close()
	}()
	waitForControlSlots(t, server, 1, 5*time.Second)
	cancel()
	waitForControlSlots(t, server, 0, 5*time.Second)
	// The canceled request's transport goroutine is released once its pipe is
	// closed, which the deferred cleanup also guarantees.
	recovered := postControl(t, client, httpServer.URL, sourceA, validInvitationBody())
	assertInvitationProcessed(t, pairing, recovered, "control request from source A after canceling an incomplete body")
}

// TestControlAdmissionGlobalCeilingAndAccountingCleanup exercises the pool
// directly: the per-source share composes to the existing 32-slot node-wide
// bound, a fifth source is refused once the global pool is full, and releasing
// every slot removes all per-source entries instead of leaking keys.
func TestControlAdmissionGlobalCeilingAndAccountingCleanup(t *testing.T) {
	server, _, _ := newControlTestFixture(t, nil)
	sources := []string{"203.0.113.10", "203.0.113.11", "203.0.113.12", "203.0.113.13"}
	for _, source := range sources {
		for unit := range controlSlotsPerSource {
			if !server.acquireControlSlot(source) {
				t.Fatalf("source %s refused at unit %d of its budget", source, unit)
			}
		}
		if server.acquireControlSlot(source) {
			t.Fatalf("source %s exceeded its per-source budget", source)
		}
	}
	if held := len(server.controlRequests); held != controlSlots {
		t.Fatalf("global slots held = %d, want %d", held, controlSlots)
	}
	if server.acquireControlSlot("203.0.113.14") {
		t.Fatal("a fifth source was admitted past the global control ceiling")
	}
	for _, source := range sources {
		for range controlSlotsPerSource {
			server.releaseControlSlot(source)
		}
	}
	if held := len(server.controlRequests); held != 0 {
		t.Fatalf("global slots held after release = %d, want 0", held)
	}
	server.controlMu.Lock()
	entries := len(server.controlBySource)
	server.controlMu.Unlock()
	if entries != 0 {
		t.Fatalf("per-source accounting retained %d entries after release", entries)
	}
}

// TestControlAdmissionSharedUnresolvedBucket checks the empty source key used
// for an unavailable client identity is bounded like any other source and is
// cleaned up, while a resolved source keeps its own independent budget.
func TestControlAdmissionSharedUnresolvedBucket(t *testing.T) {
	server, _, _ := newControlTestFixture(t, nil)
	for unit := range controlSlotsPerSource {
		if !server.acquireControlSlot("") {
			t.Fatalf("shared bucket refused at unit %d of its budget", unit)
		}
	}
	if server.acquireControlSlot("") {
		t.Fatal("shared bucket exceeded its per-source budget")
	}
	if !server.acquireControlSlot("203.0.113.10") {
		t.Fatal("resolved source was refused while only the shared bucket was full")
	}
	for range controlSlotsPerSource {
		server.releaseControlSlot("")
	}
	server.releaseControlSlot("203.0.113.10")
	if held := len(server.controlRequests); held != 0 {
		t.Fatalf("global slots held after release = %d, want 0", held)
	}
	server.controlMu.Lock()
	entries := len(server.controlBySource)
	server.controlMu.Unlock()
	if entries != 0 {
		t.Fatalf("per-source accounting retained %d entries after releasing the shared bucket", entries)
	}
}
