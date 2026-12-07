package line

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/broker"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/policy"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeStore struct {
	mu           sync.Mutex
	grants       []store.AdmissionGrant
	deviceGrants map[string][]store.AdmissionGrant
	grantFor     map[string]store.AdmissionGrant
	listErr      error
	deviceErr    error
	grantErr     error
}

// setListErr synchronizes updates with policy reads on the manager goroutine.
func (f *fakeStore) setListErr(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.listErr = err
}

func (f *fakeStore) ListAdmissionGrants(context.Context) ([]store.AdmissionGrant, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.listErr != nil {
		return nil, f.listErr
	}
	return f.grants, nil
}

func (f *fakeStore) ListDeviceGrants(_ context.Context, deviceID string) ([]store.AdmissionGrant, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.deviceErr != nil {
		return nil, f.deviceErr
	}
	return f.deviceGrants[deviceID], nil
}

func (f *fakeStore) AdmissionGrantFor(_ context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.grantErr != nil {
		return store.AdmissionGrant{}, f.grantErr
	}
	grant, ok := f.grantFor[hostID+"|"+deviceID]
	if !ok {
		return store.AdmissionGrant{}, store.ErrNotFound
	}
	return grant, nil
}

type fakeApplier struct {
	mu    sync.Mutex
	err   error
	calls []string
}

func (f *fakeApplier) Allow(_ context.Context, hostID, deviceID string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, hostID+"|"+deviceID)
	return f.err
}

// recorded returns the admission calls observed so far. Projection can run on
// its own goroutine, so the caller never reads the slice directly.
func (f *fakeApplier) recorded() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.calls...)
}

type recordedRequest struct {
	id     string
	op     string
	fields []string
}

func parseRequest(t *testing.T, payload []byte) recordedRequest {
	t.Helper()
	lines := strings.Split(strings.TrimSpace(string(payload)), "\n")
	if len(lines) < 3 || lines[0] != "whalerein/1" {
		t.Fatalf("control payload = %q", payload)
	}
	request := recordedRequest{}
	for _, line := range lines[1:] {
		key, value, ok := strings.Cut(line, " ")
		if !ok {
			request.fields = append(request.fields, line)
			continue
		}
		switch key {
		case "id":
			request.id = value
		case "op":
			request.op = value
		default:
			request.fields = append(request.fields, line)
		}
	}
	return request
}

// requestRecorder collects the control requests a test observed. The manager
// projects policy from its own goroutines, so every access is guarded.
type requestRecorder struct {
	mu       sync.Mutex
	requests []recordedRequest
}

func (r *requestRecorder) add(request recordedRequest) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.requests = append(r.requests, request)
}

func (r *requestRecorder) snapshot() []recordedRequest {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]recordedRequest(nil), r.requests...)
}

func (r *requestRecorder) from(index int) []recordedRequest {
	all := r.snapshot()
	if index < 0 || index > len(all) {
		return nil
	}
	return all[index:]
}

// newTestControl builds a real broker.Control whose publish function records
// each request and synthesizes the reply through the public reply topic.
func newTestControl(t *testing.T, respond func(request recordedRequest) (extra string, err error)) (*broker.Control, *requestRecorder) {
	t.Helper()
	var control *broker.Control
	requests := &requestRecorder{}
	publish := func(_ context.Context, topic string, payload []byte) error {
		if topic != broker.ControlRequestTopic {
			t.Fatalf("control topic = %q", topic)
		}
		request := parseRequest(t, payload)
		requests.add(request)
		extra, err := respond(request)
		if err != nil {
			return err
		}
		if (request.op == "snapshot" || request.op == "managed_snapshot") && !strings.Contains(extra, "epoch ") {
			extra = "epoch test-broker-epoch\n" + extra
		}
		reply := "whalerein/1\nid " + request.id + "\nok\n" + extra
		control.HandleMessage(broker.ControlReplyFilter, []byte(reply))
		return nil
	}
	var err error
	control, err = broker.NewControl(publish)
	if err != nil {
		t.Fatal(err)
	}
	return control, requests
}

func testPresence(t *testing.T) *broker.Presence {
	t.Helper()
	return broker.NewPresence(time.Minute, diagnostics.NewMetrics(), slog.New(slog.NewTextHandler(io.Discard, nil)))
}

func newTestManager(t *testing.T, store Store, control *broker.Control, applier Applier, presence *broker.Presence) *Manager {
	t.Helper()
	manager, err := New(Dependencies{
		Store: store, Control: control, Admission: applier, Presence: presence,
		Config:  Config{PolicyTTL: 10 * time.Second, Timeout: time.Second},
		Metrics: diagnostics.NewMetrics(),
		Masker:  diagnostics.NewMasker(),
		Logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		defer close(done)
		manager.RunPairingPolicy(ctx)
	}()
	t.Cleanup(func() {
		cancel()
		<-done
	})
	return manager
}

func TestNewRequiresDependenciesAndAppliesDefaults(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("expected missing dependency error")
	}
	control, _ := newTestControl(t, func(recordedRequest) (string, error) { return "", nil })
	manager, err := New(Dependencies{Store: &fakeStore{}, Control: control, Admission: &fakeApplier{}, Presence: testPresence(t)})
	if err != nil {
		t.Fatal(err)
	}
	if manager.cfg.PolicyTTL != 10*time.Second || manager.cfg.Timeout != 5*time.Second {
		t.Fatalf("defaults = %+v", manager.cfg)
	}
}

