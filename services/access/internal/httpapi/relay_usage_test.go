package httpapi

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"testing"
	"time"
)

type relayUsageCall struct {
	hostID   string
	deviceID string
}

type relayUsageRecord struct {
	workspace string
	in        uint64
	out       uint64
}

type fakeRelayMeter struct {
	mu      sync.Mutex
	device  []relayUsageCall
	hosts   []string
	records []relayUsageRecord

	deviceWorkspace string
	deviceErr       error
	hostWorkspace   string
	hostErr         error
}

func (f *fakeRelayMeter) WorkspaceForDevice(_ context.Context, hostID, deviceID string) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.device = append(f.device, relayUsageCall{hostID: hostID, deviceID: deviceID})
	if f.deviceErr != nil {
		return "", f.deviceErr
	}
	return f.deviceWorkspace, nil
}

func (f *fakeRelayMeter) WorkspaceForHost(_ context.Context, hostID string) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.hosts = append(f.hosts, hostID)
	if f.hostErr != nil {
		return "", f.hostErr
	}
	return f.hostWorkspace, nil
}

func (f *fakeRelayMeter) RecordRelayBytes(_ context.Context, workspace string, in, out uint64) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.records = append(f.records, relayUsageRecord{workspace: workspace, in: in, out: out})
}

func (f *fakeRelayMeter) snapshot() ([]relayUsageCall, []string, []relayUsageRecord) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]relayUsageCall(nil), f.device...),
		append([]string(nil), f.hosts...),
		append([]relayUsageRecord(nil), f.records...)
}

func relayUsageFixture(t *testing.T) (*apiFixture, *fakeRelayMeter) {
	t.Helper()
	fixture := newAPIFixture(t)
	meter := &fakeRelayMeter{
		deviceWorkspace: "workspace-device",
		hostWorkspace:   "workspace-host",
	}
	fixture.server.deps.Meter = meter
	return fixture, meter
}

func TestRelayUsageRecordsDeviceRequestAndResponseBytes(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	body := submitBody()
	headers := map[string]string{"Authorization": "Bearer device-token"}
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost, "/v1/hosts/h1/requests", body, headers)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
	deviceCalls, hostCalls, records := meter.snapshot()
	if len(deviceCalls) != 1 || deviceCalls[0].deviceID != "d1" || deviceCalls[0].hostID != "h1" {
		t.Fatalf("device attribution = %+v", deviceCalls)
	}
	if len(hostCalls) != 0 {
		t.Fatalf("host attribution = %+v", hostCalls)
	}
	if len(records) != 1 {
		t.Fatalf("records = %+v", records)
	}
	record := records[0]
	if record.workspace != "workspace-device" {
		t.Fatalf("workspace = %q", record.workspace)
	}
	if record.in != uint64(len(body)) {
		t.Fatalf("request bytes = %d, want %d", record.in, len(body))
	}
	if record.out != uint64(len(recorder.Body.Bytes())) {
		t.Fatalf("response bytes = %d, want %d", record.out, len(recorder.Body.Bytes()))
	}
	if record.out == 0 || record.in == 0 {
		t.Fatalf("empty byte record: %+v", record)
	}
	if fixture.auth.deviceAuthCalls != 1 {
		t.Fatalf("device token authenticated %d times", fixture.auth.deviceAuthCalls)
	}
}

func TestRelayUsageAttributesHostPrincipal(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	handler := fixture.server.recordRelayUsage(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		recordHostIdentity(r.Context(), "h1")
		_, _ = w.Write([]byte("host-body"))
	}))
	meta := &requestMeta{route: "/v1/requests/{request_id}", params: map[string]string{"request_id": "r1"}}
	request := httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil)
	request = request.WithContext(withRequestMeta(request.Context(), meta))
	handler.ServeHTTP(httptest.NewRecorder(), request)

	deviceCalls, hostCalls, records := meter.snapshot()
	if len(deviceCalls) != 0 || len(hostCalls) != 1 || hostCalls[0] != "h1" {
		t.Fatalf("attribution = device %+v host %+v", deviceCalls, hostCalls)
	}
	if len(records) != 1 || records[0].workspace != "workspace-host" ||
		records[0].in != 0 || records[0].out != uint64(len("host-body")) {
		t.Fatalf("records = %+v", records)
	}
}

