package route

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

type enrollmentFake struct {
	enrollment store.ExternalEnrollment
	err        error
}

func (f enrollmentFake) Enrollment(context.Context, string) (store.ExternalEnrollment, error) {
	return f.enrollment, f.err
}

func fixture(t *testing.T) (ed25519.PublicKey, ed25519.PrivateKey, []byte, store.ExternalEnrollment) {
	t.Helper()
	signing, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	noise := testfixture.PQKey(signing)
	return signing, private, noise, store.ExternalEnrollment{
		HostID: "host", WorkspaceID: "workspace", State: "enrollment_ready",
		HostSigningPublicKey: signing, HostPqPublicKey: noise,
	}
}

func readyProof(signing ed25519.PrivateKey, noise []byte, now time.Time) *whalereinv1.HostReady {
	const service, environment, hostID, nodeID, incarnation, challenge = "svc", "env", "host", "node-a", "inc-1", "challenge"
	generation := uint64(3)
	summary := routeproof.Summary{AuthorityID: "authority", DisplayName: "Test Studio", AgentCount: 2, ConnectedClients: 1, AtUnixMs: now.UnixMilli()}
	message := []byte(routeproof.Canonical(service, environment, hostID, nodeID, incarnation, challenge, generation, noise, now, summary))
	signature := testfixture.Sign(signing, message)
	return &whalereinv1.HostReady{
		AuthorityId: summary.AuthorityID, DisplayName: summary.DisplayName,
		AgentCount: summary.AgentCount, ConnectedClients: summary.ConnectedClients, SummaryAtUnixMs: summary.AtUnixMs,
		HostId: hostID, RouteGeneration: generation, RouteChallenge: challenge,
		RouteSignedAtUnixMs: now.UnixMilli(), RouteSignature: signature[:ed25519.SignatureSize], RoutePqSignature: signature[ed25519.SignatureSize:],
		RouteService: service, RouteEnvironment: environment,
		IdentityEd25519PublicKey: signing.Public().(ed25519.PublicKey), IdentityPqPublicKey: noise,
	}
}

func markClosing(ready *whalereinv1.HostReady, private ed25519.PrivateKey) {
	ready.RouteClosing = true
	message := routeproof.Canonical(ready.RouteService, ready.RouteEnvironment, ready.HostId, "node-a",
		"inc-1", ready.RouteChallenge, ready.RouteGeneration, ready.IdentityPqPublicKey,
		time.UnixMilli(ready.RouteSignedAtUnixMs), readySummary(ready)) + "|closing"
	signature := testfixture.Sign(private, []byte(message))
	ready.RouteSignature = signature[:ed25519.SignatureSize]
	ready.RoutePqSignature = signature[ed25519.SignatureSize:]
}

// syncCloud is the fake sync transport used by the route tests. It records
// every request and answers push events with a caller-supplied responder.
type syncCloud struct {
	requests []*whalereinv1.NodeSyncRequest
	respond  func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int)
}

func newSyncCloud(t *testing.T, respond func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int)) (*syncCloud, *accesssync.Client) {
	t.Helper()
	if respond == nil {
		respond = committedRouteResponder
	}
	cloud := &syncCloud{respond: respond}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/sync" {
			http.NotFound(w, r)
			return
		}
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		request := &whalereinv1.NodeSyncRequest{}
		if err := protojson.Unmarshal(raw, request); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		cloud.requests = append(cloud.requests, request)
		if !request.GetPush() {
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, "{}")
			return
		}
		response, status := cloud.respond(request)
		if status != 0 {
			w.WriteHeader(status)
			return
		}
		if response == nil {
			response = &whalereinv1.NodeSyncResponse{}
		}
		body, err := protojson.Marshal(response)
		if err != nil {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(body)
	}))
	t.Cleanup(server.Close)
	db, err := store.Open(context.Background(), filepath.Join(t.TempDir(), "sync.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(context.Background()); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	client, err := accesssync.New(accesssync.Config{
		BaseURL: server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1",
		PushTimeout: 200 * time.Millisecond, RequestTimeout: 200 * time.Millisecond,
	}, db, nil)
	if err != nil {
		t.Fatal(err)
	}
	return cloud, client
}