func TestReconcileAppliesSnapshotAndProjectsActiveDevicePolicy(t *testing.T) {
	presence := testPresence(t)
	fs := &fakeStore{
		grants: []store.AdmissionGrant{
			{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1},
			{HostID: "h2", DeviceID: "d2", Active: false, GrantGeneration: 1},
		},
	}
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return "seq 50\nclient whalerein-host-h1 host h1 - 1 0 connected 50 1000\n" +
				"client whalerein-device-d1 device - d1 2 1 connected 51 1001\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, fs, control, &fakeApplier{}, presence)
	if err := manager.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if !presence.Available() || !presence.IsHostOnline(context.Background(), "h1") {
		t.Fatal("snapshot was not applied to presence")
	}
	if len(requests.snapshot()) != 3 {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
	if requests.snapshot()[0].op != "snapshot" {
		t.Fatalf("first request = %+v", requests.snapshot()[0])
	}
	set := requests.snapshot()[1]
	if set.op != "set" {
		t.Fatalf("set request = %+v", set)
	}
	joined := strings.Join(set.fields, "\n")
	for _, want := range []string{
		"client whalerein-device-d1", "kind device", "device d1", "revision 1", "ttl 10000",
		"acl read 1 h1 whalerein/v1/h/h1/d/d1/event",
	} {
		if !strings.Contains(joined, want) {
			t.Fatalf("set request missing %q: %s", want, joined)
		}
	}
	ping := requests.snapshot()[2]
	if ping.op != "ping" || !strings.Contains(strings.Join(ping.fields, "\n"), "revision 1") {
		t.Fatalf("ping = %+v", ping)
	}
}

func TestReconcileProjectsOnlyConnectedDevicesAndFailsClosedElsewhere(t *testing.T) {
	snapshotWithDevice := func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return "seq 7\nclient whalerein-device-d1 device - d1 4 1 connected 7 1000\n", nil
		}
		return "", nil
	}
	fs := &fakeStore{grants: []store.AdmissionGrant{{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1}}}

	// No connected device: the active grant needs no live policy projection.
	control, requests := newTestControl(t, func(recordedRequest) (string, error) { return "", nil })
	manager := newTestManager(t, fs, control, &fakeApplier{}, testPresence(t))
	if err := manager.Reconcile(context.Background()); err != nil {
		t.Fatalf("idle reconcile: %v", err)
	}
	for _, request := range requests.snapshot() {
		if request.op == "set" {
			t.Fatalf("projected policy without a connection: %+v", request)
		}
	}

	// A connected device whose grant disappeared is cleared and kicked.
	staleControl, staleRequests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return "seq 8\nclient whalerein-device-d2 device - d2 5 1 connected 8 1000\n", nil
		}
		return "", nil
	})
	if err := newTestManager(t, fs, staleControl, &fakeApplier{}, testPresence(t)).Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	removed := false
	for _, request := range staleRequests.snapshot() {
		if request.op == "remove" && strings.Contains(strings.Join(request.fields, " "), "whalerein-device-d2") &&
			strings.Contains(strings.Join(request.fields, " "), "kick 1") {
			removed = true
		}
	}
	if !removed {
		t.Fatalf("stale connected device was not removed: %+v", staleRequests.snapshot())
	}

	// A device that disappears between snapshot and set is tolerated.
	notFound, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return snapshotWithDevice(request)
		}
		if request.op == "set" {
			return "", errors.New("broker control set: not_found")
		}
		return "", nil
	})
	if err := newTestManager(t, fs, notFound, &fakeApplier{}, testPresence(t)).Reconcile(context.Background()); err != nil {
		t.Fatalf("not-connected set should be tolerated: %v", err)
	}

	// Repeating reconcile at the same revision must not re-send the policy.
	cachedControl, cachedRequests := newTestControl(t, snapshotWithDevice)
	cached := newTestManager(t, fs, cachedControl, &fakeApplier{}, testPresence(t))
	if err := cached.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	before := len(cachedRequests.snapshot())
	if err := cached.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	sets := 0
	for _, request := range cachedRequests.from(before) {
		if request.op == "set" {
			sets++
		}
	}
	if sets != 0 {
		t.Fatalf("reconcile re-sent %d unchanged policies", sets)
	}

	snapshotFailure, _ := newTestControl(t, func(recordedRequest) (string, error) {
		return "", errors.New("snapshot down")
	})
	if err := newTestManager(t, fs, snapshotFailure, &fakeApplier{}, testPresence(t)).Reconcile(context.Background()); err == nil {
		t.Fatal("snapshot failure ignored")
	}

	fs.setListErr(errors.New("db down"))
	okControl, _ := newTestControl(t, snapshotWithDevice)
	if err := newTestManager(t, fs, okControl, &fakeApplier{}, testPresence(t)).Reconcile(context.Background()); err == nil {
		t.Fatal("grant listing failure ignored")
	}
	fs.setListErr(nil)

	setFailure, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return snapshotWithDevice(request)
		}
		if request.op == "set" {
			return "", errors.New("denied")
		}
		return "", nil
	})
	if err := newTestManager(t, fs, setFailure, &fakeApplier{}, testPresence(t)).Reconcile(context.Background()); err == nil {
		t.Fatal("set failure ignored")
	}

	pingFailure, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "ping" {
			return "", errors.New("ping down")
		}
		return snapshotWithDevice(request)
	})
	if err := newTestManager(t, fs, pingFailure, &fakeApplier{}, testPresence(t)).Reconcile(context.Background()); err == nil {
		t.Fatal("ping failure ignored")
	}
}

