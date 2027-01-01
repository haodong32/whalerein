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
	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// seedEnrollmentWithProofKeys inserts a ready/pending enrollment carrying the
// exact hybrid keys a managedReadyProof was signed with, so route.Service can
// verify the readiness proof against the durable store row.
func seedEnrollmentWithProofKeys(t *testing.T, db *storetest.DB, enrollment store.ExternalEnrollment, state string, generation int64) {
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
		VALUES (?1, ?2, '1', ?3, ?4, X'0506', ?5, ?6, ?7)`,
		enrollment.HostID, enrollment.WorkspaceID, enrollment.HostSigningPublicKey,
		enrollment.HostPqPublicKey, "op-"+enrollment.HostID, state, generation); err != nil {
		t.Fatalf("seed enrollment %s: %v", enrollment.HostID, err)
	}
}

// storeReadyAdvancer is the real durable MarkEnrollmentReady transition as the
// HostReady enrollment callback.
type storeReadyAdvancer struct{ store *store.Store }

func (a storeReadyAdvancer) HandleHostReady(ctx context.Context, hostID string) error {
	_, _, err := a.store.MarkEnrollmentReady(ctx, hostID, time.Now().UTC())
	return err
}

func newEvictionAdmission(t *testing.T, s *store.Store) *admission.Service {
	t.Helper()
	service, err := admission.New(admission.Dependencies{
		Store:  s,
		Config: admission.Config{TTL: time.Hour},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("admission service: %v", err)
	}
	return service
}

func evictionReplay(context.Context, string) error { return nil }

// TestFreshlyReattachedHostSurvivesStaleEvictionList is the deterministic
// regression for the eviction-list TOCTOU: Central computed evictHostIds=[fresh]
// from a heartbeat state snapshot taken before the Host re-attached to this
// node, then the HostReady was observed, the route opened and the enrollment
// became ready here, and only afterwards was the earlier eviction list applied.
// The fresh return must keep its enrollment, route, admission and connection
// while the genuinely stale Host in the same list is still evicted.
func TestFreshlyReattachedHostSurvivesStaleEvictionList(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	const (
		freshHost = "host-fresh-return"
		freshDev  = "device-fresh-return"
		staleHost = "host-stale-moved"
		staleDev  = "device-stale-moved"
	)
	base := time.Now().UTC().Truncate(time.Second)
	snapshotAt := base // heartbeat state snapshot Central used for its eviction list

	// Both Hosts were present in the snapshot's enrollment report.
	ready, freshEnrollment := managedReadyProof(t, freshHost, base.Add(5*time.Second))
	seedEnrollmentWithProofKeys(t, db, freshEnrollment, "enrollment_ready", 2)
	seedPairingGrant(t, db, freshHost, freshDev, 2)
	_, staleEnrollment := managedReadyProof(t, staleHost, base)
	seedEnrollmentWithProofKeys(t, db, staleEnrollment, "enrollment_ready", 1)
	seedPairingGrant(t, db, staleHost, staleDev, 1)

	admissionService := newEvictionAdmission(t, s)
	for _, pair := range [][2]string{{freshHost, freshDev}, {staleHost, staleDev}} {
		if allowed, err := admissionService.Authorize(ctx, pair[0], pair[1]); err != nil || !allowed {
			t.Fatalf("warm grant %s/%s: allowed=%v err=%v", pair[0], pair[1], allowed, err)
		}
	}

	// A new HostReady arrives at this node after the snapshot: attach opens the
	// route and readiness advances the enrollment here.
	currentNow := base.Add(5 * time.Second)
	control := &processReadyControl{}
	var handleEnrollment func(context.Context, string) error
	routes := &route.Service{
		Enrollments: s, Control: control,
		NodeID: "node-a", Incarnation: "inc-1",
		Now: func() time.Time { return currentNow },
	}
	handleEnrollment = func(ctx context.Context, hostID string) error {
		return advanceHostReadyAndAdmission(ctx, hostID, storeReadyAdvancer{store: s}, admissionService)
	}
	routes.OnAttached = handleEnrollment
	if err := processHostReady(ctx, freshHost, ready, routes, nil, evictionReplay, handleEnrollment, nil); err != nil {
		t.Fatalf("fresh HostReady attach: %v", err)
	}
	if route, open := routes.Route(freshHost); !open || route.GetGeneration() != 3 {
		t.Fatalf("fresh route = %+v open=%v, want generation 3 open", route, open)
	}
	if !routes.FreshSince(freshHost, snapshotAt) {
		t.Fatal("precondition: fresh attach is not newer than the eviction snapshot")
	}

	// The earlier heartbeat response is now applied.
	currentNow = base.Add(10 * time.Second)
	transport := &recordingEvictionTransport{}
	evictor := hostEvictor{
		store: s, admission: admissionService, transport: transport,
		fresh: routes.FreshSince,
	}
	if err := evictor.EvictHosts(ctx, []string{freshHost, staleHost}, snapshotAt); err != nil {
		t.Fatalf("apply eviction list: %v", err)
	}

	if !reflect.DeepEqual(transport.kicked, []string{staleHost}) {
		t.Fatalf("kicked hosts = %v, want only stale Host [%s]", transport.kicked, staleHost)
	}
	if !reflect.DeepEqual(transport.dropped, []string{staleHost}) {
		t.Fatalf("dropped Host scopes = %v, want only stale Host [%s]", transport.dropped, staleHost)
	}
	// Fresh return survives in every layer.
	if stored, err := s.Enrollment(ctx, freshHost); err != nil || stored.HostID != freshHost {
		t.Fatalf("fresh enrollment after stale eviction = %+v, %v; want retained", stored, err)
	}
	if grant, err := s.AdmissionGrantFor(ctx, freshHost, freshDev); err != nil || !grant.Active {
		t.Fatalf("fresh grant after stale eviction = %+v, %v; want active", grant, err)
	}
	if allowed, err := admissionService.Authorize(ctx, freshHost, freshDev); err != nil || !allowed {
		t.Fatalf("fresh admission after stale eviction: allowed=%v err=%v, want allowed", allowed, err)
	}
	if route, open := routes.Route(freshHost); !open || route.GetGeneration() != 3 {
		t.Fatalf("fresh route after stale eviction = %+v open=%v, want still open", route, open)
	}

	// The genuinely stale Host is evicted as before.
	if _, err := s.Enrollment(ctx, staleHost); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("stale enrollment after eviction = %v, want ErrNotFound", err)
	}
	if grant, err := s.AdmissionGrantFor(ctx, staleHost, staleDev); err != nil || grant.Active {
		t.Fatalf("stale grant after eviction = %+v, %v; want inactive", grant, err)
	}
	if allowed, err := admissionService.Authorize(ctx, staleHost, staleDev); err != nil || allowed {
		t.Fatalf("stale admission after eviction: allowed=%v err=%v, want denied", allowed, err)
	}
}

// TestStaleHostWithOldLocalRouteIsStillEvicted proves the fence is freshness,
// not mere local route existence: a Host whose route opened before the
// eviction snapshot (the Host has since moved to another node) is still evicted
// and kicked.
func TestStaleHostWithOldLocalRouteIsStillEvicted(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	const (
		host = "host-old-local-route"
		dev  = "device-old-local-route"
	)
	base := time.Now().UTC().Truncate(time.Second)
	attachAt := base.Add(time.Second)
	ready, enrollment := managedReadyProof(t, host, attachAt)
	seedEnrollmentWithProofKeys(t, db, enrollment, "enrollment_ready", 2)
	seedPairingGrant(t, db, host, dev, 2)
	admissionService := newEvictionAdmission(t, s)
	if allowed, err := admissionService.Authorize(ctx, host, dev); err != nil || !allowed {
		t.Fatalf("warm grant: allowed=%v err=%v", allowed, err)
	}
	currentNow := attachAt
	routes := &route.Service{
		Enrollments: s, Control: &processReadyControl{},
		NodeID: "node-a", Incarnation: "inc-1",
		Now: func() time.Time { return currentNow },
	}
	if err := processHostReady(ctx, host, ready, routes, nil, evictionReplay, nil, nil); err != nil {
		t.Fatalf("old attach: %v", err)
	}
	if route, open := routes.Route(host); !open || route.GetGeneration() != 3 {
		t.Fatalf("old local route = %+v open=%v, want open", route, open)
	}
	// The Host has since moved elsewhere; Central's heartbeat snapshot is newer
	// than the local route open time.
	snapshotAt := base.Add(5 * time.Second)
	if routes.FreshSince(host, snapshotAt) {
		t.Fatal("precondition: old local route was reported fresh for a later snapshot")
	}
	currentNow = base.Add(10 * time.Second)
	transport := &recordingEvictionTransport{}
	evictor := hostEvictor{store: s, admission: admissionService, transport: transport, fresh: routes.FreshSince}
	if err := evictor.EvictHosts(ctx, []string{host}, snapshotAt); err != nil {
		t.Fatalf("evict stale Host: %v", err)
	}
	if !reflect.DeepEqual(transport.kicked, []string{host}) || !reflect.DeepEqual(transport.dropped, []string{host}) {
		t.Fatalf("stale Host was not kicked/dropped: kicked=%v dropped=%v", transport.kicked, transport.dropped)
	}
	if _, err := s.Enrollment(ctx, host); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("stale enrollment after eviction = %v, want ErrNotFound", err)
	}
	if allowed, err := admissionService.Authorize(ctx, host, dev); err != nil || allowed {
		t.Fatalf("stale admission after eviction: allowed=%v err=%v, want denied", allowed, err)
	}
}

// TestQueuedReturnAttachSurvivesEvictionAndCompletesOnReconcile covers the
// queued-attach variant: a returning Host's first attach hits a transient
// control failure and is queued while the stale eviction list is applied. The
// in-progress return must survive; once Reconcile succeeds, enrollment
// readiness and admission complete instead of dead-ending on ErrNotFound.
func TestQueuedReturnAttachSurvivesEvictionAndCompletesOnReconcile(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	const (
		host = "host-queued-return"
		dev  = "device-queued-return"
	)
	base := time.Now().UTC().Truncate(time.Second)
	snapshotAt := base
	attachAt := base.Add(5 * time.Second)
	ready, enrollment := managedReadyProof(t, host, attachAt)
	seedEnrollmentWithProofKeys(t, db, enrollment, "enrollment_pending", 2)
	seedPairingGrant(t, db, host, dev, 2)
	admissionService := newEvictionAdmission(t, s)

	currentNow := attachAt
	control := &processReadyControl{err: errors.New("route control unavailable")}
	var handleEnrollment func(context.Context, string) error
	routes := &route.Service{
		Enrollments: s, Control: control,
		NodeID: "node-a", Incarnation: "inc-1",
		Now: func() time.Time { return currentNow },
	}
	handleEnrollment = func(ctx context.Context, hostID string) error {
		return advanceHostReadyAndAdmission(ctx, hostID, storeReadyAdvancer{store: s}, admissionService)
	}
	routes.OnAttached = handleEnrollment
	if err := processHostReady(ctx, host, ready, routes, nil, evictionReplay, handleEnrollment, nil); err == nil {
		t.Fatal("transient attach unexpectedly succeeded")
	}
	if routes.PendingCount() != 1 {
		t.Fatalf("pending queued attach = %d, want 1", routes.PendingCount())
	}
	if !routes.FreshSince(host, snapshotAt) {
		t.Fatal("queued returning attach was not reported fresh")
	}

	// Apply the stale eviction list while the attach is queued: the returning
	// Host must not lose its enrollment or connection.
	currentNow = base.Add(10 * time.Second)
	transport := &recordingEvictionTransport{}
	evictor := hostEvictor{store: s, admission: admissionService, transport: transport, fresh: routes.FreshSince}
	if err := evictor.EvictHosts(ctx, []string{host}, snapshotAt); err != nil {
		t.Fatalf("apply eviction list: %v", err)
	}
	if len(transport.kicked) != 0 || len(transport.dropped) != 0 {
		t.Fatalf("queued returning Host was kicked/dropped: kicked=%v dropped=%v", transport.kicked, transport.dropped)
	}
	if stored, err := s.Enrollment(ctx, host); err != nil || stored.State != "enrollment_pending" {
		t.Fatalf("queued returning enrollment after eviction = %+v, %v; want retained pending", stored, err)
	}

	// The control outage clears; Reconcile attaches and readiness completes.
	control.err = nil
	currentNow = base.Add(15 * time.Second)
	if err := routes.Reconcile(ctx); err != nil {
		t.Fatalf("reconcile queued return: %v", err)
	}
	if route, open := routes.Route(host); !open || route.GetGeneration() != 3 {
		t.Fatalf("route after reconcile = %+v open=%v, want generation 3 open", route, open)
	}
	if routes.PendingCount() != 0 {
		t.Fatalf("pending after reconcile = %d, want 0", routes.PendingCount())
	}
	if stored, err := s.Enrollment(ctx, host); err != nil || stored.State != "enrollment_ready" {
		t.Fatalf("enrollment after reconcile = %+v, %v; want enrollment_ready", stored, err)
	}
	if grant, err := s.AdmissionGrantFor(ctx, host, dev); err != nil || !grant.Active {
		t.Fatalf("returned durable grant = %+v, %v; want active", grant, err)
	}
	if allowed, err := admissionService.Authorize(ctx, host, dev); err != nil || !allowed {
		t.Fatalf("returned admission: allowed=%v err=%v, want allowed", allowed, err)
	}
}