func syncControlFixture(t *testing.T, respond func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int)) (*SyncControl, *syncCloud) {
	t.Helper()
	cloud, client := newSyncCloud(t, respond)
	return &SyncControl{Client: client, Timeout: 200 * time.Millisecond}, cloud
}

func committedRouteResponder(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
	return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
		switch event.GetKind() {
		case accesssync.KindHostRouteAttach:
			return routeAttachEvent(event, whalereinv1.RouteOutcome_ROUTE_COMMITTED)
		case accesssync.KindHostRouteClose:
			return routeCloseEvent(event, whalereinv1.RouteOutcome_ROUTE_COMMITTED)
		case accesssync.KindRouteInventory:
			inventory := event.GetPayload().GetRouteInventory()
			return &whalereinv1.NodeSyncEventResult{
				EventId: event.GetEventId(), Status: accesssync.EventResultApplied,
				Receipt: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_RouteInventoryAck{
					RouteInventoryAck: &whalereinv1.NodeInventoryAck{InventorySequence: inventory.GetSequence()},
				}},
			}
		default:
			return &whalereinv1.NodeSyncEventResult{
				EventId: event.GetEventId(), Status: accesssync.EventResultRefused, Error: "unknown_event_kind",
			}
		}
	}), 0
}

func eventsResponse(request *whalereinv1.NodeSyncRequest,
	result func(*whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult) *whalereinv1.NodeSyncResponse {
	response := &whalereinv1.NodeSyncResponse{}
	for _, event := range request.GetEvents() {
		response.EventResults = append(response.EventResults, result(event))
	}
	return response
}

func routeAttachEvent(event *whalereinv1.NodeSyncEvent, outcome whalereinv1.RouteOutcome) *whalereinv1.NodeSyncEventResult {
	return &whalereinv1.NodeSyncEventResult{
		EventId: event.GetEventId(), Status: routeStatus(outcome),
		Receipt: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_RouteAttachReceipt{
			RouteAttachReceipt: &whalereinv1.HostRouteAttachReceipt{Outcome: outcome},
		}},
	}
}

func routeCloseEvent(event *whalereinv1.NodeSyncEvent, outcome whalereinv1.RouteOutcome) *whalereinv1.NodeSyncEventResult {
	return &whalereinv1.NodeSyncEventResult{
		EventId: event.GetEventId(), Status: routeStatus(outcome),
		Receipt: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_RouteCloseReceipt{
			RouteCloseReceipt: &whalereinv1.HostRouteCloseReceipt{Outcome: outcome},
		}},
	}
}

func routeStatus(outcome whalereinv1.RouteOutcome) string {
	switch outcome {
	case whalereinv1.RouteOutcome_ROUTE_COMMITTED, whalereinv1.RouteOutcome_ROUTE_IDEMPOTENT:
		return accesssync.EventResultApplied
	case whalereinv1.RouteOutcome_ROUTE_STALE:
		return accesssync.EventResultStale
	case whalereinv1.RouteOutcome_ROUTE_CONFLICT:
		return accesssync.EventResultConflict
	default:
		return accesssync.EventResultRefused
	}
}

func (c *syncCloud) events(kind string) []*whalereinv1.NodeSyncEvent {
	var out []*whalereinv1.NodeSyncEvent
	for _, request := range c.requests {
		for _, event := range request.GetEvents() {
			if event.GetKind() == kind {
				out = append(out, event)
			}
		}
	}
	return out
}

func (c *syncCloud) count(kind string) int {
	return len(c.events(kind))
}