func TestApplyPairingAllowsAdmissionAndProjectsPolicy(t *testing.T) {
	applier := &fakeApplier{}
	fs := &fakeStore{deviceGrants: map[string][]store.AdmissionGrant{
		"d1": {{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 3}},
	}}
	control, requests := newTestControl(t, func(recordedRequest) (string, error) { return "", nil })
	manager := newTestManager(t, fs, control, applier, testPresence(t))
	if err := manager.ApplyPairing(context.Background(), "h1", "d1"); err != nil {
		t.Fatal(err)
	}
	if len(applier.recorded()) != 1 || applier.recorded()[0] != "h1|d1" {
		t.Fatalf("admission calls = %v", applier.recorded())
	}
	deadline := time.Now().Add(2 * time.Second)
	for len(requests.snapshot()) == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	if len(requests.snapshot()) != 1 || requests.snapshot()[0].op != "set" {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
	joined := strings.Join(requests.snapshot()[0].fields, "\n")
	if !strings.Contains(joined, "revision 3") || !strings.Contains(joined, "acl read 3 h1 whalerein/v1/h/h1/d/d1/event") {
		t.Fatalf("pairing policy = %s", joined)
	}
}

func TestApplyPairingToleratesNotConnectedAndSurfacesFailures(t *testing.T) {
	fs := &fakeStore{deviceGrants: map[string][]store.AdmissionGrant{
		"d1": {{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1}},
	}}
	notConnected, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "set" {
			return "", errors.New("client not connected")
		}
		return "", nil
	})
	if err := newTestManager(t, fs, notConnected, &fakeApplier{}, testPresence(t)).ApplyPairing(context.Background(), "h1", "d1"); err != nil {
		t.Fatalf("not-connected pairing should be tolerated: %v", err)
	}

	allowFailure := &fakeApplier{err: errors.New("admission down")}
	okControl, requests := newTestControl(t, func(recordedRequest) (string, error) { return "", nil })
	if err := newTestManager(t, fs, okControl, allowFailure, testPresence(t)).ApplyPairing(context.Background(), "h1", "d1"); err == nil {
		t.Fatal("admission failure ignored")
	}
	if len(requests.snapshot()) != 0 {
		t.Fatal("policy was projected after admission failure")
	}

	// Broker projection failures are best effort: the device receives the
	// committed policy when it authenticates, and reconcile retries later.
	dbDown := &fakeStore{deviceErr: errors.New("db down")}
	downManager := newTestManager(t, dbDown, okControl, &fakeApplier{}, testPresence(t))
	if err := downManager.ApplyPairing(context.Background(), "h1", "d1"); err != nil {
		t.Fatalf("background projection failure must not fail pairing: %v", err)
	}
	// Run the projection with a stable failing store. The enqueue above may
	// still be pending when fixture cancellation begins.
	downManager.applyDevicePolicy(context.Background(), "d1")

	setFailure, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "set" {
			return "", errors.New("denied")
		}
		return "", nil
	})
	if err := newTestManager(t, fs, setFailure, &fakeApplier{}, testPresence(t)).ApplyPairing(context.Background(), "h1", "d1"); err != nil {
		t.Fatalf("background set failure must not fail pairing: %v", err)
	}
}

func scopedGrant(hostID, deviceID string, grantGeneration, revocationGeneration, deviceRevocationGeneration uint64, connections ...store.ScopeConnection) store.ScopeGrant {
	return store.ScopeGrant{
		HostID: hostID, DeviceID: deviceID,
		GrantGeneration: grantGeneration, RevocationGeneration: revocationGeneration,
		DeviceRevocationGeneration: deviceRevocationGeneration,
		Connections:                connections,
	}
}