func TestRelayUsageHostAttributionFailureStaysUnattributed(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	meter.hostErr = errors.New("enrollment gone")
	handler := fixture.server.recordRelayUsage(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		recordHostIdentity(r.Context(), "h1")
		_, _ = w.Write([]byte("body"))
	}))
	meta := &requestMeta{route: "/v1/requests/{request_id}", params: map[string]string{"request_id": "r1"}}
	request := httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil)
	request = request.WithContext(withRequestMeta(request.Context(), meta))
	handler.ServeHTTP(httptest.NewRecorder(), request)
	if _, _, records := meter.snapshot(); len(records) != 0 {
		t.Fatalf("failed attribution recorded: %+v", records)
	}
}

func TestRelayUsageCountsOnlyBytesReadFromAnAbortedBody(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	aborted := []byte(`{"requestId":"r1"`)
	request := httptest.NewRequest(http.MethodPost, "/v1/hosts/h1/requests", nil)
	request.Body = &abortingBody{remaining: aborted}
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("Authorization", "Bearer device-token")
	recorder := httptest.NewRecorder()
	fixture.server.PublicHandler().ServeHTTP(recorder, request)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
	_, _, records := meter.snapshot()
	if len(records) != 1 {
		t.Fatalf("records = %+v", records)
	}
	if records[0].in != uint64(len(aborted)) {
		t.Fatalf("request bytes = %d, want %d", records[0].in, len(aborted))
	}
}

type abortingBody struct {
	remaining []byte
}

func (b *abortingBody) Read(data []byte) (int, error) {
	if len(b.remaining) > 0 {
		n := copy(data, b.remaining)
		b.remaining = b.remaining[n:]
		return n, nil
	}
	return 0, errors.New("client aborted")
}

func (b *abortingBody) Close() error { return nil }

func TestRelayUsageCountsOnlyBytesAcceptedByTheClient(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	headers := map[string]string{"Authorization": "Bearer device-token"}
	writer := &shortResponseWriter{header: make(http.Header), limit: 5}
	request := httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil)
	for key, value := range headers {
		request.Header.Set(key, value)
	}
	fixture.server.PublicHandler().ServeHTTP(writer, request)
	_, _, records := meter.snapshot()
	if len(records) != 1 {
		t.Fatalf("records = %+v", records)
	}
	if records[0].in != 0 || records[0].out != 5 {
		t.Fatalf("record = %+v, want 0/5", records[0])
	}
}

func TestRelayUsageAttributesGetAndHeartbeatToRequestHost(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	headers := map[string]string{"Authorization": "Bearer device-token"}

	getReq := httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil)
	for k, v := range headers {
		getReq.Header.Set(k, v)
	}
	getRec := httptest.NewRecorder()
	fixture.server.PublicHandler().ServeHTTP(getRec, getReq)
	if getRec.Code != http.StatusOK {
		t.Fatalf("GET status = %d", getRec.Code)
	}

	deviceCalls, _, _ := meter.snapshot()
	if len(deviceCalls) == 0 {
		t.Fatal("expected WorkspaceForDevice call")
	}
	if deviceCalls[0].hostID != "h1" {
		t.Fatalf("GET WorkspaceForDevice hostID = %q, want %q", deviceCalls[0].hostID, "h1")
	}
}

type shortResponseWriter struct {
	header  http.Header
	limit   int
	written int
	status  int
}

func (w *shortResponseWriter) Header() http.Header { return w.header }

func (w *shortResponseWriter) WriteHeader(code int) { w.status = code }

func (w *shortResponseWriter) Write(data []byte) (int, error) {
	remaining := w.limit - w.written
	if remaining <= 0 {
		return 0, io.ErrShortWrite
	}
	n := len(data)
	if n > remaining {
		n = remaining
	}
	w.written += n
	if n < len(data) {
		return n, io.ErrShortWrite
	}
	return n, nil
}