func TestAttachVerifiesAndForwardsTheExactTuple(t *testing.T) {
	signing, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, cloud := syncControlFixture(t, nil)
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err != nil {
		t.Fatal(err)
	}
	attach := cloud.events(accesssync.KindHostRouteAttach)[0].GetPayload().GetHostRouteAttach()
	if attach.GetNodeId() != "node-a" || attach.GetGeneration() != 3 || !attach.GetNodeObserved() || attach.GetWorkspaceId() != "workspace" {
		t.Fatalf("forwarded attach = %#v", attach)
	}
	if attach.GetAgentCount() != 2 || attach.GetConnectedClients() != 1 || attach.GetDisplayName() != "Test Studio" ||
		attach.GetSummaryAtUnixMs() != now.UnixMilli() || attach.GetSummaryReceivedAtUnixMs() != now.UnixMilli() {
		t.Fatalf("forwarded summary = %#v", attach)
	}
	if string(attach.GetHostPqPublicKey()) != string(noise) || string(attach.GetHostSigningPublicKey()) != string(signing) {
		t.Fatal("forwarded keys changed")
	}
}

func TestAttachRefusesWrongKeysClockAndDisabledEnrollment(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	base := Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	proof := readyProof(private, noise, now)
	tampered := proto.Clone(proof).(*whalereinv1.HostReady)
	tampered.IdentityPqPublicKey = make([]byte, 32)
	if err := base.Attach(context.Background(), "host", tampered); err == nil {
		t.Fatal("wrong noise key accepted")
	}
	old := proto.Clone(proof).(*whalereinv1.HostReady)
	old.RouteSignedAtUnixMs = now.Add(-time.Hour).UnixMilli()
	if err := base.Attach(context.Background(), "host", old); err == nil {
		t.Fatal("stale signature accepted")
	}
	disabled := enrollment
	disabledAt := now
	disabled.DisabledAt = &disabledAt
	base.Enrollments = enrollmentFake{enrollment: disabled}
	if err := base.Attach(context.Background(), "host", proof); err == nil {
		t.Fatal("disabled enrollment attached")
	}
	base.Enrollments = enrollmentFake{err: errors.New("missing")}
	if err := base.Attach(context.Background(), "host", proof); err == nil {
		t.Fatal("missing enrollment attached")
	}
}

func TestAttachIgnoresOldHostsWithoutAProof(t *testing.T) {
	service := &Service{Control: nil}
	if err := service.Attach(context.Background(), "host", &whalereinv1.HostReady{HostId: "host"}); err != nil {
		t.Fatal(err)
	}
}

func TestAttachValidationBranches(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	proof := readyProof(private, noise, now)
	if err := service.Attach(context.Background(), "other", proof); err == nil {
		t.Fatal("host identity mismatch accepted")
	}
	empty := proto.Clone(proof).(*whalereinv1.HostReady)
	empty.RouteService = ""
	if err := service.Attach(context.Background(), "host", empty); err == nil {
		t.Fatal("empty service accepted")
	}
	bad := proto.Clone(proof).(*whalereinv1.HostReady)
	bad.RouteSignature = make([]byte, ed25519.SignatureSize)
	if err := service.Attach(context.Background(), "host", bad); err == nil {
		t.Fatal("invalid signature accepted")
	}
	if err := service.Attach(context.Background(), "host", &whalereinv1.HostReady{HostId: "host"}); err != nil {
		t.Fatalf("no-proof host: %v", err)
	}
	service.Enrollments = nil
	if err := service.Attach(context.Background(), "host", proof); err == nil {
		t.Fatal("missing enrollment reader accepted")
	}
	service.Enrollments = enrollmentFake{enrollment: enrollment}
	service.NodeID = "other"
	if err := service.Attach(context.Background(), "host", proof); err == nil {
		t.Fatal("wrong serving node accepted")
	}
}

func TestAttachRetriesOnceAfterATransientFailure(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	attempts := 0
	client, _ := syncControlFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		attempts++
		if attempts == 1 {
			return nil, http.StatusServiceUnavailable
		}
		return committedRouteResponder(request)
	})
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err != nil {
		t.Fatal(err)
	}
	if attempts != 2 {
		t.Fatalf("attach attempts = %d", attempts)
	}
}

