package httpapi

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/auth"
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
	records []relayUsageRecord

	deviceWorkspace string
	deviceErr       error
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

func (f *fakeRelayMeter) RecordRelayBytes(_ context.Context, workspace string, in, out uint64) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.records = append(f.records, relayUsageRecord{workspace: workspace, in: in, out: out})
}

func (f *fakeRelayMeter) snapshot() ([]relayUsageCall, []relayUsageRecord) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]relayUsageCall(nil), f.device...),
		append([]relayUsageRecord(nil), f.records...)
}

func relayUsageFixture(t *testing.T) (*apiFixture, *fakeRelayMeter) {
	t.Helper()
	fixture := newAPIFixture(t)
	meter := &fakeRelayMeter{
		deviceWorkspace: "workspace-device",
	}
	fixture.server.deps.Meter = meter
	return fixture, meter
}

func TestRelayUsageAttributesDevicePrincipal(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	handler := fixture.server.recordRelayUsage(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		recordDeviceIdentity(r.Context(), auth.Identity{DeviceID: "d1"})
		_, _ = w.Write([]byte("device-body"))
	}))
	meta := &requestMeta{route: "/v1/requests/{request_id}", params: map[string]string{"request_id": "r1", "host_id": "h1"}}
	request := httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil)
	request = request.WithContext(withRequestMeta(request.Context(), meta))
	handler.ServeHTTP(httptest.NewRecorder(), request)

	deviceCalls, records := meter.snapshot()
	if len(deviceCalls) != 1 || deviceCalls[0].hostID != "h1" || deviceCalls[0].deviceID != "d1" {
		t.Fatalf("attribution = %+v", deviceCalls)
	}
	if len(records) != 1 || records[0].workspace != "workspace-device" ||
		records[0].in != 0 || records[0].out != uint64(len("device-body")) {
		t.Fatalf("records = %+v", records)
	}
}

func TestRelayUsageDeviceAttributionFailureStaysUnattributed(t *testing.T) {
	fixture, meter := relayUsageFixture(t)
	meter.deviceErr = errors.New("grant gone")
	handler := fixture.server.recordRelayUsage(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		recordDeviceIdentity(r.Context(), auth.Identity{DeviceID: "d1"})
		_, _ = w.Write([]byte("body"))
	}))
	meta := &requestMeta{route: "/v1/requests/{request_id}", params: map[string]string{"request_id": "r1"}}
	request := httptest.NewRequest(http.MethodGet, "/v1/requests/r1", nil)
	request = request.WithContext(withRequestMeta(request.Context(), meta))
	handler.ServeHTTP(httptest.NewRecorder(), request)
	if _, records := meter.snapshot(); len(records) != 0 {
		t.Fatalf("failed attribution recorded: %+v", records)
	}
}