func freezeDevice(t *testing.T, presence *broker.Presence, deviceID string, refs ...store.ScopeConnection) {
	t.Helper()
	clients := make([]broker.SnapshotClient, 0, len(refs))
	for _, ref := range refs {
		clients = append(clients, broker.SnapshotClient{
			Kind: "device", DeviceID: deviceID, ClientID: ref.ClientID,
			ConnID: ref.Ref.ID, Epoch: ref.Ref.Epoch, State: "connected",
		})
	}
	presence.SetBrokerEpoch(refs[0].Ref.Epoch)
	presence.ApplySnapshot(clients, 1)
}

func TestRevokeGrantFencesFrozenGenerationAndClosesOnlyItsConnection(t *testing.T) {
	connection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	presence := testPresence(t)
	freezeDevice(t, presence, "d1", connection)
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 1\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, presence)
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 2, 4, 0, connection),
	}}
	receipt, err := manager.RevokeGrant(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	if len(requests.snapshot()) != 2 {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
	base := strings.Join(requests.snapshot()[0].fields, " ")
	if requests.snapshot()[0].op != "deny" || !strings.Contains(base, "generation 4194306") ||
		!strings.Contains(base, "kick 0") || strings.Contains(base, "conn ") {
		t.Fatalf("base deny = %+v", requests.snapshot()[0])
	}
	scoped := strings.Join(requests.snapshot()[1].fields, " ")
	if requests.snapshot()[1].op != "deny" || !strings.Contains(scoped, "conn 7") || !strings.Contains(scoped, "kick 1") {
		t.Fatalf("scoped deny = %+v", requests.snapshot()[1])
	}
	for _, request := range requests.snapshot() {
		if request.op == "kick" || strings.Contains(strings.Join(request.fields, " "), "username ") {
			t.Fatalf("authorization revocation used an unfenced username kick: %+v", request)
		}
	}
	if len(receipt.Applied) != 1 || receipt.Applied[0] != connection {
		t.Fatalf("receipt = %+v", receipt)
	}
	if receipt.Primary() == nil || *receipt.Primary() != connection.Ref {
		t.Fatalf("primary rejection = %+v", receipt.Primary())
	}
}

func TestRevokeGrantTreatsAnAbsentOrReplacedConnectionAsEnforced(t *testing.T) {
	connection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 0\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 2, 4, 0, connection),
	}}
	receipt, err := manager.RevokeGrant(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 || receipt.Primary() != nil {
		t.Fatalf("absent scope receipt = %+v", receipt)
	}
	// The generation fence is still installed even when the target vanished.
	if len(requests.snapshot()) == 0 || requests.snapshot()[0].op != "deny" {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
}

func TestScopedRevocationSkipsConnectionsFromAnotherBrokerEpoch(t *testing.T) {
	old := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-old", ID: 7}, ClientID: "whalerein-device-d1"}
	current := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-new", ID: 7}, ClientID: "whalerein-device-d1"}
	presence := testPresence(t)
	freezeDevice(t, presence, "d1", current)
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 1\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, presence)
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 2, 4, 0, old),
	}}
	receipt, err := manager.RevokeGrant(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	for _, request := range requests.snapshot() {
		if strings.Contains(strings.Join(request.fields, " "), "conn 7") {
			t.Fatalf("an old-epoch connection id was targeted: %+v", request)
		}
	}
	if !receipt.Absent {
		t.Fatalf("an old-epoch scope must be absent: %+v", receipt)
	}
}

func TestQueuedDeliveryFenceIsInstalledForAnAbsentConnection(t *testing.T) {
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 0\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 3, 2, 1),
	}}
	receipt, err := manager.RevokeGrant(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	if len(requests.snapshot()) != 1 || requests.snapshot()[0].op != "deny" {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
	fields := strings.Join(requests.snapshot()[0].fields, " ")
	if !strings.Contains(fields, "generation ") || !strings.Contains(fields, "kick 0") {
		t.Fatalf("queued delivery fence was not installed: %+v", requests.snapshot()[0])
	}
	if !receipt.Absent {
		t.Fatalf("an absent connection must count as enforced: %+v", receipt)
	}
}

func TestSameIDReplacementWithNewerAuthorityIsNotClosed(t *testing.T) {
	// The frozen connection id now belongs to a replacement whose policy has a
	// newer generation; the Broker reports no matching stale entry.
	connection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	presence := testPresence(t)
	freezeDevice(t, presence, "d1", connection)
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 0\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, presence)
	receipt, err := manager.RevokeGrant(context.Background(), store.RevocationScope{
		HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{scopedGrant("h1", "d1", 2, 4, 0, connection)},
	})
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent {
		t.Fatalf("the replacement was reported as closed: %+v", receipt)
	}
	for _, request := range requests.snapshot() {
		if request.op == "kick" || strings.Contains(strings.Join(request.fields, " "), "username ") {
			t.Fatalf("the replacement was closed by an unfenced kick: %+v", request)
		}
	}
}