func TestAttachReportsTheOriginalFailureWhenTheRetryAlsoFails(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	attempts := 0
	client, _ := syncControlFixture(t, func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		attempts++
		return nil, http.StatusServiceUnavailable
	})
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err == nil {
		t.Fatal("attach failure was swallowed")
	}
	if attempts != 2 {
		t.Fatalf("attach attempts = %d, want 2", attempts)
	}
}

func TestCloseForwardsTheExactOpenTuple(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, cloud := syncControlFixture(t, nil)
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	proof := readyProof(private, noise, now)
	markClosing(proof, private)
	if err := service.Close(context.Background(), "host", proof); err != nil {
		t.Fatal(err)
	}
	closeMessage := cloud.events(accesssync.KindHostRouteClose)[0].GetPayload().GetHostRouteClose()
	if closeMessage.GetGeneration() != 3 || closeMessage.GetNodeId() != "node-a" || closeMessage.GetIncarnation() != "inc-1" {
		t.Fatalf("forwarded close = %#v", closeMessage)
	}
	if err := service.Close(context.Background(), "other", proof); err == nil {
		t.Fatal("close for another Host accepted")
	}
}

func TestCloseValidationBranches(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	proof := readyProof(private, noise, now)
	markClosing(proof, private)
	if err := (&Service{}).Close(context.Background(), "host", proof); err != nil {
		t.Fatalf("no control: %v", err)
	}
	missing := proto.Clone(proof).(*whalereinv1.HostReady)
	missing.RouteGeneration = 0
	if err := service.Close(context.Background(), "host", missing); err != nil {
		t.Fatalf("no generation: %v", err)
	}
	service.Enrollments = nil
	if err := service.Close(context.Background(), "host", proof); err == nil {
		t.Fatal("nil enrollment reader closed")
	}
	service.Enrollments = enrollmentFake{err: errors.New("missing")}
	if err := service.Close(context.Background(), "host", proof); err == nil {
		t.Fatal("missing enrollment closed")
	}
	service.Enrollments = enrollmentFake{enrollment: enrollment}
	wrong := proto.Clone(proof).(*whalereinv1.HostReady)
	wrong.IdentityPqPublicKey = make([]byte, 32)
	if err := service.Close(context.Background(), "host", wrong); err == nil {
		t.Fatal("wrong key closed")
	}
	bad := proto.Clone(proof).(*whalereinv1.HostReady)
	bad.RouteSignature = make([]byte, ed25519.SignatureSize)
	if err := service.Close(context.Background(), "host", bad); err == nil {
		t.Fatal("invalid signature closed")
	}
}

func TestRouteAttemptsAreObserved(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	var observations []string
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
		Observe: func(operation string, ok bool) {
			observations = append(observations, fmt.Sprintf("%s:%t", operation, ok))
		},
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err != nil {
		t.Fatal(err)
	}
	proof := readyProof(private, noise, now)
	markClosing(proof, private)
	if err := service.Close(context.Background(), "host", proof); err != nil {
		t.Fatal(err)
	}
	if strings.Join(observations, ",") != "attach:true,close:true" {
		t.Fatalf("observations = %v", observations)
	}
}

