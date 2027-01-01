package route

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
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

type fakeControl struct {
	attaches    []*whalereinv1.HostRouteAttach
	closes      []*whalereinv1.HostRouteClose
	inventories []*whalereinv1.NodeInventory
	registers   int
	onAttach    func(*whalereinv1.HostRouteAttach) error
	onClose     func(*whalereinv1.HostRouteClose) error
	onInventory func(*whalereinv1.NodeInventory) (*whalereinv1.NodeInventoryAck, error)
	onRegister  func() error
}

func (f *fakeControl) Attach(_ context.Context, req *whalereinv1.HostRouteAttach) error {
	f.attaches = append(f.attaches, proto.Clone(req).(*whalereinv1.HostRouteAttach))
	if f.onAttach != nil {
		return f.onAttach(req)
	}
	return nil
}

func (f *fakeControl) Close(_ context.Context, req *whalereinv1.HostRouteClose) error {
	f.closes = append(f.closes, proto.Clone(req).(*whalereinv1.HostRouteClose))
	if f.onClose != nil {
		return f.onClose(req)
	}
	return nil
}

func (f *fakeControl) Inventory(_ context.Context, nodeID, incarnation string, routes []*whalereinv1.HostRoute) (*whalereinv1.NodeInventoryAck, error) {
	inv := &whalereinv1.NodeInventory{NodeId: nodeID, Incarnation: incarnation, Routes: routes}
	f.inventories = append(f.inventories, inv)
	if f.onInventory != nil {
		return f.onInventory(inv)
	}
	return &whalereinv1.NodeInventoryAck{InventorySequence: 1}, nil
}

func (f *fakeControl) Register(context.Context) error {
	f.registers++
	if f.onRegister != nil {
		return f.onRegister()
	}
	return nil
}

func TestAttachVerifiesAndForwardsTheExactTuple(t *testing.T) {
	signing, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client := &fakeControl{}
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err != nil {
		t.Fatal(err)
	}
	attach := client.attaches[0]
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
	client := &fakeControl{}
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
	client := &fakeControl{}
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
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attempts++
			if attempts == 1 {
				return errors.New("unavailable")
			}
			return nil
		},
	}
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
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attempts++
			return errors.New("unavailable")
		},
	}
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
	client := &fakeControl{}
	service := &Service{Enrollments: enrollmentFake{enrollment: enrollment}, Control: client, NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }}
	proof := readyProof(private, noise, now)
	markClosing(proof, private)
	if err := service.Close(context.Background(), "host", proof); err != nil {
		t.Fatal(err)
	}
	closeMessage := client.closes[0]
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
	client := &fakeControl{}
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
	client := &fakeControl{}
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
	client := &fakeControl{
		onClose: func(*whalereinv1.HostRouteClose) error {
			closeAttempts++
			if failClose {
				return errors.New("unavailable")
			}
			return nil
		},
		onInventory: func(inv *whalereinv1.NodeInventory) (*whalereinv1.NodeInventoryAck, error) {
			inventoryCalls++
			inventory = inv
			return &whalereinv1.NodeInventoryAck{InventorySequence: 1}, nil
		},
	}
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

func pendingPayload(t *testing.T, message proto.Message) []byte {
	t.Helper()
	raw, err := protojson.Marshal(message)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

// A queued attach for generation G must not be retried after the Host closed
// the same generation. Otherwise a failed Close can re-open the route while
// the Host is already gone, and the pending state disagrees with the durable
// close row (which upserts the same Host key). The attach starts in the durable
// queue and is restored through the real restart path.
func TestFailedCloseSupersedesQueuedAttachForSameGeneration(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	attachCalls := 0
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attachCalls++
			return nil
		},
		onClose: func(*whalereinv1.HostRouteClose) error {
			return errors.New("available")
		},
	}
	pending := &pendingFake{routes: []store.PendingRoute{{
		HostID: "host", Kind: store.PendingAttach, Generation: 3,
		Payload: pendingPayload(t, &whalereinv1.HostRouteAttach{
			HostId: "host", WorkspaceId: "workspace", NodeId: "node-a", Incarnation: "inc-1",
			Generation: 3, SummaryReceivedAtUnixMs: now.UnixMilli(),
		}),
	}}}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
		Pending: pending,
	}
	if err := service.Restore(context.Background()); err != nil {
		t.Fatal(err)
	}
	ready := readyProof(private, noise, now)
	markClosing(ready, private)
	if err := service.Close(context.Background(), "host", ready); err == nil {
		t.Fatal("close unexpectedly succeeded")
	}
	if count := service.PendingCount(); count != 1 {
		t.Fatalf("pending work after failed close = %d, want only the queued close", count)
	}
	if len(pending.routes) != 1 || pending.routes[0].Kind != store.PendingClose || pending.routes[0].Generation != 3 {
		t.Fatalf("durable pending after failed close = %#v, want close generation 3", pending.routes)
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if attachCalls != 0 {
		t.Fatalf("stale attach was retried after the Host closed: %d calls", attachCalls)
	}
	if len(client.inventories) != 1 || len(client.inventories[0].GetRoutes()) != 1 {
		t.Fatalf("inventory after failed close = %#v", client.inventories)
	}
	route := client.inventories[0].GetRoutes()[0]
	if route.GetGeneration() != 3 || route.GetState() != whalereinv1.RouteState_ROUTE_CLOSED {
		t.Fatalf("inventoried route = %#v", route)
	}
}