func TestScopedRevocationIsIsolatedToTheFrozenHostAndDevice(t *testing.T) {
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 0\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 3, 0, 0),
	}}
	if _, err := manager.RevokeGrant(context.Background(), scope); err != nil {
		t.Fatal(err)
	}
	for _, request := range requests.snapshot() {
		fields := strings.Join(request.fields, " ")
		if !strings.Contains(fields, "device d1") || !strings.Contains(fields, "host h1") {
			t.Fatalf("scope leaked outside host/device: %+v", request)
		}
		if strings.Contains(fields, "h2") || strings.Contains(fields, "d2") || strings.Contains(fields, "username ") {
			t.Fatalf("revocation escaped its frozen scope: %+v", request)
		}
	}
}

func TestRevokeDeviceFencesEveryHostScopeThenClosesOnlyFrozenConnections(t *testing.T) {
	connection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 8}, ClientID: "whalerein-device-d1-send"}
	presence := testPresence(t)
	freezeDevice(t, presence, "d1", connection)
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 1\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, presence)
	scope := store.RevocationScope{DeviceID: "d1", DeviceWide: true, Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 5, 0, 0, connection),
		scopedGrant("h2", "d1", 6, 0, 0, connection),
	}}
	receipt, err := manager.RevokeDevice(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	deniedHosts := map[string]bool{}
	scopedKicks := 0
	for _, request := range requests.snapshot() {
		joined := strings.Join(request.fields, " ")
		if request.op != "deny" {
			t.Fatalf("unexpected operation = %+v", request)
		}
		if strings.Contains(joined, "username ") {
			t.Fatalf("device revocation used a username kick: %+v", request)
		}
		for _, hostID := range []string{"h1", "h2"} {
			if strings.Contains(joined, "host "+hostID) {
				deniedHosts[hostID] = true
			}
		}
		if strings.Contains(joined, "conn 8") && strings.Contains(joined, "kick 1") {
			scopedKicks++
		}
	}
	if !deniedHosts["h1"] || !deniedHosts["h2"] {
		t.Fatalf("denied hosts = %v", deniedHosts)
	}
	if scopedKicks != 2 {
		t.Fatalf("scoped connection denies = %d, want 2", scopedKicks)
	}
	if len(receipt.Applied) != 1 {
		t.Fatalf("receipt connections were duplicated: %+v", receipt.Applied)
	}
}

func TestRevokeDeviceSurfacesBrokerDenyFailures(t *testing.T) {
	denyFailure, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "", errors.New("deny failed")
		}
		return "", nil
	})
	scope := store.RevocationScope{DeviceID: "d1", DeviceWide: true, Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 1, 0, 0),
	}}
	if _, err := newTestManager(t, &fakeStore{}, denyFailure, &fakeApplier{}, testPresence(t)).RevokeDevice(context.Background(), scope); err == nil {
		t.Fatal("deny failure ignored")
	}
}

func TestScopedEnforcementFailureKeepsTheOperationRetryable(t *testing.T) {
	connection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	presence := testPresence(t)
	freezeDevice(t, presence, "d1", connection)
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 2, 4, 0, connection),
	}}
	failing, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "", errors.New("broker control timeout")
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, failing, &fakeApplier{}, presence)
	if _, err := manager.RevokeGrant(context.Background(), scope); err == nil {
		t.Fatal("an unconfirmed Broker fence must keep the durable operation pending")
	}
	if len(requests.snapshot()) != 1 {
		t.Fatalf("requests = %+v", requests.snapshot())
	}

	// The retry re-issues exactly the frozen generation and connection.
	ok, retried := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 1\n", nil
		}
		return "", nil
	})
	manager = newTestManager(t, &fakeStore{}, ok, &fakeApplier{}, presence)
	if _, err := manager.RevokeGrant(context.Background(), scope); err != nil {
		t.Fatal(err)
	}
	if len(retried.snapshot()) != 2 || strings.Join(retried.snapshot()[0].fields, " ") != strings.Join(requests.snapshot()[0].fields, " ") {
		t.Fatalf("retry did not replay the frozen scope: %+v vs %+v", retried.snapshot(), requests.snapshot())
	}
}