func TestCloseQueuesAndReconcilesThroughInventory(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	failClose := true
	inventoryCalls := 0
	var inventory *whalereinv1.NodeInventory
	closeAttempts := 0
	client, _ := syncControlFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		for _, event := range request.GetEvents() {
			if event.GetKind() == accesssync.KindHostRouteClose {
				closeAttempts++
				if failClose {
					return nil, http.StatusServiceUnavailable
				}
			}
		}
		return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			switch event.GetKind() {
			case accesssync.KindHostRouteClose:
				return routeCloseEvent(event, whalereinv1.RouteOutcome_ROUTE_COMMITTED)
			case accesssync.KindRouteInventory:
				inventoryCalls++
				inventory = event.GetPayload().GetRouteInventory()
				return &whalereinv1.NodeSyncEventResult{
					EventId: event.GetEventId(), Status: accesssync.EventResultApplied,
					Receipt: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_RouteInventoryAck{
						RouteInventoryAck: &whalereinv1.NodeInventoryAck{InventorySequence: 1},
					}},
				}
			default:
				return nil
			}
		}), 0
	})
	pending := &pendingFake{}
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }, Pending: pending}
	ready := readyProof(private, noise, now)
	markClosing(ready, private)
	if err := service.Close(context.Background(), "host", ready); err == nil {
		t.Fatal("close unexpectedly succeeded")
	}
	if len(pending.routes) != 1 || pending.routes[0].Kind != store.PendingClose {
		t.Fatalf("pending close = %#v", pending.routes)
	}
	if inventory != nil {
		t.Fatal("inventory was sent before close failed")
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if inventory == nil || len(inventory.GetRoutes()) != 1 {
		t.Fatalf("inventory = %#v", inventory)
	}
	route := inventory.GetRoutes()[0]
	if route.GetHostId() != "host" || route.GetGeneration() != 3 || route.GetState() != whalereinv1.RouteState_ROUTE_CLOSED {
		t.Fatalf("inventoried route = %#v", route)
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if inventoryCalls != 1 {
		t.Fatalf("reconcile resent a cleared inventory: %d calls", inventoryCalls)
	}
}

func TestReconcileHandlesEmptyAndFailedInventory(t *testing.T) {
	if err := (&Service{}).Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return nil, http.StatusServiceUnavailable
	})
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	ready := readyProof(private, noise, now)
	markClosing(ready, private)
	if err := service.Close(context.Background(), "host", ready); err == nil {
		t.Fatal("close unexpectedly succeeded")
	}
	if err := service.Reconcile(context.Background()); err == nil {
		t.Fatal("inventory failure was not reported")
	}
	service.mu.Lock()
	queued := len(service.pending)
	service.mu.Unlock()
	if queued != 1 {
		t.Fatalf("pending after failed inventory = %d", queued)
	}
}

func TestReconcileLoopStopsWithContext(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	(&Service{}).ReconcileLoop(ctx, time.Millisecond)
}

func TestAttachQueuesAndRetriesAfterCentralRecovery(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	failAttach := true
	attachCalls := 0
	client, cloud := syncControlFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		attachCalls++
		if failAttach {
			return nil, http.StatusServiceUnavailable
		}
		return committedRouteResponder(request)
	})
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err == nil {
		t.Fatal("attach unexpectedly succeeded")
	}
	sent := attachCalls
	failAttach = false
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if attachCalls != sent+1 {
		t.Fatalf("attach retries = %d, want %d", attachCalls, sent+1)
	}
	if cloud.count(accesssync.KindRouteInventory) != 0 {
		t.Fatal("a pending attach was reconciled through inventory")
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if attachCalls != sent+1 {
		t.Fatal("reconcile retried a cleared attach")
	}
}

type pendingFake struct {
	routes  []store.PendingRoute
	deleted []uint64
}

func (p *pendingFake) SavePendingRoute(_ context.Context, route store.PendingRoute) error {
	p.routes = append(p.routes, route)
	return nil
}
func (p *pendingFake) DeletePendingRoute(_ context.Context, hostID string, generation uint64) error {
	p.deleted = append(p.deleted, generation)
	kept := p.routes[:0]
	for _, route := range p.routes {
		if route.HostID == hostID && route.Generation <= generation {
			continue
		}
		kept = append(kept, route)
	}
	p.routes = kept
	return nil
}
func (p *pendingFake) ListPendingRoutes(context.Context) ([]store.PendingRoute, error) {
	return append([]store.PendingRoute(nil), p.routes...), nil
}

func TestPendingOperationsSurviveRestoreAndRetry(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	fail := true
	client, _ := syncControlFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		if fail {
			return nil, http.StatusServiceUnavailable
		}
		return committedRouteResponder(request)
	})
	pending := &pendingFake{}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }, Pending: pending,
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err == nil {
		t.Fatal("attach unexpectedly succeeded")
	}
	if len(pending.routes) != 1 || pending.routes[0].Kind != store.PendingAttach {
		t.Fatalf("pending attach = %#v", pending.routes)
	}
	restored := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }, Pending: pending,
	}
	if err := restored.Restore(context.Background()); err != nil {
		t.Fatal(err)
	}
	fail = false
	if err := restored.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(pending.routes) != 0 || len(pending.deleted) != 1 {
		t.Fatalf("restored retry did not clear: %#v %#v", pending.routes, pending.deleted)
	}
}

