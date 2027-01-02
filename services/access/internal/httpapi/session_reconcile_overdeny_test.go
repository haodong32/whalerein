package httpapi

import (
	"bytes"
	"context"
	"database/sql"
	"io"
	"log/slog"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// TestReconcileHostDoesNotOverDenyRenewedSessionOnlySession reproduces the
// expired-then-renewed regression: after a legitimate expiry reconcile fences
// the stale warm entry, a never-revoked device logging in with a new live
// session must be authorized again on the shared admission/auth services
// without waiting for a second Host reconcile or restart.
func TestReconcileHostDoesNotOverDenyRenewedSessionOnlySession(t *testing.T) {
	ctx := context.Background()
	db, info := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	const (
		hostID    = "host-renew"
		deviceID  = "dev-renew"
		workspace = "ws-renew"
	)
	seedSessionOnlyRouteHost(t, ctx, db, hostID, workspace, now)
	admissionService, authService := newRevokeRouteAuth(t, db)
	session1 := store.DeviceSession{
		ID: "session-renew-1", WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{0x61}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session1, now); err != nil {
		t.Fatalf("admit first session: %v", err)
	}
	if err := admissionService.Warm(ctx); err != nil {
		t.Fatalf("warm: %v", err)
	}
	identity1 := auth.Identity{DeviceID: deviceID, SessionID: session1.ID, ExpiresAt: session1.ExpiresAt}
	if err := authService.AuthorizeHost(ctx, identity1, hostID); err != nil {
		t.Fatalf("precondition AuthorizeHost: %v", err)
	}
	if allowed, err := admissionService.Authorize(ctx, hostID, deviceID); err != nil || !allowed {
		t.Fatalf("precondition admission.Authorize = %v, %v; want true", allowed, err)
	}

	raw, err := sql.Open("sqlite", "file:"+info.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	// Session expiry: no global device revoke, no devices row, no grant.
	if _, err := raw.ExecContext(ctx, `UPDATE device_sessions SET expires_at=?1 WHERE session_id=?2`,
		now.Add(-time.Hour).UnixMilli(), session1.ID); err != nil {
		_ = raw.Close()
		t.Fatalf("expire session: %v", err)
	}
	if err := raw.Close(); err != nil {
		t.Fatalf("close raw sqlite: %v", err)
	}
	// The Host readiness/reconnect reconcile fences the stale warm entry.
	if err := admissionService.ReconcileHost(ctx, hostID); err != nil {
		t.Fatalf("ReconcileHost after expiry: %v", err)
	}
	if allowed, err := admissionService.Authorize(ctx, hostID, deviceID); err != nil || allowed {
		t.Fatalf("post-expiry reconcile Authorize = %v, %v; want false", allowed, err)
	}

	// The same never-revoked device logs in again with a new live session.
	session2 := store.DeviceSession{
		ID: "session-renew-2", WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{0x62}, 32), Revision: 1, ExpiresAt: now.Add(2 * time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session2, now); err != nil {
		t.Fatalf("admit renewed session: %v", err)
	}
	active, err := db.ActiveDeviceSession(ctx, session2.ID, now)
	if err != nil {
		t.Fatalf("renewed ActiveDeviceSession: %v", err)
	}
	if allows, err := db.DeviceSessionAllowsHost(ctx, active, hostID); err != nil || !allows {
		t.Fatalf("renewed DeviceSessionAllowsHost = %v, %v; want true", allows, err)
	}
	if grant, err := db.AdmissionGrantFor(ctx, hostID, deviceID); err != nil || !grant.Active {
		t.Fatalf("renewed AdmissionGrantFor = %+v, %v; want active", grant, err)
	}
	identity2 := auth.Identity{DeviceID: deviceID, SessionID: session2.ID, ExpiresAt: session2.ExpiresAt}
	if allowed, err := admissionService.Authorize(ctx, hostID, deviceID); err != nil || !allowed {
		t.Fatalf("BUG RV-A-006: renewed live session denied on shared admission after ReconcileHost: Authorize=%v, %v; Denied=%v", allowed, err, admissionService.Denied(hostID, deviceID))
	}
	if err := authService.AuthorizeHost(ctx, identity2, hostID); err != nil {
		t.Fatalf("BUG RV-A-006: renewed live session denied by AuthorizeHost after ReconcileHost: %v", err)
	}
	// Control: a fresh admission service over the same store allows.
	freshAdmission, freshAuth := newRevokeRouteAuth(t, db)
	if allowed, err := freshAdmission.Authorize(ctx, hostID, deviceID); err != nil || !allowed {
		t.Fatalf("control fresh admission.Authorize = %v, %v; want true", allowed, err)
	}
	if err := freshAuth.AuthorizeHost(ctx, identity2, hostID); err != nil {
		t.Fatalf("control fresh AuthorizeHost = %v; want authorized", err)
	}
}

// TestReconcileHostNotPoisonedByInactiveLookup reproduces the inactive-lookup
// poisoning regression: a Host control event for a device that has not logged
// in yet must not cause a later ReconcileHost to permanently deny that
// never-revoked device's first legitimate live session.
func TestReconcileHostNotPoisonedByInactiveLookup(t *testing.T) {
	ctx := context.Background()
	db, _ := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	const (
		hostID    = "host-poison"
		deviceID  = "dev-poison"
		workspace = "ws-poison"
	)
	seedSessionOnlyRouteHost(t, ctx, db, hostID, workspace, now)
	admissionService, authService := newRevokeRouteAuth(t, db)
	if err := admissionService.Warm(ctx); err != nil {
		t.Fatalf("warm: %v", err)
	}
	publisher := &revokeRecordingPublisher{}
	router, err := ws.NewEventRouter(ws.EventRouterDependencies{
		Admission: admissionService, Publisher: publisher,
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("event router: %v", err)
	}
	// A Host control event for its not-yet-logged-in device drops the event and
	// performs an authoritative inactive lookup.
	if err := router.Handle(ctx, hostID, eventEnvelopeForDevice(t, hostID, deviceID)); err != nil {
		t.Fatalf("EventRouter.Handle for absent device: %v", err)
	}
	if publisher.published != 0 {
		t.Fatalf("precondition event published=%d, want 0", publisher.published)
	}
	if err := admissionService.ReconcileHost(ctx, hostID); err != nil {
		t.Fatalf("ReconcileHost: %v", err)
	}

	// The never-revoked device logs in for the first time.
	session := store.DeviceSession{
		ID: "session-poison-1", WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{0x63}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatalf("admit first session: %v", err)
	}
	active, err := db.ActiveDeviceSession(ctx, session.ID, now)
	if err != nil {
		t.Fatalf("first ActiveDeviceSession: %v", err)
	}
	if allows, err := db.DeviceSessionAllowsHost(ctx, active, hostID); err != nil || !allows {
		t.Fatalf("first DeviceSessionAllowsHost = %v, %v; want true", allows, err)
	}
	if grant, err := db.AdmissionGrantFor(ctx, hostID, deviceID); err != nil || !grant.Active {
		t.Fatalf("first AdmissionGrantFor = %+v, %v; want active", grant, err)
	}
	identity := auth.Identity{DeviceID: deviceID, SessionID: session.ID, ExpiresAt: session.ExpiresAt}
	if allowed, err := admissionService.Authorize(ctx, hostID, deviceID); err != nil || !allowed {
		t.Fatalf("BUG RV-A-006: never-revoked device's first live session denied after inactive lookup + ReconcileHost: Authorize=%v, %v; Denied=%v", allowed, err, admissionService.Denied(hostID, deviceID))
	}
	if err := authService.AuthorizeHost(ctx, identity, hostID); err != nil {
		t.Fatalf("BUG RV-A-006: never-revoked device's first live session denied by AuthorizeHost: %v", err)
	}
	freshAdmission, freshAuth := newRevokeRouteAuth(t, db)
	if allowed, err := freshAdmission.Authorize(ctx, hostID, deviceID); err != nil || !allowed {
		t.Fatalf("control fresh admission.Authorize = %v, %v; want true", allowed, err)
	}
	if err := freshAuth.AuthorizeHost(ctx, identity, hostID); err != nil {
		t.Fatalf("control fresh AuthorizeHost = %v; want authorized", err)
	}
}
