package httpapi

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/enforce"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

type revokeTestPresence struct{}

func (revokeTestPresence) IsHostOnline(context.Context, string) bool { return false }

type revokeTestTransport struct{}

func (revokeTestTransport) PublishAndAwait(context.Context, string, *whalereinv1.HostRequest, time.Duration) (*whalereinv1.HostResult, error) {
	return nil, errors.New("revoke route test does not publish Host requests")
}

type revokeTestRegistry struct{}

func (revokeTestRegistry) LiveRefs(func(ws.Principal) bool) []ws.Ref { return nil }
func (revokeTestRegistry) KickRefs(func(ws.Principal) bool, int, string) []ws.Ref {
	return nil
}
func (revokeTestRegistry) KickRef(ws.Ref) bool { return false }
func (revokeTestRegistry) DropHostScope(func(ws.Principal) bool, string) int {
	return 0
}
func (revokeTestRegistry) DropDeviceScope(func(ws.Principal) bool, string) int {
	return 0
}

type revokeRecordingPublisher struct {
	published  int
	lastDevice string
}

func (p *revokeRecordingPublisher) PublishDeviceEvent(_ context.Context, _, deviceID string, _ []byte) error {
	p.published++
	p.lastDevice = deviceID
	return nil
}

// storePermitAdmitter is a minimal store-backed App-session permit admitter
// for the device self-revoke route. It returns the installed session while
// ActiveDeviceSession reports it live and fails like the real admitter once
// the session is revoked, so a retry with the old credential answers 401.
type storePermitAdmitter struct {
	db        *store.Store
	token     string
	sessionID string
	now       func() time.Time
}

func (a storePermitAdmitter) AdmitSessionPermit(ctx context.Context, token string) (store.DeviceSession, error) {
	if token != a.token {
		return store.DeviceSession{}, store.ErrNotFound
	}
	return a.db.ActiveDeviceSession(ctx, a.sessionID, a.now())
}

func seedSessionOnlyRouteHost(t *testing.T, ctx context.Context, db *store.Store, hostID, workspace string, now time.Time) {
	t.Helper()
	operation := store.ExternalOperation{
		OperationID: "op-" + hostID, AuthorizationID: "auth-op-" + hostID,
		Purpose: "host_enrollment", WorkspaceID: workspace, RegionID: "region",
		HostID: hostID, PayloadDigest: []byte{1}, EnrollmentRevision: "1",
		State: "operation_committed",
	}
	if _, _, _, err := db.EnrollHost(ctx, operation, store.ExternalEnrollment{
		HostID: hostID, WorkspaceID: workspace, EnrollmentRevision: "1",
		State: "enrollment_pending", HostSigningPublicKey: bytes.Repeat([]byte{3}, 32),
		HostPqPublicKey: bytes.Repeat([]byte{1}, 32),
	}); err != nil {
		t.Fatalf("enroll host %s: %v", hostID, err)
	}
	if _, err := db.EnsureHost(ctx, hostID); err != nil {
		t.Fatalf("ensure host %s: %v", hostID, err)
	}
	if _, advanced, err := db.MarkEnrollmentReady(ctx, hostID, now); err != nil || !advanced {
		t.Fatalf("mark enrollment ready %s: advanced=%v err=%v", hostID, advanced, err)
	}
}

func insertRouteDeviceRow(t *testing.T, ctx context.Context, info *storetest.DB, deviceID string) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+info.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	if _, err := raw.ExecContext(ctx,
		`INSERT INTO devices (device_id, public_key_fingerprint) VALUES (?1, 'fingerprint')`, deviceID); err != nil {
		_ = raw.Close()
		t.Fatalf("seed devices row: %v", err)
	}
	if err := raw.Close(); err != nil {
		t.Fatalf("close raw sqlite: %v", err)
	}
}

func newRevokeRouteAuth(t *testing.T, db *store.Store) (*admission.Service, *auth.Service) {
	t.Helper()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	admissionService, err := admission.New(admission.Dependencies{Store: db, Logger: logger})
	if err != nil {
		t.Fatalf("admission service: %v", err)
	}
	enforcer := enforce.New(admissionService)
	enforcer.SetRegistry(revokeTestRegistry{})
	authService, err := auth.New(auth.Dependencies{
		Store: db, Sessions: db, Admission: admissionService, Enforcer: enforcer,
		Presence: revokeTestPresence{}, Transport: revokeTestTransport{},
		Config: auth.Config{
			AdminToken: "admin-token", ProtocolVersion: 1, RevocationAckTimeout: time.Second,
			SessionAuthorityRevision: "authority",
		},
		Metrics: diagnostics.NewMetrics(),
		Masker:  diagnostics.NewMaskerWithKey([]byte("revoke-route-test")),
		Logger:  logger,
	})
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	return admissionService, authService
}