func TestRelayUsageResponseWriterCountsWritesAndForwardsFlush(t *testing.T) {
	recorder := httptest.NewRecorder()
	usage := &requestUsage{}
	writer := &usageResponseWriter{ResponseWriter: recorder, usage: usage}
	writer.WriteHeader(http.StatusOK)
	for _, chunk := range []string{"stream", "ed"} {
		if _, err := writer.Write([]byte(chunk)); err != nil {
			t.Fatal(err)
		}
		writer.Flush()
	}
	if in, out := usage.counts(); in != 0 || out != uint64(len("streamed")) {
		t.Fatalf("counts = %d/%d", in, out)
	}
	if writer.Unwrap() != recorder {
		t.Fatal("Unwrap did not return the underlying writer")
	}
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d", recorder.Code)
	}
}

func TestRelayUsageRequestBodyCountsReads(t *testing.T) {
	usage := &requestUsage{}
	body := &usageRequestBody{source: io.NopCloser(strings.NewReader("payload")), usage: usage}
	data, err := io.ReadAll(body)
	if err != nil || string(data) != "payload" {
		t.Fatalf("read = %q, %v", data, err)
	}
	if err := body.Close(); err != nil {
		t.Fatal(err)
	}
	if in, _ := usage.counts(); in != uint64(len("payload")) {
		t.Fatalf("request bytes = %d", in)
	}
}

func TestRelayUsageNilMeterKeepsResponsesUnchanged(t *testing.T) {
	fixture := newAPIFixture(t)
	if fixture.server.deps.Meter != nil {
		t.Fatal("fixture unexpectedly has a meter")
	}
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost, "/v1/hosts/h1/requests", submitBody(),
		map[string]string{"Authorization": "Bearer device-token"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
}

func TestRelayUsageExemptsOperationalAndControlPlaneRoutes(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	device := map[string]string{"Authorization": "Bearer device-token"}
	admin := map[string]string{"Authorization": "Bearer admin-token"}
	invitation := []byte(`{"hostId":"h1","signedAtUnixMs":"1700000000000","signature":"` + testEdSignature +
		`","pqSignature":"` + testPqSignature + `"}`)
	revocation := []byte(`{"grantId":"g1","grantGeneration":1,"signedAtUnixMs":"1700000000000","signature":"` +
		testEdSignature + `","pqSignature":"` + testPqSignature + `"}`)

	cases := []struct {
		name    string
		method  string
		path    string
		body    []byte
		headers map[string]string
	}{
		{"healthz", http.MethodGet, "/healthz", nil, nil},
		{"readyz", http.MethodGet, "/readyz", nil, nil},
		{"metrics", http.MethodGet, "/metrics", nil, admin},
		{"host listing", http.MethodGet, "/v1/hosts", nil, device},
		{"authority lease check", http.MethodGet, "/v1/hosts/h1/authority", nil, device},
		{"pairing invitation", http.MethodPost, "/v1/pairing/invitations", invitation, nil},
		{"pairing claim", http.MethodPost, "/v1/pairing/claims", []byte(`{}`), nil},
		{"pre-pair directory", http.MethodGet, "/v1/hosts/h1/directory", nil, map[string]string{"Authorization": "Bearer pair-token"}},
		{"managed session proof", http.MethodPost, "/v1/sessions/s1/proof", []byte(`{}`), admin},
		{"host pairing status", http.MethodGet, "/v1/external/hosts/h1/pairings/op1", nil, admin},
		{"device removal", http.MethodDelete, "/v1/devices/d1", nil, admin},
		{"grant revocation", http.MethodPost, "/v1/hosts/h1/devices/d1/revocation", revocation, nil},
		{"credential replacement", http.MethodPost, "/v1/enrollments/hosts/h1/credential", []byte(`{}`), admin},
		{"host enrollment", http.MethodPost, "/v1/enrollments/hosts", []byte(`{}`), nil},
		{"cloud device pairing", http.MethodPost, "/v1/enrollments/devices/pairing", []byte(`{}`), nil},
		{"host enrollment proof", http.MethodGet, "/v1/hosts/h1/enrollment", nil, nil},
		{"operation status", http.MethodGet, "/v1/operations/op1", nil, admin},
		{"attachment fence", http.MethodPost, "/v1/relay/attachments/fence", []byte(`{}`), nil},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			doRequest(t, fixture.server.PublicHandler(), testCase.method, testCase.path, testCase.body, testCase.headers)
		})
	}

	form := url.Values{"clientid": {"whalerein-host-h1"}, "username": {"host:h1"}, "password": {"host-token"}}
	doRequest(t, fixture.server.InternalHandler(), http.MethodPost, "/internal/broker/connect",
		[]byte(form.Encode()), map[string]string{InternalHeader: "internal-token"})

	deviceCalls, hostCalls, records := meter.snapshot()
	if len(records) != 0 || len(deviceCalls) != 0 || len(hostCalls) != 0 {
		t.Fatalf("exempt routes metered: records %+v device %+v host %+v", records, deviceCalls, hostCalls)
	}
}