func TestReconnectNewGenerationTargetsOnlyTheFrozenConnection(t *testing.T) {
	old := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	replacement := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 8}, ClientID: "whalerein-device-d1"}
	presence := testPresence(t)
	freezeDevice(t, presence, "d1", replacement)
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 0\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, presence)
	receipt, err := manager.RevokeGrant(context.Background(), store.RevocationScope{
		HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{scopedGrant("h1", "d1", 2, 4, 0, old)},
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, request := range requests.snapshot() {
		fields := strings.Join(request.fields, " ")
		if strings.Contains(fields, "conn 8") {
			t.Fatalf("the replacement connection was targeted: %+v", request)
		}
	}
	if !receipt.Absent {
		t.Fatalf("the replacement was reported as applied: %+v", receipt)
	}
}

func TestScopedRevocationHandlesIncompleteGrantsAndConnectionFailures(t *testing.T) {
	first := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	second := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 6}, ClientID: "whalerein-device-d1"}
	third := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 8}, ClientID: "whalerein-device-d1-extra"}
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		fields := strings.Join(request.fields, " ")
		if request.op == "deny" && strings.Contains(fields, "conn ") {
			return "", errors.New("client not connected")
		}
		if request.op == "deny" {
			return "matched 1\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		{HostID: "h1", DeviceID: "d1", GrantGeneration: 1, Connections: []store.ScopeConnection{first, second, third}},
		{HostID: "", DeviceID: "d1", GrantGeneration: 2},
		{HostID: "h2", GrantGeneration: 3},
	}}
	receipt, err := manager.RevokeGrant(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	if len(requests.snapshot()) != 5 {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
	for _, request := range requests.snapshot() {
		if strings.Contains(strings.Join(request.fields, " "), "generation 2") {
			t.Fatalf("a grant without a Host was enforced: %+v", request)
		}
	}
	// The final grant has no device id and falls back to the scope device id.
	last := strings.Join((requests.snapshot())[4].fields, " ")
	if !strings.Contains(last, "generation 3") || !strings.Contains(last, "device d1") {
		t.Fatalf("scope device fallback = %s", last)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("unreachable connections must count as absent: %+v", receipt)
	}

	// A hard connection-deny failure keeps the operation pending.
	failing, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" && strings.Contains(strings.Join(request.fields, " "), "conn ") {
			return "", errors.New("broker denied")
		}
		return "matched 1\n", nil
	})
	manager = newTestManager(t, &fakeStore{}, failing, &fakeApplier{}, testPresence(t))
	if _, err := manager.RevokeGrant(context.Background(), store.RevocationScope{
		HostID: "h1", DeviceID: "d1",
		Grants: []store.ScopeGrant{scopedGrant("h1", "d1", 1, 0, 0, first)},
	}); err == nil {
		t.Fatal("a hard connection-deny failure must be surfaced")
	}
}

func TestRevokeHostRemoveFailureIsSurfaced(t *testing.T) {
	hostConnection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 11}, ClientID: "whalerein-host-h1"}
	control, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "remove" {
			return "", errors.New("broker failure")
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	if _, err := manager.RevokeHost(context.Background(), store.RevocationScope{HostID: "h1", HostConnection: &hostConnection}); err == nil {
		t.Fatal("a Host remove failure must be surfaced so enforcement stays pending")
	}
}

func TestScopedConnectionsAreDeduplicatedAndRequireATargetClient(t *testing.T) {
	valid := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 7}, ClientID: "whalerein-device-d1"}
	invalid := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 8}}
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "deny" {
			return "matched 1\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 2, 4, 0, valid, valid, invalid),
	}}
	receipt, err := manager.RevokeGrant(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	connDenies := 0
	for _, request := range requests.snapshot() {
		if strings.Contains(strings.Join(request.fields, " "), "conn ") {
			connDenies++
		}
	}
	if connDenies != 1 {
		t.Fatalf("connection denies = %d, want 1: %+v", connDenies, requests.snapshot())
	}
	if len(receipt.Applied) != 1 || receipt.Applied[0] != valid {
		t.Fatalf("applied = %+v", receipt.Applied)
	}
}

func TestRevokeHostDeniesFrozenIncarnationsThenRemovesTheFrozenHostConnection(t *testing.T) {
	hostConnection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 11}, ClientID: "whalerein-host-h1"}
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		switch request.op {
		case "deny":
			return "matched 1\n", nil
		case "remove":
			return "conn 11\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	scope := store.RevocationScope{HostID: "h1", HostConnection: &hostConnection, Grants: []store.ScopeGrant{
		scopedGrant("h1", "d2", 9, 0, 0),
		scopedGrant("h1", "d1", 4, 0, 0),
	}}
	receipt, err := manager.RevokeHost(context.Background(), scope)
	if err != nil {
		t.Fatal(err)
	}
	// Device iteration is sorted so a retry issues the same operations.
	if len(requests.snapshot()) != 3 {
		t.Fatalf("requests = %+v", requests.snapshot())
	}
	if requests.snapshot()[0].op != "deny" || !strings.Contains(strings.Join(requests.snapshot()[0].fields, " "), "device d1") ||
		!strings.Contains(strings.Join(requests.snapshot()[0].fields, " "), "generation 4") {
		t.Fatalf("first deny = %+v", requests.snapshot()[0])
	}
	if requests.snapshot()[1].op != "deny" || !strings.Contains(strings.Join(requests.snapshot()[1].fields, " "), "device d2") ||
		!strings.Contains(strings.Join(requests.snapshot()[1].fields, " "), "generation 9") {
		t.Fatalf("second deny = %+v", requests.snapshot()[1])
	}
	remove := requests.snapshot()[2]
	if remove.op != "remove" || !strings.Contains(strings.Join(remove.fields, " "), "client whalerein-host-h1") ||
		!strings.Contains(strings.Join(remove.fields, " "), "conn 11") ||
		strings.Contains(strings.Join(remove.fields, " "), "username ") {
		t.Fatalf("host remove = %+v", remove)
	}
	if len(receipt.Applied) != 1 || receipt.Applied[0] != hostConnection {
		t.Fatalf("receipt = %+v", receipt)
	}
}