func TestPendingCountReportsBothQueues(t *testing.T) {
	var empty *Service
	if empty.PendingCount() != 0 {
		t.Fatal("nil service reported pending work")
	}
	service := &Service{
		pending:         map[string]*whalereinv1.HostRoute{"h1": {HostId: "h1"}},
		pendingAttaches: map[string]*whalereinv1.HostRouteAttach{"h2": {HostId: "h2"}},
	}
	if service.PendingCount() != 2 {
		t.Fatalf("pending count = %d", service.PendingCount())
	}
}

func TestSuccessfulCloseClearsAnEarlierPendingRetry(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	pending := &pendingFake{routes: []store.PendingRoute{{
		HostID: "host", Kind: store.PendingClose, Generation: 3, Payload: []byte("close"),
	}}}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }, Pending: pending,
		pending:         map[string]*whalereinv1.HostRoute{"host": {HostId: "host", Generation: 3}},
		pendingAttaches: map[string]*whalereinv1.HostRouteAttach{"host": {HostId: "host", Generation: 3}},
	}
	ready := readyProof(private, noise, now)
	markClosing(ready, private)
	if err := service.Close(context.Background(), "host", ready); err != nil {
		t.Fatal(err)
	}
	if service.PendingCount() != 0 || len(pending.routes) != 0 {
		t.Fatalf("pending remained: count=%d store=%#v", service.PendingCount(), pending.routes)
	}
}

func TestOpenRouteIsRememberedAndRemovedOnClose(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err != nil {
		t.Fatal(err)
	}
	route, ok := service.Route("host")
	if !ok || route.GetGeneration() != 3 || route.GetState() != whalereinv1.RouteState_ROUTE_OPEN {
		t.Fatalf("open route = %#v %v", route, ok)
	}
	ready := readyProof(private, noise, now)
	markClosing(ready, private)
	if err := service.Close(context.Background(), "host", ready); err != nil {
		t.Fatal(err)
	}
	service.rememberRoute(&whalereinv1.HostRouteAttach{HostId: "host", Generation: 3})
	if _, ok := service.Route("host"); ok {
		t.Fatal("closed route remained open")
	}
}

func TestStandaloneHostSummaryUsesPinnedKeyAndServerClock(t *testing.T) {
	signing, private, noise, _ := fixture(t)
	receivedAt := time.Now().UTC()
	hostTime := receivedAt.Add(-5 * time.Minute)
	proof := &whalereinv1.HostReady{
		HostId: "host", AuthorityId: "authority", DisplayName: "Test Studio",
		AgentCount: 2, ConnectedClients: 1, SummaryAtUnixMs: hostTime.UnixMilli(),
		IdentityEd25519PublicKey: signing, IdentityPqPublicKey: noise, RouteSignedAtUnixMs: hostTime.UnixMilli(),
	}
	signature := testfixture.Sign(private, []byte(routeproof.Canonical("", "", "host", "", "", "", 0, noise, hostTime, readySummary(proof))))
	proof.RouteSignature = signature[:ed25519.SignatureSize]
	proof.RoutePqSignature = signature[ed25519.SignatureSize:]
	saved := false
	service := &Service{
		StandaloneKey: func(context.Context, string) ([]byte, error) { return identity.PublicKey(signing, noise), nil },
		Summary: func(_ context.Context, hostID string, generation uint64, summary routeproof.Summary, observedAt time.Time) (bool, error) {
			saved = true
			if hostID != "host" || generation != 0 || observedAt != receivedAt ||
				summary.AgentCount != 2 || summary.ConnectedClients != 1 || summary.AtUnixMs != hostTime.UnixMilli() {
				t.Fatalf("verified summary = %#v at %v", summary, observedAt)
			}
			return true, nil
		},
		Now: func() time.Time { return receivedAt },
	}
	wrongScope := proto.Clone(proof).(*whalereinv1.HostReady)
	wrongScope.RouteGeneration++
	if err := service.Attach(context.Background(), "host", wrongScope); err == nil || saved {
		t.Fatal("managed generation reached the standalone directory")
	}
	service.StandaloneKey = func(context.Context, string) ([]byte, error) { return nil, store.ErrNotFound }
	if err := service.Attach(context.Background(), "host", proof); !errors.Is(err, store.ErrNotFound) || saved {
		t.Fatalf("unavailable pinned key reached the directory: %v", err)
	}
	service.StandaloneKey = func(context.Context, string) ([]byte, error) { return identity.PublicKey(signing, noise), nil }
	tampered := proto.Clone(proof).(*whalereinv1.HostReady)
	tampered.AgentCount++
	if err := service.Attach(context.Background(), "host", tampered); err == nil || saved {
		t.Fatal("unsigned count change reached the directory")
	}
	if err := service.Attach(context.Background(), "host", proof); err != nil || !saved {
		t.Fatalf("clock-skewed signed summary was not saved: %v", err)
	}
}

