package external

import (
	"context"
	"encoding/json"
	"testing"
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