func newRevokeRouteServer(t *testing.T, authService *auth.Service) *Server {
	t.Helper()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	server, err := New(Dependencies{
		Auth: authService, Pairing: &fakePairing{}, Readiness: diagnostics.NewReadiness(),
		Metrics: diagnostics.NewMetrics(), Masker: diagnostics.NewMaskerWithKey([]byte("http")),
		Logger: logger, MaxBodyBytes: 1 << 20,
	})
	if err != nil {
		t.Fatalf("http server: %v", err)
	}
	return server
}

func eventEnvelopeForDevice(t *testing.T, hostID, deviceID string) []byte {
	t.Helper()
	envelope, err := proto.Marshal(&whalereinv1.EventEnvelope{
		HostId: hostID, DeviceId: deviceID, RelayVersion: ws.RelayEpoch,
	})
	if err != nil {
		t.Fatalf("marshal event envelope: %v", err)
	}
	return envelope
}

// TestDeleteDeviceRevokesSessionOnlyManagedSessions drives the real public
// DELETE /v1/devices/{device_id} route through a real auth service, real
// admission cache, real EventRouter and real SQLite store for migrated
// session-only pairs with and without a pre-existing devices row. Both Hosts in
// the workspace are warmed/authorized before DELETE. It asserts 204 (including
// a repeated administrator revocation), the terminal session_revoked denial,
// inactive store authority, warm admission denial (Authorize and Check) and
// that EventRouter publishes no Host control event for the revoked device.
func TestDeleteDeviceRevokesSessionOnlyManagedSessions(t *testing.T) {
	for _, shape := range []struct {
		name    string
		withRow bool
	}{
		{name: "session-only without devices row"},
		{name: "session-only with devices row", withRow: true},
	} {
		t.Run(shape.name, func(t *testing.T) {
			ctx := context.Background()
			db, info := storetest.NewSQLite(t)
			now := time.Now().UTC().Truncate(time.Millisecond)
			const (
				hostID      = "host-mig"
				hostSibling = "host-mig-sibling"
				deviceID    = "dev-mig"
				workspace   = "ws-mig"
				sessionID   = "session-dev-mig"
			)
			hosts := []string{hostID, hostSibling}
			for _, host := range hosts {
				seedSessionOnlyRouteHost(t, ctx, db, host, workspace, now)
			}
			session := store.DeviceSession{
				ID: sessionID, WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
				KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
				CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
			}
			if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
				t.Fatalf("admit device session: %v", err)
			}
			if shape.withRow {
				insertRouteDeviceRow(t, ctx, info, deviceID)
			}

			admissionService, authService := newRevokeRouteAuth(t, db)
			server := newRevokeRouteServer(t, authService)
			identity := auth.Identity{DeviceID: deviceID, SessionID: sessionID, ExpiresAt: session.ExpiresAt}

			// Startup warm installs both session-only Hosts in the admission
			// cache, and each Host's authority lease succeeds before DELETE.
			if err := admissionService.Warm(ctx); err != nil {
				t.Fatalf("admission warm: %v", err)
			}
			for _, host := range hosts {
				if err := authService.AuthorizeHost(ctx, identity, host); err != nil {
					t.Fatalf("precondition AuthorizeHost(%s) = %v, want authorized before DELETE", host, err)
				}
				if allowed, err := admissionService.Authorize(ctx, host, deviceID); err != nil || !allowed {
					t.Fatalf("precondition admission.Authorize(%s) = %v, %v; want true", host, allowed, err)
				}
			}

			publisher := &revokeRecordingPublisher{}
			router, err := ws.NewEventRouter(ws.EventRouterDependencies{
				Admission: admissionService, Publisher: publisher,
				Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
			})
			if err != nil {
				t.Fatalf("event router: %v", err)
			}
			// The same router publishes for the live pair before revocation,
			// proving a zero count after DELETE is meaningful.
			if err := router.Handle(ctx, hostID, eventEnvelopeForDevice(t, hostID, deviceID)); err != nil {
				t.Fatalf("precondition EventRouter.Handle = %v", err)
			}
			if publisher.published != 1 || publisher.lastDevice != deviceID {
				t.Fatalf("precondition publisher = published:%d device:%q, want 1/%s", publisher.published, publisher.lastDevice, deviceID)
			}
			publisher.published, publisher.lastDevice = 0, ""

			headers := map[string]string{"Authorization": "Bearer admin-token"}
			recorder := doRequest(t, server.PublicHandler(), http.MethodDelete, "/v1/devices/"+deviceID, nil, headers)
			if recorder.Code != http.StatusNoContent {
				t.Fatalf("DELETE /v1/devices/%s = %d body=%s, want 204", deviceID, recorder.Code, recorder.Body.String())
			}
			// The revoked device can no longer use its managed session and every
			// authority lease names the terminal session revocation reason.
			var denial *auth.AuthorityDenial
			for _, host := range hosts {
				if err := authService.AuthorizeHost(ctx, identity, host); !errors.As(err, &denial) || denial.Reason != auth.ReasonSessionRevoked {
					t.Fatalf("post-DELETE AuthorizeHost(%s) = %v, want AuthorityDenial reason=%s", host, err, auth.ReasonSessionRevoked)
				}
				if allowed, err := admissionService.Authorize(ctx, host, deviceID); err != nil || allowed {
					t.Fatalf("post-DELETE warm admission.Authorize(%s,%s) = %v, %v; want denied without error", host, deviceID, allowed, err)
				}
				if allowed, known := admissionService.Check(host, deviceID); allowed || !known {
					t.Fatalf("post-DELETE warm admission.Check(%s,%s) = allowed:%v known:%v; want denied and known", host, deviceID, allowed, known)
				}
				if err := router.Handle(ctx, host, eventEnvelopeForDevice(t, host, deviceID)); err != nil {
					t.Fatalf("post-DELETE EventRouter.Handle(%s) = %v, want silent drop", host, err)
				}
			}
			if publisher.published != 0 {
				t.Fatalf("post-DELETE EventRouter published %d Host control event(s) for the revoked session-only device", publisher.published)
			}
			// Control: a fresh admission cache over the same store also refuses.
			freshAdmission, err := admission.New(admission.Dependencies{
				Store: db, Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
			})
			if err != nil {
				t.Fatalf("fresh admission: %v", err)
			}
			if allowed, err := freshAdmission.Authorize(ctx, hostID, deviceID); err != nil || allowed {
				t.Fatalf("fresh-cache admission.Authorize(%s,%s) = %v, %v; want false", hostID, deviceID, allowed, err)
			}
			if _, err := db.ActiveDeviceSession(ctx, sessionID, now); !errors.Is(err, store.ErrNotFound) {
				t.Fatalf("post-DELETE ActiveDeviceSession = %v, want ErrNotFound", err)
			}
			for _, host := range hosts {
				if grant, err := db.AdmissionGrantFor(ctx, host, deviceID); !errors.Is(err, store.ErrNotFound) {
					t.Fatalf("post-DELETE AdmissionGrantFor(%s) = %+v, %v; want ErrNotFound", host, grant, err)
				}
			}
			// A later Host reconciliation must keep the persistent revocation
			// denials and EventRouter drop intact (RV-A-001 + RV-A-006).
			for _, host := range hosts {
				if err := admissionService.ReconcileHost(ctx, host); err != nil {
					t.Fatalf("post-DELETE ReconcileHost(%s): %v", host, err)
				}
				if allowed, err := admissionService.Authorize(ctx, host, deviceID); err != nil || allowed {
					t.Fatalf("post-DELETE ReconcileHost reopened admission.Authorize(%s,%s) = %v, %v", host, deviceID, allowed, err)
				}
				if err := router.Handle(ctx, host, eventEnvelopeForDevice(t, host, deviceID)); err != nil {
					t.Fatalf("post-DELETE reconciled EventRouter.Handle(%s) = %v, want silent drop", host, err)
				}
			}
			if publisher.published != 0 {
				t.Fatalf("post-DELETE reconciled EventRouter published %d Host control event(s) for the revoked device", publisher.published)
			}
			// A repeated administrator deletion of the same revoked device stays
			// idempotent and still answers 204; admission stays denied.
			recorder = doRequest(t, server.PublicHandler(), http.MethodDelete, "/v1/devices/"+deviceID, nil, headers)
			if recorder.Code != http.StatusNoContent {
				t.Fatalf("repeated DELETE /v1/devices/%s = %d body=%s, want 204", deviceID, recorder.Code, recorder.Body.String())
			}
			for _, host := range hosts {
				if allowed, err := admissionService.Authorize(ctx, host, deviceID); err != nil || allowed {
					t.Fatalf("repeated DELETE reopened admission.Authorize(%s,%s) = %v, %v", host, deviceID, allowed, err)
				}
			}
		})
	}
}