func TestRelayUsageDoesNotMeterQuotaExhaustedRefusal(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	fixture.server.deps.Quota = &fakeQuota{blocked: true, until: time.Now().Add(time.Hour)}
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost, "/v1/hosts/h1/requests", submitBody(),
		map[string]string{"Authorization": "Bearer device-token"})
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
	if _, _, records := meter.snapshot(); len(records) != 0 {
		t.Fatalf("quota refusal metered: %+v", records)
	}
}

func TestRelayUsageFailureDoesNotFailTheResponse(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	meter.deviceErr = errors.New("sqlite unavailable")
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost, "/v1/hosts/h1/requests", submitBody(),
		map[string]string{"Authorization": "Bearer device-token"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
	if _, _, records := meter.snapshot(); len(records) != 0 {
		t.Fatalf("failed attribution recorded: %+v", records)
	}

	meter.deviceErr = nil
	meter.deviceWorkspace = ""
	recorder = doRequest(t, fixture.server.PublicHandler(), http.MethodGet, "/v1/requests/r1", nil,
		map[string]string{"Authorization": "Bearer device-token"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
	if _, _, records := meter.snapshot(); len(records) != 0 {
		t.Fatalf("unknown workspace recorded: %+v", records)
	}
}

func TestRelayUsageIgnoresUnauthenticatedAndUnroutedRequests(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost, "/v1/hosts/h1/requests", submitBody(), nil)
	if recorder.Code != http.StatusUnauthorized {
		t.Fatalf("status = %d body = %s", recorder.Code, recorder.Body.String())
	}
	doRequest(t, fixture.server.PublicHandler(), http.MethodGet, "/missing", nil, nil)
	deviceCalls, hostCalls, records := meter.snapshot()
	if len(records) != 0 || len(deviceCalls) != 0 || len(hostCalls) != 0 {
		t.Fatalf("unauthenticated request metered: records %+v device %+v host %+v", records, deviceCalls, hostCalls)
	}
}

func TestPublishRelayUsageWithoutRequestMetaIsANoOp(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	usage := &requestUsage{}
	usage.in.Add(3)
	fixture.server.publishRelayUsage(httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil), usage)
	if _, _, records := meter.snapshot(); len(records) != 0 {
		t.Fatalf("meta-less request metered: %+v", records)
	}
}

func TestRelayUsageExemptRouteClassification(t *testing.T) {
	for _, route := range []string{"", "/internal/broker/connect", "/healthz", "/v1/hosts/{host_id}/authority", "/v1/devices/{device_id}"} {
		if !relayUsageExempt(route) {
			t.Fatalf("route %q should be exempt", route)
		}
	}
	for _, route := range []string{"/v1/hosts/{host_id}/requests", "/v1/requests/{request_id}", "/v1/requests/{request_id}/heartbeat"} {
		if relayUsageExempt(route) {
			t.Fatalf("route %q should be metered", route)
		}
	}
}