func TestReconcileDiscardsExpiredOrRefusedHostSummaries(t *testing.T) {
	now := time.Now().UTC()
	requests := 0
	client, _ := syncControlFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			requests++
			if event.GetKind() != accesssync.KindHostRouteAttach {
				t.Errorf("unexpected event kind %s", event.GetKind())
			}
			return routeAttachEvent(event, whalereinv1.RouteOutcome_ROUTE_STALE)
		}), 0
	})
	service := &Service{
		Control: client, Now: func() time.Time { return now },
		pendingAttaches: map[string]*whalereinv1.HostRouteAttach{
			"expired": {HostId: "expired", Generation: 1, SummaryReceivedAtUnixMs: now.Add(-time.Minute).UnixMilli()},
			"refused": {HostId: "refused", Generation: 1, SummaryReceivedAtUnixMs: now.UnixMilli()},
		},
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if requests != 1 || service.PendingCount() != 0 {
		t.Fatalf("requests=%d pending=%d", requests, service.PendingCount())
	}
	if _, ok := service.Route("refused"); ok {
		t.Fatal("refused route became spendable")
	}
}

func TestRefusedAttachIsNeverQueuedAndDoesNotReplaceNewerRoute(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client, cloud := syncControlFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			if event.GetKind() != accesssync.KindHostRouteAttach {
				t.Errorf("definite refusal triggered %s", event.GetKind())
			}
			return routeAttachEvent(event, whalereinv1.RouteOutcome_ROUTE_STALE)
		}), 0
	})
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	unavailable := errors.New("directory write failed")
	service.Summary = func(context.Context, string, uint64, routeproof.Summary, time.Time) (bool, error) {
		return false, unavailable
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); !errors.Is(err, unavailable) {
		t.Fatalf("attach result after directory write failure = %v", err)
	}
	service.Summary = nil
	service.rememberRoute(&whalereinv1.HostRouteAttach{HostId: "host", Generation: 4})
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); !errors.Is(err, ErrRouteAttachRefused) {
		t.Fatalf("attach failure = %v", err)
	}
	service.rememberRoute(&whalereinv1.HostRouteAttach{HostId: "host", Generation: 3})
	service.clearClosed("host", 3)
	route, ok := service.Route("host")
	if service.PendingCount() != 0 || !ok || route.GetGeneration() != 4 {
		t.Fatalf("older result changed route (generation %d, pending %d)", route.GetGeneration(), service.PendingCount())
	}
	if cloud.count(accesssync.KindHostRouteAttach) != 1 {
		t.Fatalf("attach events = %d, want 1", cloud.count(accesssync.KindHostRouteAttach))
	}
}