func TestRevokeHostTreatsAnAbsentHostConnectionAsEnforced(t *testing.T) {
	hostConnection := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch-a", ID: 11}, ClientID: "whalerein-host-h1"}
	control, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "remove" {
			return "absent 1\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	receipt, err := manager.RevokeHost(context.Background(), store.RevocationScope{HostID: "h1", HostConnection: &hostConnection})
	if err != nil {
		t.Fatalf("an already closed Host session is not an error: %v", err)
	}
	if !receipt.Absent {
		t.Fatalf("absent host receipt = %+v", receipt)
	}
	if _, err := manager.RevokeHost(context.Background(), store.RevocationScope{HostID: "h1"}); err != nil {
		t.Fatalf("an offline Host with no frozen connection is enforced: %v", err)
	}
}

func TestScopedRevocationSwallowsAnUnreachableBrokerForAbsentScopes(t *testing.T) {
	failing, _ := newTestControl(t, func(recordedRequest) (string, error) {
		return "", errors.New("client not connected")
	})
	scope := store.RevocationScope{HostID: "h1", DeviceID: "d1", Grants: []store.ScopeGrant{
		scopedGrant("h1", "d1", 1, 0, 0),
	}}
	if _, err := newTestManager(t, &fakeStore{}, failing, &fakeApplier{}, testPresence(t)).RevokeGrant(context.Background(), scope); err != nil {
		t.Fatalf("an unreachable absent target should count as enforced: %v", err)
	}
}

func TestManagedSessionDoesNotBlockGlobalHeartbeat(t *testing.T) {
	control, recorded := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return "seq 50\nsession_capability 1\nmanaged_policy_lease 1\n" +
				"client waiting device - d1 1 1 connected 50 1000 pending\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	manager.SetSessionPolicy(func(context.Context, string, string) policy.ManagedResult {
		return policy.ManagedUnavailableResult("Host acknowledgement pending")
	})
	if err := manager.Heartbeat(context.Background()); err != nil {
		t.Fatal(err)
	}
	got := recorded.snapshot()
	if len(got) != 2 || got[0].op != "snapshot" || got[1].op != "ping" {
		t.Fatalf("global control operations = %+v", got)
	}
}