// TestRepairedSessionOnlyDeviceDoesNotReauthorizeSiblingHost repairs a revoked
// session-only device on Host A only (new active grant + new managed session),
// then proves the Device session layer, Host paging, auth.Service and a fresh
// authority service all keep sibling Host B denied, while Host A is authorized
// again. Once Host B also receives an active grant, both Hosts are lifted.
func TestRepairedSessionOnlyDeviceDoesNotReauthorizeSiblingHost(t *testing.T) {
	ctx := context.Background()
	db, info := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	const (
		hostA     = "host-a"
		hostB     = "host-b"
		deviceID  = "dev-repair"
		workspace = "ws-repair"
	)
	seedSessionOnlyRouteHost(t, ctx, db, hostA, workspace, now)
	seedSessionOnlyRouteHost(t, ctx, db, hostB, workspace, now)
	session := store.DeviceSession{
		ID: "session-repair-1", WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatalf("admit first session: %v", err)
	}
	admissionService, authService := newRevokeRouteAuth(t, db)
	identity := auth.Identity{DeviceID: deviceID, SessionID: session.ID, ExpiresAt: session.ExpiresAt}
	if err := admissionService.Warm(ctx); err != nil {
		t.Fatalf("warm: %v", err)
	}
	for _, host := range []string{hostA, hostB} {
		if err := authService.AuthorizeHost(ctx, identity, host); err != nil {
			t.Fatalf("precondition AuthorizeHost(%s) = %v", host, err)
		}
	}
	if err := authService.RevokeDevice(ctx, deviceID); err != nil {
		t.Fatalf("RevokeDevice: %v", err)
	}
	for _, host := range []string{hostA, hostB} {
		if allowed, err := admissionService.Authorize(ctx, host, deviceID); err != nil || allowed {
			t.Fatalf("post-revoke warm admission.Authorize(%s) = %v, %v; want false", host, allowed, err)
		}
	}

	raw, err := sql.Open("sqlite", "file:"+info.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	defer func() { _ = raw.Close() }()
	// Confirmed repair pairing on Host A only: new active grant + newly issued
	// session S2, admitted through the real admission.Allow path.
	if _, err := raw.ExecContext(ctx, `INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES (?1, ?2, 2, 0, 1)`, hostA, deviceID); err != nil {
		t.Fatalf("insert repair grant for %s: %v", hostA, err)
	}
	session2 := store.DeviceSession{
		ID: "session-repair-2", WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{10}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session2, now); err != nil {
		t.Fatalf("admit repaired session: %v", err)
	}
	if err := admissionService.Allow(ctx, hostA, deviceID); err != nil {
		t.Fatalf("admission.Allow(%s) after repair commit: %v", hostA, err)
	}
	permission, err := db.ActiveDeviceSession(ctx, session2.ID, now)
	if err != nil {
		t.Fatalf("repaired ActiveDeviceSession: %v", err)
	}
	if allows, err := db.DeviceSessionAllowsHost(ctx, permission, hostA); err != nil || !allows {
		t.Fatalf("repaired DeviceSessionAllowsHost(%s) = %v, %v; want true", hostA, allows, err)
	}
	if allows, err := db.DeviceSessionAllowsHost(ctx, permission, hostB); err != nil || allows {
		t.Fatalf("repaired DeviceSessionAllowsHost(%s) = %v, %v; want false (only Host A was repaired)", hostB, allows, err)
	}
	sessionHosts, err := db.DeviceSessionHosts(ctx, permission)
	if err != nil || !sessionHosts[hostA] || sessionHosts[hostB] {
		t.Fatalf("repaired DeviceSessionHosts = %v, %v; want {%s} only", sessionHosts, err, hostA)
	}
	page, err := db.ListDeviceSessionHostsPage(ctx, permission, 10, 0)
	if err != nil {
		t.Fatalf("ListDeviceSessionHostsPage: %v", err)
	}
	seenA, seenB := false, false
	for _, host := range page {
		seenA = seenA || host.HostID == hostA
		seenB = seenB || host.HostID == hostB
	}
	if !seenA || seenB {
		t.Fatalf("ListDeviceSessionHostsPage after repair on A = %+v; want %s only", page, hostA)
	}
	if grant, err := db.AdmissionGrantFor(ctx, hostB, deviceID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("sibling AdmissionGrantFor after repair on A = %+v, %v; want ErrNotFound", grant, err)
	}
	repairedIdentity := auth.Identity{DeviceID: deviceID, SessionID: session2.ID, ExpiresAt: session2.ExpiresAt}
	if err := authService.AuthorizeHost(ctx, repairedIdentity, hostA); err != nil {
		t.Fatalf("repaired AuthorizeHost(%s) = %v, want authorized", hostA, err)
	}
	// Warm cache on the shared admission service still holds the pre-revoke
	// entries; the sibling must be denied by the session layer and admission.
	if err := authService.AuthorizeHost(ctx, repairedIdentity, hostB); err == nil {
		t.Fatalf("AuthorizeHost(%s) succeeded after repair on Host A only (stale warm cache must not reopen sibling)", hostB)
	}
	if allowed, err := admissionService.Authorize(ctx, hostB, deviceID); err != nil || allowed {
		t.Fatalf("warm admission.Authorize(%s) after repair on A = %v, %v; want false", hostB, allowed, err)
	}
	freshAdmission, freshAuth := newRevokeRouteAuth(t, db)
	if err := freshAuth.AuthorizeHost(ctx, repairedIdentity, hostB); err == nil {
		t.Fatalf("fresh-cache AuthorizeHost(%s) succeeded without a grant for that Host", hostB)
	}
	if allowed, err := freshAdmission.Authorize(ctx, hostB, deviceID); err != nil || allowed {
		t.Fatalf("fresh admission.Authorize(%s) = %v, %v; want false", hostB, allowed, err)
	}

	// When Host B also receives an active grant (and its admission Allow),
	// both Hosts are authorizable again.
	if _, err := raw.ExecContext(ctx, `INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES (?1, ?2, 2, 0, 1)`, hostB, deviceID); err != nil {
		t.Fatalf("insert repair grant for %s: %v", hostB, err)
	}
	if err := admissionService.Allow(ctx, hostB, deviceID); err != nil {
		t.Fatalf("admission.Allow(%s) after second repair commit: %v", hostB, err)
	}
	for _, host := range []string{hostA, hostB} {
		if allows, err := db.DeviceSessionAllowsHost(ctx, permission, host); err != nil || !allows {
			t.Fatalf("both-granted DeviceSessionAllowsHost(%s) = %v, %v; want true", host, allows, err)
		}
		if err := authService.AuthorizeHost(ctx, repairedIdentity, host); err != nil {
			t.Fatalf("both-granted AuthorizeHost(%s) = %v, want authorized", host, err)
		}
	}
	bothHosts, err := db.DeviceSessionHosts(ctx, permission)
	if err != nil || !bothHosts[hostA] || !bothHosts[hostB] {
		t.Fatalf("both-granted DeviceSessionHosts = %v, %v; want both Hosts", bothHosts, err)
	}
}

// TestDeviceSelfRevokeRouteRevokesSessionOnlyManagedDevice exercises the
// device-bearer self-revoke branch of DELETE /v1/devices/{device_id} through a
// store-backed App-session permit admitter for both device shapes. The first
// self-revoke answers 204 and fences admission; replaying the same credential
// answers 401 because the managed session is no longer live.
func TestDeviceSelfRevokeRouteRevokesSessionOnlyManagedDevice(t *testing.T) {
	for _, shape := range []struct {
		name    string
		withRow bool
	}{
		{name: "session-only without devices row"},
		{name: "session-only with devices row", withRow: true},
	} {
		t.Run(shape.name, func(t *testing.T) {
			ctx := context.Background()
			db, info := storetest.NewSQLite(t)
			now := time.Now().UTC().Truncate(time.Millisecond)
			const (
				hostID    = "host-self"
				deviceID  = "dev-self"
				workspace = "ws-self"
				sessionID = "session-dev-self"
			)
			seedSessionOnlyRouteHost(t, ctx, db, hostID, workspace, now)
			session := store.DeviceSession{
				ID: sessionID, WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
				KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
				CredentialHash: bytes.Repeat([]byte{11}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
			}
			if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
				t.Fatalf("admit device session: %v", err)
			}
			if shape.withRow {
				insertRouteDeviceRow(t, ctx, info, deviceID)
			}
			admissionService, authService := newRevokeRouteAuth(t, db)
			authService.ConfigureSessionPermits(storePermitAdmitter{
				db: db, token: "device-permit", sessionID: sessionID,
				now: func() time.Time { return now },
			}, nil)
			server := newRevokeRouteServer(t, authService)
			if err := admissionService.Warm(ctx); err != nil {
				t.Fatalf("warm: %v", err)
			}
			identity, err := authService.AuthenticateDeviceToken(ctx, "device-permit")
			if err != nil || identity.DeviceID != deviceID || identity.SessionID != sessionID {
				t.Fatalf("precondition AuthenticateDeviceToken = %+v, %v", identity, err)
			}
			if allowed, err := admissionService.Authorize(ctx, hostID, deviceID); err != nil || !allowed {
				t.Fatalf("precondition admission.Authorize = %v, %v; want true", allowed, err)
			}

			headers := map[string]string{"Authorization": "Bearer device-permit"}
			recorder := doRequest(t, server.PublicHandler(), http.MethodDelete, "/v1/devices/"+deviceID, nil, headers)
			if recorder.Code != http.StatusNoContent {
				t.Fatalf("self DELETE /v1/devices/%s = %d body=%s, want 204", deviceID, recorder.Code, recorder.Body.String())
			}
			if allowed, err := admissionService.Authorize(ctx, hostID, deviceID); err != nil || allowed {
				t.Fatalf("post-self-revoke admission.Authorize = %v, %v; want false", allowed, err)
			}
			if _, err := authService.AuthenticateDeviceToken(ctx, "device-permit"); err == nil {
				t.Fatal("old device credential still authenticated after self-revoke")
			}
			recorder = doRequest(t, server.PublicHandler(), http.MethodDelete, "/v1/devices/"+deviceID, nil, headers)
			if recorder.Code != http.StatusUnauthorized {
				t.Fatalf("replayed self DELETE with revoked credential = %d body=%s, want 401", recorder.Code, recorder.Body.String())
			}
		})
	}
}

// TestDeleteDeviceRouteUnknownAndExpiredOnlyReturnNotFound keeps the negative
// route cases: an unknown device and a device whose only managed session has
// already expired are not treated as existing revocable devices.
func TestDeleteDeviceRouteUnknownAndExpiredOnlyReturnNotFound(t *testing.T) {
	ctx := context.Background()
	db, info := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	const (
		hostID    = "host-expired"
		deviceID  = "dev-expired"
		workspace = "ws-expired"
		sessionID = "session-dev-expired"
	)
	seedSessionOnlyRouteHost(t, ctx, db, hostID, workspace, now)
	session := store.DeviceSession{
		ID: sessionID, WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{12}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatalf("admit device session: %v", err)
	}
	raw, err := sql.Open("sqlite", "file:"+info.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	if _, err := raw.ExecContext(ctx, `UPDATE device_sessions SET expires_at=?1 WHERE session_id=?2`,
		now.Add(-time.Hour).UnixMilli(), sessionID); err != nil {
		_ = raw.Close()
		t.Fatalf("expire session: %v", err)
	}
	if err := raw.Close(); err != nil {
		t.Fatalf("close raw sqlite: %v", err)
	}
	_, authService := newRevokeRouteAuth(t, db)
	server := newRevokeRouteServer(t, authService)
	headers := map[string]string{"Authorization": "Bearer admin-token"}
	for _, target := range []string{deviceID, "dev-never-seen"} {
		recorder := doRequest(t, server.PublicHandler(), http.MethodDelete, "/v1/devices/"+target, nil, headers)
		if recorder.Code != http.StatusNotFound {
			t.Fatalf("DELETE /v1/devices/%s = %d body=%s, want 404", target, recorder.Code, recorder.Body.String())
		}
	}
}