func TestQueueCoalescesLatestSummaryAndKeepsItsGenerationFence(t *testing.T) {
	now := time.Now().UTC().UnixMilli()
	data := &pendingFake{}
	service := &Service{Pending: data}
	older := &whalereinv1.HostRouteAttach{HostId: "host", Generation: 2, SummaryAtUnixMs: now}
	latest := &whalereinv1.HostRouteAttach{HostId: "host", Generation: 2, SummaryAtUnixMs: now + 1}
	service.queueAttach(latest)
	service.queueAttach(older)
	service.clearAttached(older)
	if service.PendingCount() != 1 || len(data.routes) != 1 {
		t.Fatalf("newest queued observation was lost: count=%d, durable=%d", service.PendingCount(), len(data.routes))
	}
	service.pending = map[string]*whalereinv1.HostRoute{"host": {HostId: "host", Generation: 3}}
	service.queueAttach(&whalereinv1.HostRouteAttach{HostId: "host", Generation: 3, SummaryAtUnixMs: now + 2})
	if len(data.routes) != 1 {
		t.Fatal("an attach was queued against a terminal generation")
	}
}

func TestVerifyReadyAuthenticatesTheAnnouncedIdentity(t *testing.T) {
	_, private, pq, enrollment := fixture(t)
	now := time.Now().UTC()
	client, _ := syncControlFixture(t, nil)
	for _, tc := range []struct {
		name   string
		change func(*Service, *whalereinv1.HostReady)
		want   string
	}{
		{"managed", func(*Service, *whalereinv1.HostReady) {}, ""},
		{"closing", func(_ *Service, r *whalereinv1.HostReady) { markClosing(r, private) }, ""},
		{"foreign host", func(_ *Service, r *whalereinv1.HostReady) { r.HostId = "other" }, "host identity changed"},
		{"publication time", func(_ *Service, r *whalereinv1.HostReady) { r.ConnectedAtUnixMs++ }, "publication time differs"},
		{"expired proof", func(s *Service, _ *whalereinv1.HostReady) {
			s.Now = func() time.Time { return now.Add(3 * time.Minute) }
		}, "clock window"},
		{"standalone scope", func(s *Service, _ *whalereinv1.HostReady) { s.Control = nil }, "invalid standalone readiness scope"},
		{"missing enrollment store", func(s *Service, _ *whalereinv1.HostReady) { s.Enrollments = nil }, "incomplete managed readiness"},
		{"enrollment lookup failed", func(s *Service, _ *whalereinv1.HostReady) {
			s.Enrollments = enrollmentFake{err: errors.New("lookup failed")}
		}, "lookup failed"},
		{"enrollment key differs", func(s *Service, _ *whalereinv1.HostReady) {
			other := enrollment
			other.HostPqPublicKey = testfixture.PQKey([]byte("other enrollment"))
			s.Enrollments = enrollmentFake{enrollment: other}
		}, "do not match an active enrollment"},
		{"invalid PQ signature", func(_ *Service, r *whalereinv1.HostReady) { r.RoutePqSignature[0] ^= 1 }, "proof is invalid"},
		{"standalone", func(s *Service, r *whalereinv1.HostReady) {
			s.Control = nil
			r.RouteGeneration, r.RouteChallenge, r.RouteService, r.RouteEnvironment = 0, "", "", ""
			message := routeproof.Canonical("", "", "host", "", "", "", 0, pq, now, readySummary(r))
			signature := testfixture.Sign(private, []byte(message))
			r.RouteSignature, r.RoutePqSignature = signature[:ed25519.SignatureSize], signature[ed25519.SignatureSize:]
		}, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
				NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
			ready := readyProof(private, pq, now)
			ready.ConnectedAtUnixMs = ready.RouteSignedAtUnixMs
			tc.change(service, ready)
			err := service.VerifyReady(context.Background(), "host", ready)
			if tc.want == "" && err != nil || tc.want != "" && (err == nil || !strings.Contains(err.Error(), tc.want)) {
				t.Fatalf("VerifyReady error = %v, want %q", err, tc.want)
			}
		})
	}
}
