package external_test

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// lostAckEnforcer applies the durable grant revocation, then reports the
// regional acknowledgement as lost. A retry finds the grant already enforced.
type lostAckEnforcer struct {
	data       *store.Store
	sqlitePath string
	loseAck    bool
	calls      int
	effective  int
}

func (e *lostAckEnforcer) EnforceRevocationScope(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	e.calls++
	for _, grant := range scope.Grants {
		revoked, err := grantRevoked(ctx, e.sqlitePath, grant.HostID, grant.DeviceID)
		if err != nil {
			return store.EnforcementReceipt{Scope: scope}, err
		}
		if !revoked {
			e.effective++
			if err := e.data.RevokeGrant(ctx, grant.HostID, grant.DeviceID, time.Now().UTC()); err != nil {
				return store.EnforcementReceipt{Scope: scope}, err
			}
		}
	}
	if e.loseAck {
		e.loseAck = false
		return store.EnforcementReceipt{Scope: scope}, errors.New("simulated lost regional acknowledgement")
	}
	return store.EnforcementReceipt{Scope: scope, Absent: true}, nil
}

func enrollIntegrationHost(t *testing.T, data *store.Store, workspace, hostID, revision, operationID string, now time.Time) {
	t.Helper()
	ctx := context.Background()
	operation := store.ExternalOperation{
		OperationID: operationID, AuthorizationID: "auth-" + operationID,
		Purpose: external.PurposeHostEnrollment, WorkspaceID: workspace, RegionID: "region",
		HostID: hostID, PayloadDigest: []byte{1}, EnrollmentRevision: revision,
		State: "operation_committed",
	}
	if _, _, _, err := data.EnrollHost(ctx, operation, store.ExternalEnrollment{
		HostID: hostID, WorkspaceID: workspace, EnrollmentRevision: revision,
		State: "enrollment_pending", HostSigningPublicKey: bytes.Repeat([]byte{3}, 32),
		HostPqPublicKey: bytes.Repeat([]byte{1}, 32),
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := data.EnsureHost(ctx, hostID); err != nil {
		t.Fatal(err)
	}
	if _, advanced, err := data.MarkEnrollmentReady(ctx, hostID, now); err != nil || !advanced {
		t.Fatalf("enrollment %s did not become ready: %v", hostID, err)
	}
}

// A retry after a lost regional acknowledgement completes the same pending
// revocation once and never revokes the sibling Host grant.
func TestCloudDeviceRevocationRetryAfterLostAcknowledgementIsIdempotent(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, device = "workspace", "device"
	enrollIntegrationHost(t, data, workspace, "host-a", "1", "enroll-a", now)
	enrollIntegrationHost(t, data, workspace, "host-b", "1", "enroll-b", now)
	for _, host := range []string{"host-a", "host-b"} {
		if err := data.CreatePairedDevice(ctx, host, device, "fingerprint", bytes.Repeat([]byte{8}, 32), now); err != nil {
			t.Fatal(err)
		}
	}

	enforcer := &lostAckEnforcer{data: data, sqlitePath: db.SQLitePath, loseAck: true}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.DeviceGrants, deps.DeviceEnforcer = data, enforcer
	service, err := external.New(deps)
	if err != nil {
		t.Fatal(err)
	}
	if err := service.RevokeDeviceGrant(ctx, workspace, "host-a", device); !errors.Is(err, external.ErrEnforcementUnavailable) {
		t.Fatalf("lost acknowledgement should stay pending, got %v", err)
	}
	if enforcer.calls != 1 || enforcer.effective != 1 {
		t.Fatalf("first enforcement calls=%d effective=%d", enforcer.calls, enforcer.effective)
	}
	if state, err := data.CloudDeviceGrantStatus(ctx, workspace, "host-a", device); err != nil || state != "pending" {
		t.Fatalf("pending status = %q, err=%v", state, err)
	}
	if revoked, err := grantRevoked(ctx, db.SQLitePath, "host-b", device); err != nil || revoked {
		t.Fatalf("sibling grant was revoked by the first attempt: %v, %v", revoked, err)
	}

	// The retry reuses the durable fence recorded by the first attempt and
	// enforces the grant exactly once.
	if err := service.RevokeDeviceGrant(ctx, workspace, "host-a", device); err != nil {
		t.Fatalf("retry could not complete enforcement: %v", err)
	}
	if enforcer.calls != 2 || enforcer.effective != 1 {
		t.Fatalf("retry enforcement calls=%d effective=%d", enforcer.calls, enforcer.effective)
	}
	if state, err := data.CloudDeviceGrantStatus(ctx, workspace, "host-a", device); err != nil || state != "revoked" {
		t.Fatalf("enforced status = %q, err=%v", state, err)
	}
	if revoked, err := grantRevoked(ctx, db.SQLitePath, "host-a", device); err != nil || !revoked {
		t.Fatalf("target grant not revoked: %v, %v", revoked, err)
	}
	if revoked, err := grantRevoked(ctx, db.SQLitePath, "host-b", device); err != nil || revoked {
		t.Fatalf("sibling grant did not survive the retry: %v, %v", revoked, err)
	}
}

// The device_cleared projection removes a real SQLite tombstone through the
// service seam; with the generation fence gone and no grant, the pair no
// longer reports a revoked fence.
func TestClearDeviceRevocationFromLogClearsRealTombstone(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-a", "device"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-clear", now)
	if _, err := data.BeginCloudDeviceRevocation(ctx, workspace, host, device, now); err != nil {
		t.Fatalf("record tombstone: %v", err)
	}
	if state, err := data.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "pending" {
		t.Fatalf("status before clear = %q, err=%v, want pending tombstone", state, err)
	}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.DeviceGrants = data
	service, err := external.New(deps)
	if err != nil {
		t.Fatal(err)
	}
	if err := service.ClearDeviceRevocationFromLog(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("clear through service: %v", err)
	}
	if _, err := data.CloudDeviceGrantStatus(ctx, workspace, host, device); !errors.Is(err, store.ErrCloudGrantMissing) {
		t.Fatalf("status after clear = %v, want ErrCloudGrantMissing", err)
	}
}

func grantRevoked(ctx context.Context, sqlitePath, hostID, deviceID string) (bool, error) {
	conn, err := sql.Open("sqlite", "file:"+sqlitePath+"?mode=ro")
	if err != nil {
		return false, err
	}
	defer conn.Close()
	var revoked bool
	err = conn.QueryRowContext(ctx, `SELECT COALESCE(revoked_at IS NOT NULL, 1)
		FROM grants WHERE host_id = ? AND device_id = ?`, hostID, deviceID).Scan(&revoked)
	return revoked, err
}
