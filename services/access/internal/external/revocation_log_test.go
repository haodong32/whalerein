package external

import (
	"context"
	"encoding/json"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestRevocationRemovalTargetParsesCentralSnakeCaseJSON(t *testing.T) {
	raw := json.RawMessage(`{"workspace_id":"ws-1","host_id":"host-1","enrollment_operation_id":"op-1","enrollment_revision":"rev-2"}`)
	var parsed revocationRemovalTarget
	if err := json.Unmarshal(raw, &parsed); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if parsed.WorkspaceID != "ws-1" || parsed.HostID != "host-1" ||
		parsed.EnrollmentOperationID != "op-1" || parsed.EnrollmentRevision != "rev-2" {
		t.Fatalf("parsed = %+v", parsed)
	}
}

func TestRemoveHostFromLogAndRevokeDeviceFromLogIgnoreForeignNodes(t *testing.T) {
	ctx := context.Background()
	service, _, _ := newService(t)

	// Host enrolled on another Access node (not present in this node's SQLite):
	// RemoveHostFromLog must return nil so the revocation cursor advances.
	target := json.RawMessage(`{"workspace_id":"ws-other","host_id":"host-other","enrollment_operation_id":"op-other","enrollment_revision":"1"}`)
	if err := service.RemoveHostFromLog(ctx, "host-other", "rm-op-other", target); err != nil {
		t.Fatalf("RemoveHostFromLog on foreign host returned error: %v", err)
	}

	// Device on a Host not present on this Access node:
	// RevokeDeviceFromLog must return nil so the revocation cursor advances.
	if err := service.RevokeDeviceFromLog(ctx, "ws-other", "host-other", "dev-other"); err != nil {
		t.Fatalf("RevokeDeviceFromLog on foreign host returned error: %v", err)
	}
}

// TestRemoveHostFromLogSurfacesATargetMismatch proves a real divergence is not
// reported as applied: a mismatch must fail the page so the cursor stays put
// and the node stops admitting instead of silently skipping the removal.
func TestRemoveHostFromLogSurfacesATargetMismatch(t *testing.T) {
	ctx := context.Background()
	h := newHarness(t)
	if _, err := h.service.EnrollHost(ctx, h.data.request); err != nil {
		t.Fatal(err)
	}
	target := json.RawMessage(`{"workspace_id":"ws-foreign","enrollment_operation_id":"op-1","enrollment_revision":"1"}`)
	if err := h.service.RemoveHostFromLog(ctx, "host-1", "rm-op", target); !errors.Is(err, ErrOperationConflict) {
		t.Fatalf("target mismatch = %v, want %v", err, ErrOperationConflict)
	}
}

func TestClearDeviceRevocationFromLogValidatesAndFailsClosed(t *testing.T) {
	ctx := context.Background()
	if err := (&Service{}).ClearDeviceRevocationFromLog(ctx, "ws-1", "host-1", "dev-1"); err == nil {
		t.Fatal("nil service accepted a device_cleared entry")
	}
	h := newHarness(t)
	for name, ids := range map[string][3]string{
		"workspace": {"", "host-1", "dev-1"},
		"host":      {"ws-1", "", "dev-1"},
		"device":    {"ws-1", "host-1", ""},
	} {
		if err := h.service.ClearDeviceRevocationFromLog(ctx, ids[0], ids[1], ids[2]); err == nil {
			t.Fatalf("%s missing id was accepted", name)
		}
	}
	grants := h.service.deviceGrants.(*testDeviceGrants)
	if err := h.service.ClearDeviceRevocationFromLog(ctx, "ws-1", "host-1", "dev-1"); err != nil {
		t.Fatalf("valid clear: %v", err)
	}
	if len(grants.events) != 1 || grants.events[0] != "clear" {
		t.Fatalf("device grant store events = %v, want one clear", grants.events)
	}
	// An unavailable or misconfigured store must fail the page so the cursor
	// does not advance past a fence that was not cleared.
	h.service.deviceGrants = nil
	if err := h.service.ClearDeviceRevocationFromLog(ctx, "ws-1", "host-1", "dev-1"); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("missing store error = %v, want %v", err, ErrEnforcementUnavailable)
	}
	h.service.deviceGrants = grants
	grants.fail = store.ErrUnavailable
	if err := h.service.ClearDeviceRevocationFromLog(ctx, "ws-1", "host-1", "dev-1"); err == nil {
		t.Fatal("unavailable store did not fail the device_cleared entry")
	}
}
