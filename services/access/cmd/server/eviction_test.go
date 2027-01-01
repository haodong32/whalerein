package main

import (
	"context"
	"database/sql"
	"errors"
	"io"
	"log/slog"
	"reflect"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// recordingEvictionTransport records the live transport cleanup requested by a
// Host eviction without admitting any WebSocket connections.
type recordingEvictionTransport struct {
	kicked        []string
	dropped       []string
	matchesDevice []bool
}

func (r *recordingEvictionTransport) KickHost(hostID string) int {
	r.kicked = append(r.kicked, hostID)
	return 1
}

func (r *recordingEvictionTransport) DropHostScope(match func(ws.Principal) bool, hostID string) int {
	r.dropped = append(r.dropped, hostID)
	r.matchesDevice = append(r.matchesDevice, match(ws.Principal{
		Kind: ws.KindDevice, HostID: hostID, DeviceID: "device-evicted",
	}))
	return 1
}

// readyEnrollmentStub stands in for external.HandleHostReady, letting a test
// advance the durable enrollment exactly when readiness is processed.
type readyEnrollmentStub struct {
	onReady func()
}

func (s readyEnrollmentStub) HandleHostReady(context.Context, string) error {
	if s.onReady != nil {
		s.onReady()
	}
	return nil
}

type failingReadyEnroller struct{ err error }

func (f failingReadyEnroller) HandleHostReady(context.Context, string) error { return f.err }

type failingAdmissionReconciler struct {
	err   error
	calls int
}

func (f *failingAdmissionReconciler) ReconcileHost(context.Context, string) error {
	f.calls++
	return f.err
}

type failingAdmissionFencer struct {
	err   error
	calls int
}

func (f *failingAdmissionFencer) Reconcile(context.Context) error {
	f.calls++
	return f.err
}

func seedReadyEnrollment(t *testing.T, db *storetest.DB, hostID, revision string, generation int64) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(`
		INSERT INTO external_enrollments
			(host_id, workspace_id, enrollment_revision, host_signing_public_key,
			 host_pq_public_key, relay_credential_hash, operation_id, state, generation)
		VALUES (?1, 'workspace', ?2, X'0102', X'0304', X'0506', ?3, 'enrollment_ready', ?4)`,
		hostID, revision, "op-"+hostID, generation); err != nil {
		t.Fatalf("seed ready enrollment %s: %v", hostID, err)
	}
}

func seedPairingGrant(t *testing.T, db *storetest.DB, hostID, deviceID string, enrollmentGeneration int64) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(`
		INSERT INTO devices (device_id) VALUES (?1) ON CONFLICT(device_id) DO NOTHING;
		INSERT INTO grants (host_id, device_id, enrollment_generation, grant_generation)
		VALUES (?2, ?1, ?3, 1)`,
		deviceID, hostID, enrollmentGeneration); err != nil {
		t.Fatalf("seed grant %s/%s: %v", hostID, deviceID, err)
	}
}

