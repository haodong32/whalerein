package httpapi

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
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

	deviceCalls, hostCalls, records := meter.snapshot()
	if len(records) != 0 || len(deviceCalls) != 0 || len(hostCalls) != 0 {
		t.Fatalf("exempt routes metered: records %+v device %+v host %+v", records, deviceCalls, hostCalls)
	}
}

func TestRelayUsageExemptRouteClassification(t *testing.T) {
	for _, route := range []string{"", "/healthz", "/v1/hosts/{host_id}/authority", "/v1/devices/{device_id}"} {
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