func TestSlowManagedProjectionDoesNotBlockOtherScopes(t *testing.T) {
	healthySet := make(chan struct{}, 1)
	ping := make(chan struct{}, 1)
	control, _ := newTestControl(t, func(request recordedRequest) (string, error) {
		switch request.op {
		case "snapshot":
			return "seq 50\nsession_capability 1\nmanaged_policy_lease 1\n", nil
		case "managed_snapshot":
			if strings.Contains(strings.Join(request.fields, "\n"), "before 9") {
				return "session_capability 1\nmanaged_policy_lease 1\nclient healthy device - d2 9 1 connected 50 1000 live\n", nil
			}
			var page strings.Builder
			page.WriteString("session_capability 1\nmanaged_policy_lease 1\n")
			for index := 1; index <= 8; index++ {
				fmt.Fprintf(&page, "client waiting%d device - d1 %d 1 connected 50 1000 pending%d\n",
					index, index, index)
			}
			page.WriteString("before 9\n")
			return page.String(), nil
		case "set":
			healthySet <- struct{}{}
		case "ping":
			ping <- struct{}{}
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	pending := make(chan struct{}, 8)
	release := make(chan struct{})
	manager.SetSessionPolicy(func(ctx context.Context, session, device string) policy.ManagedResult {
		if strings.HasPrefix(session, "pending") {
			pending <- struct{}{}
			select {
			case <-ctx.Done():
			case <-release:
			}
			return policy.ManagedUnavailableResult("Host acknowledgement pending")
		}
		return policy.ManagedAuthorizedResult(policy.Connection{Kind: policy.KindDevice, DeviceID: device,
			SessionID: session, SessionRevision: 1, SessionExpiresAt: 2000, Revision: 1})
	})
	defer func() { cancel(); manager.WaitManaged() }()
	if err := manager.ReconcileManaged(ctx); err != nil {
		t.Fatal(err)
	}
	if ctx.Err() != nil {
		t.Fatal("the scan waited for the slow workers")
	}
	for range 8 {
		select {
		case <-pending:
		case <-ctx.Done():
			t.Fatal("a slow scope did not start")
		}
	}
	select {
	case <-healthySet:
	case <-ctx.Done():
		t.Fatal("healthy policy on the second page was blocked by slow sessions")
	}
	if err := manager.Heartbeat(ctx); err != nil {
		t.Fatal(err)
	}
	select {
	case <-ping:
	default:
		t.Fatal("line heartbeat did not complete")
	}
	close(release)
}

func TestManagedReconcileIsolatesPendingSessionsAndFencesConnection(t *testing.T) {
	var capability bool
	var recovered bool
	control, recorded := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op != "snapshot" && request.op != "managed_snapshot" {
			return "", nil
		}
		if !capability {
			return "seq 50\nsession_capability 1\n", nil
		}
		pending := "client waiting device - d1 2 1 connected 50 1000 pending\n"
		if recovered {
			pending = "client waiting device - d1 4 1 connected 50 1000 pending\n"
		}
		return "seq 50\nsession_capability 1\nmanaged_policy_lease 1\n" +
			"client ended device - d1 1 1 connected 50 1000 old\n" + pending +
			"client healthy device - d1 3 2 connected 50 1000 new\n", nil
	})
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	manager.SetSessionPolicy(func(_ context.Context, id, deviceID string) policy.ManagedResult {
		switch id {
		case "old":
			return policy.ManagedDeniedResult("session is not current")
		case "pending":
			if !recovered {
				return policy.ManagedUnavailableResult("Host acknowledgement pending")
			}
		}
		return policy.ManagedAuthorizedResult(policy.Connection{Kind: policy.KindDevice, DeviceID: deviceID,
			SessionID: id, SessionRevision: 3, SessionExpiresAt: 2000, Revision: 2})
	})
	ctx := context.Background()
	if err := manager.Heartbeat(ctx); err == nil || len(recorded.snapshot()) != 1 {
		t.Fatalf("missing lease capability must fail closed: %+v %v", recorded.snapshot(), err)
	}
	capability = true
	if err := manager.ReconcileManaged(ctx); err != nil {
		t.Fatal(err)
	}
	manager.WaitManaged()
	got := recorded.from(1)
	if len(got) != 4 || got[0].op != "managed_snapshot" {
		t.Fatalf("operations = %+v", got)
	}
	requireRequest := func(requests []recordedRequest, op, fields string) {
		t.Helper()
		for _, request := range requests {
			if request.op == op && strings.Contains(strings.Join(request.fields, "\n"), fields) {
				return
			}
		}
		t.Fatalf("missing %s with %q in %+v", op, fields, requests)
	}
	requireRequest(got, "remove", "client ended\nref test-broker-epoch:1\nkick 1")
	requireRequest(got, "remove", "client waiting\nref test-broker-epoch:2\nkick 1")
	requireRequest(got, "set", "ref test-broker-epoch:3\nsession new\nsession_revision 3\npolicy_sequence 0\ndeadline_ms 2000")

	recovered = true
	if err := manager.ReconcileManaged(ctx); err != nil {
		t.Fatal(err)
	}
	manager.WaitManaged()
	got = recorded.from(5)
	if len(got) != 4 {
		t.Fatalf("recovered operations = %+v", got)
	}
	requireRequest(got, "set", "ref test-broker-epoch:4\nsession pending")
}

// External mode cannot start without the managed broker policy publisher: a
// missing publisher is a startup error, not a silent empty projection.
func TestValidateManagedSessionsRequiresAPublisher(t *testing.T) {
	control, _ := newTestControl(t, func(recordedRequest) (string, error) { return "", nil })
	manager := newTestManager(t, &fakeStore{}, control, &fakeApplier{}, testPresence(t))
	if err := manager.ValidateManagedSessions(); err == nil {
		t.Fatal("missing managed broker policy publisher was accepted")
	}
	manager.SetSessionPolicy(func(context.Context, string, string) policy.ManagedResult {
		return policy.ManagedDeniedResult("not used")
	})
	if err := manager.ValidateManagedSessions(); err != nil {
		t.Fatalf("configured publisher rejected: %v", err)
	}
}

func TestReconcileKeepsPolicyRecordedDuringBrokerAuthentication(t *testing.T) {
	grant := store.AdmissionGrant{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1}
	control, requests := newTestControl(t, func(request recordedRequest) (string, error) {
		if request.op == "snapshot" {
			return "seq 50\nclient whalerein-device-d1 device - d1 2 1 connected 51 1001\n", nil
		}
		return "", nil
	})
	manager := newTestManager(t, &fakeStore{grants: []store.AdmissionGrant{grant}}, control, &fakeApplier{}, testPresence(t))
	manager.RecordPolicy(grant.DeviceID, policy.Revision(grant))
	if err := manager.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	got := requests.snapshot()
	if len(got) != 2 || got[0].op != "snapshot" || got[1].op != "ping" {
		t.Fatalf("reconcile reinstalled a current policy: %+v", got)
	}
}