// A newer queued attach must supersede an older durable close both in memory
// and in the one-row-per-Host pending store, so Reconcile never replays the
// stale terminal route and a restart loads only the attach.
func TestQueuedAttachSupersedesOlderDurableClose(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	failAttach := true
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			if failAttach {
				return errors.New("unavailable")
			}
			return nil
		},
	}
	pending := &pendingFake{routes: []store.PendingRoute{{
		HostID: "host", Kind: store.PendingClose, Generation: 2,
		Payload: pendingPayload(t, &whalereinv1.HostRoute{
			HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 2,
			State: whalereinv1.RouteState_ROUTE_CLOSED, UpdatedAtUnixMs: now.UnixMilli(),
		}),
	}}}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }, Pending: pending,
	}
	if err := service.Restore(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err == nil {
		t.Fatal("attach unexpectedly succeeded")
	}
	if count := service.PendingCount(); count != 1 {
		t.Fatalf("pending work after attach superseded close = %d, want only the attach", count)
	}
	if len(pending.routes) != 1 || pending.routes[0].Kind != store.PendingAttach || pending.routes[0].Generation != 3 {
		t.Fatalf("durable pending after attach = %#v, want attach generation 3", pending.routes)
	}

	failAttach = false
	restored := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now }, Pending: pending,
	}
	if err := restored.Restore(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := restored.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(client.inventories) != 0 {
		t.Fatalf("stale close was replayed through inventory: %#v", client.inventories)
	}
	if len(client.attaches) == 0 {
		t.Fatal("restored attach was not retried")
	}
	last := client.attaches[len(client.attaches)-1]
	if last.GetGeneration() != 3 {
		t.Fatalf("restored attach generation = %d, want 3", last.GetGeneration())
	}
	if len(pending.routes) != 0 || restored.PendingCount() != 0 {
		t.Fatalf("pending remained after restored attach: count=%d durable=%#v", restored.PendingCount(), pending.routes)
	}
}

func TestReconcileHandlesEmptyAndFailedInventory(t *testing.T) {
	if err := (&Service{}).Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client := &fakeControl{
		onClose: func(*whalereinv1.HostRouteClose) error { return errors.New("unavailable") },
		onInventory: func(*whalereinv1.NodeInventory) (*whalereinv1.NodeInventoryAck, error) {
			return nil, errors.New("unavailable")
		},
	}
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
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attachCalls++
			if failAttach {
				return errors.New("unavailable")
			}
			return nil
		},
	}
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
	if len(client.inventories) != 0 {
		t.Fatal("a pending attach was reconciled through inventory")
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if attachCalls != sent+1 {
		t.Fatal("reconcile retried a cleared attach")
	}
}

func TestReconcileAttachedCallbackRetriesUntilReadinessIsRecorded(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	failAttach := true
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			if failAttach {
				return errors.New("unavailable")
			}
			return nil
		},
	}
	callbacks := 0
	var callbackErr error
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
		OnAttached: func(_ context.Context, hostID string) error {
			if hostID != "host" {
				t.Fatalf("attached callback host = %q", hostID)
			}
			callbacks++
			return callbackErr
		},
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err == nil {
		t.Fatal("attach unexpectedly succeeded")
	}
	if callbacks != 0 {
		t.Fatalf("attached callback ran before the queued attach succeeded: %d", callbacks)
	}

	// A readiness-write failure must keep the queued attach so the idempotent
	// attach and the readiness callback are retried together.
	failAttach = false
	callbackErr = errors.New("mark enrollment ready failed")
	if err := service.Reconcile(context.Background()); err == nil {
		t.Fatal("reconcile hid a readiness callback failure")
	}
	if callbacks != 1 || service.PendingCount() != 1 {
		t.Fatalf("after callback failure: callbacks=%d pending=%d, want 1/1", callbacks, service.PendingCount())
	}

	callbackErr = nil
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatalf("reconcile after readiness recovers: %v", err)
	}
	if callbacks != 2 || service.PendingCount() != 0 {
		t.Fatalf("after callback recovery: callbacks=%d pending=%d, want 2/0", callbacks, service.PendingCount())
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatalf("idle reconcile: %v", err)
	}
	if callbacks != 2 {
		t.Fatalf("idle reconcile repeated the attached callback: %d", callbacks)
	}
}

type pendingFake struct {
	routes  []store.PendingRoute
	deleted []uint64
}

func (p *pendingFake) SavePendingRoute(_ context.Context, route store.PendingRoute) error {
	// Mirror the durable store's one-row-per-Host upsert so a superseding
	// attach/close is visible in the persisted state the restart path loads.
	replaced := false
	for index := range p.routes {
		if p.routes[index].HostID == route.HostID {
			p.routes[index] = route
			replaced = true
			break
		}
	}
	if !replaced {
		p.routes = append(p.routes, route)
	}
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
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			if fail {
				return errors.New("unavailable")
			}
			return nil
		},
	}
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
	client := &fakeControl{}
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
	client := &fakeControl{}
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
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			requests++
			return ErrRouteAttachRefused
		},
	}
	service := &Service{
		Control: client, Now: func() time.Time { return now },
		pendingAttaches: map[string]*whalereinv1.HostRouteAttach{
			"expired": {HostId: "expired", Generation: 1, SummaryReceivedAtUnixMs: now.Add(-time.Minute - time.Second).UnixMilli()},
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
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			return ErrRouteAttachRefused
		},
	}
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
	if len(client.attaches) != 1 {
		t.Fatalf("attach events = %d, want 1", len(client.attaches))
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
	client := &fakeControl{}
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