// A Host eviction deletes its enrollment, so grant_authority makes its grants
// inactive immediately. Admission must not keep serving a cached active grant
// for the admission TTL: the evicted Host is gone, and a later re-enrollment
// under a higher generation must not revive the old cached authorization.
func TestEvictHostsFencesCachedAdmissionGrants(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	const (
		evictedHost = "host-evicted"
		evictedDev  = "device-evicted"
		otherHost   = "host-other"
		otherDev    = "device-other"
	)
	seedReadyEnrollment(t, db, evictedHost, "1", 1)
	seedPairingGrant(t, db, evictedHost, evictedDev, 1)
	seedReadyEnrollment(t, db, otherHost, "1", 1)
	seedPairingGrant(t, db, otherHost, otherDev, 1)

	admissionService, err := admission.New(admission.Dependencies{
		Store:  s,
		Config: admission.Config{TTL: time.Hour},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("admission service: %v", err)
	}
	// Warm the cached active grants, as a live node would.
	if allowed, err := admissionService.Authorize(ctx, evictedHost, evictedDev); err != nil || !allowed {
		t.Fatalf("warm evicted grant: allowed=%v err=%v", allowed, err)
	}
	if allowed, err := admissionService.Authorize(ctx, otherHost, otherDev); err != nil || !allowed {
		t.Fatalf("warm unrelated grant: allowed=%v err=%v", allowed, err)
	}
	if allowed, known := admissionService.Check(evictedHost, evictedDev); !allowed || !known {
		t.Fatalf("warm Check: allowed=%v known=%v", allowed, known)
	}
	if grant, err := s.AdmissionGrantFor(ctx, evictedHost, evictedDev); err != nil || !grant.Active {
		t.Fatalf("durable grant before eviction = %+v, err=%v, want active", grant, err)
	}

	transport := &recordingEvictionTransport{}
	evictor := hostEvictor{store: s, admission: admissionService, transport: transport}
	if err := evictor.EvictHosts(ctx, []string{evictedHost}, time.Time{}); err != nil {
		t.Fatalf("evict hosts: %v", err)
	}

	if !reflect.DeepEqual(transport.kicked, []string{evictedHost}) {
		t.Fatalf("kicked hosts = %v, want [%s]", transport.kicked, evictedHost)
	}
	if !reflect.DeepEqual(transport.dropped, []string{evictedHost}) {
		t.Fatalf("dropped Host scopes = %v, want [%s]", transport.dropped, evictedHost)
	}
	if !reflect.DeepEqual(transport.matchesDevice, []bool{true}) {
		t.Fatalf("DropHostScope device predicate matched = %v, want [true]", transport.matchesDevice)
	}

	// The durable authority view already fences the evicted Host...
	if grant, err := s.AdmissionGrantFor(ctx, evictedHost, evictedDev); err != nil || grant.Active {
		t.Fatalf("durable grant after eviction = %+v, err=%v, want inactive", grant, err)
	}
	// ...and cached admission must agree immediately, not after the TTL.
	if allowed, err := admissionService.Authorize(ctx, evictedHost, evictedDev); err != nil || allowed {
		t.Fatalf("cached admission still allowed the evicted Host: allowed=%v err=%v", allowed, err)
	}
	if allowed, known := admissionService.Check(evictedHost, evictedDev); allowed || !known {
		t.Fatalf("cached Check after eviction: allowed=%v known=%v, want denied and known", allowed, known)
	}
	// An unrelated Host stays admitted.
	if allowed, err := admissionService.Authorize(ctx, otherHost, otherDev); err != nil || !allowed {
		t.Fatalf("unrelated Host was denied by eviction: allowed=%v err=%v", allowed, err)
	}

	// A re-enrollment brings the Host back under a higher generation. The old
	// generation's cached authorization must not be resurrected.
	seedReadyEnrollment(t, db, evictedHost, "2", 2)
	if allowed, err := admissionService.Authorize(ctx, evictedHost, evictedDev); err != nil || allowed {
		t.Fatalf("old evicted grant reopened across re-enrollment: allowed=%v err=%v", allowed, err)
	}
	if allowed, known := admissionService.Check(evictedHost, evictedDev); allowed || !known {
		t.Fatalf("old evicted Check across re-enrollment: allowed=%v known=%v, want denied and known", allowed, known)
	}
}

// A Host that returns under the same enrollment generation revives the grant
// preserved by eviction in grant_authority. Readiness must refresh the Host's
// admission decisions so the eviction denial does not outlive that return.
func TestEvictedGrantRevivesOnSameGenerationReturn(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	const (
		host   = "host-returned"
		device = "device-returned"
	)
	seedReadyEnrollment(t, db, host, "1", 1)
	seedPairingGrant(t, db, host, device, 1)

	admissionService, err := admission.New(admission.Dependencies{
		Store:  s,
		Config: admission.Config{TTL: time.Hour},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("admission service: %v", err)
	}
	if allowed, err := admissionService.Authorize(ctx, host, device); err != nil || !allowed {
		t.Fatalf("warm grant: allowed=%v err=%v", allowed, err)
	}
	evictor := hostEvictor{store: s, admission: admissionService, transport: &recordingEvictionTransport{}}
	if err := evictor.EvictHosts(ctx, []string{host}, time.Time{}); err != nil {
		t.Fatalf("evict hosts: %v", err)
	}
	if allowed, err := admissionService.Authorize(ctx, host, device); err != nil || allowed {
		t.Fatalf("evicted Host was still admitted: allowed=%v err=%v", allowed, err)
	}

	// Re-enroll with the same revision/generation, as when a Host returns
	// after moving away without a new revision. Readiness advances enrollment
	// and then refreshes admission.
	advance := readyEnrollmentStub{onReady: func() {
		seedReadyEnrollment(t, db, host, "1", 1)
	}}
	if err := advanceHostReadyAndAdmission(ctx, host, advance, admissionService); err != nil {
		t.Fatalf("advance host ready: %v", err)
	}
	if grant, err := s.AdmissionGrantFor(ctx, host, device); err != nil || !grant.Active {
		t.Fatalf("returned durable grant = %+v, err=%v, want active", grant, err)
	}
	if allowed, err := admissionService.Authorize(ctx, host, device); err != nil || !allowed {
		t.Fatalf("same-generation return did not revive admission: allowed=%v err=%v", allowed, err)
	}
	if allowed, known := admissionService.Check(host, device); !allowed || !known {
		t.Fatalf("returned Check: allowed=%v known=%v, want allowed and known", allowed, known)
	}
}

func TestAdvanceHostReadyAndAdmissionErrorPaths(t *testing.T) {
	ctx := context.Background()
	advanceErr := errors.New("enrollment readiness failed")
	reconciler := &failingAdmissionReconciler{}
	if err := advanceHostReadyAndAdmission(ctx, "host-1", failingReadyEnroller{err: advanceErr}, reconciler); !errors.Is(err, advanceErr) {
		t.Fatalf("advance error = %v, want %v", err, advanceErr)
	}
	if reconciler.calls != 0 {
		t.Fatalf("admission reconciled after enrollment failure: calls=%d", reconciler.calls)
	}

	admissionErr := errors.New("admission unavailable")
	if err := advanceHostReadyAndAdmission(ctx, "host-1", readyEnrollmentStub{}, &failingAdmissionReconciler{err: admissionErr}); !errors.Is(err, admissionErr) {
		t.Fatalf("admission error = %v, want %v", err, admissionErr)
	}
	if err := advanceHostReadyAndAdmission(ctx, "host-1", nil, nil); err != nil {
		t.Fatalf("nil advance returned %v, want nil", err)
	}
}

// A failed admission reconcile must not skip the rest of the eviction fence:
// durable enrollment eviction already committed, transport cleanup still runs,
// and the reconcile error is returned to the caller.
func TestEvictHostsRunsTransportCleanupWhenAdmissionReconcileFails(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	const (
		host   = "host-evict-reconcile-fail"
		device = "device-evict-reconcile-fail"
	)
	seedReadyEnrollment(t, db, host, "1", 1)
	seedPairingGrant(t, db, host, device, 1)

	reconcileErr := errors.New("admission reconcile unavailable")
	fencer := &failingAdmissionFencer{err: reconcileErr}
	transport := &recordingEvictionTransport{}
	evictor := hostEvictor{store: s, admission: fencer, transport: transport}
	err := evictor.EvictHosts(ctx, []string{host}, time.Time{})
	if !errors.Is(err, reconcileErr) {
		t.Fatalf("EvictHosts error = %v, want wrapped %v", err, reconcileErr)
	}
	if fencer.calls != 1 {
		t.Fatalf("reconcile calls = %d, want 1", fencer.calls)
	}
	if _, err := s.Enrollment(ctx, host); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("external enrollment after eviction = %v, want ErrNotFound", err)
	}
	if grant, err := s.AdmissionGrantFor(ctx, host, device); err != nil || grant.Active {
		t.Fatalf("durable grant after eviction = %+v, err=%v, want inactive", grant, err)
	}
	if !reflect.DeepEqual(transport.kicked, []string{host}) {
		t.Fatalf("kicked hosts = %v, want [%s]", transport.kicked, host)
	}
	if !reflect.DeepEqual(transport.dropped, []string{host}) {
		t.Fatalf("dropped Host scopes = %v, want [%s]", transport.dropped, host)
	}
	if !reflect.DeepEqual(transport.matchesDevice, []bool{true}) {
		t.Fatalf("DropHostScope device predicate matched = %v, want [true]", transport.matchesDevice)
	}
}
