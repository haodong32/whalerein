package httpapi

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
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
