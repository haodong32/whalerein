package auth

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/whalerein/whalerein/services/access/internal/enforce"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// hostScopeTestDeviceAuth admits one Device token and binds it to Host h1.
type hostScopeTestDeviceAuth struct{}

func (hostScopeTestDeviceAuth) AuthenticateDeviceToken(_ context.Context, token string) (ws.DeviceIdentity, error) {
	if token == "device-token" {
		return ws.DeviceIdentity{DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(time.Minute)}, nil
	}
	return ws.DeviceIdentity{}, ws.ErrUnauthorized
}

func (hostScopeTestDeviceAuth) AuthorizeHost(_ context.Context, _ ws.DeviceIdentity, hostID string) error {
	if hostID == "h1" {
		return nil
	}
	return ws.ErrForbidden
}

// hostScopeTestHostAuth admits the current-generation Host credential.
type hostScopeTestHostAuth struct{}

func (hostScopeTestHostAuth) AuthenticateHost(_ context.Context, hostID, credential string) (ws.HostIdentity, error) {
	if hostID == "h1" && credential == "cred" {
		return ws.HostIdentity{HostID: hostID}, nil
	}
	return ws.HostIdentity{}, ws.ErrUnauthorized
}

type hostScopeHarness struct {
	service   *Service
	store     *fakeStore
	admission *fakeAdmission
	ws        *ws.Server
	url       string
	host      *websocket.Conn
	device    *websocket.Conn
}

// newHostScopeHarness wires the real WebSocket transport and real enforcer into
// an auth service whose durable enrollment reports enrollmentGeneration.
func newHostScopeHarness(t *testing.T, enrollmentGeneration int64) *hostScopeHarness {
	t.Helper()
	service, fs, admission, _, _, _ := newServiceWithFakes(t)
	server, err := ws.New(ws.Config{
		MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
	}, hostScopeTestDeviceAuth{}, hostScopeTestHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	realEnforcer := enforce.New(admission)
	realEnforcer.SetRegistry(server)
	service.presence = server
	service.enforcer = realEnforcer
	fs.grants[grantKey("h1", "d")] = true
	fs.enrollments["h1"] = store.ExternalEnrollment{HostID: "h1", Generation: enrollmentGeneration}

	h := &hostScopeHarness{service: service, store: fs, admission: admission, ws: server, url: url}
	h.host = dialHostScopeSocket(t, url, "Bearer host:h1:cred")
	h.waitConnections(t, 1, 0)
	h.device = dialHostScopeSocket(t, url+"?host_id=h1", "Bearer device-token")
	h.waitConnections(t, 1, 1)
	return h
}

func dialHostScopeSocket(t *testing.T, url, authorization string) *websocket.Conn {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	socket, _, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{authorization}},
	})
	if err != nil {
		t.Fatalf("dial %s: %v", authorization, err)
	}
	t.Cleanup(func() { _ = socket.CloseNow() })
	return socket
}

func (h *hostScopeHarness) waitConnections(t *testing.T, hosts, devices int) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for {
		gotHosts := len(h.ws.Registry().HostConnections("h1"))
		gotDevices := len(h.ws.Registry().DeviceConnections("d"))
		if gotHosts == hosts && gotDevices == devices {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("host connections = %d (want %d), device connections = %d (want %d)",
				gotHosts, hosts, gotDevices, devices)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func readHostScopeDeliver(t *testing.T, socket *websocket.Conn, channel string, timeout time.Duration) (ws.Frame, bool) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			return ws.Frame{}, false
		}
		frame, decodeErr := ws.Decode(raw, ws.MaxFrameSize)
		if decodeErr != nil {
			continue
		}
		if frame.Type == ws.TypeDeliver && frame.Channel == channel {
			return frame, true
		}
	}
}

func ackHostScopeDeliver(t *testing.T, socket *websocket.Conn, messageID uint64) {
	t.Helper()
	raw, err := ws.Encode(ws.Frame{Type: ws.TypeAck, MessageID: messageID})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	if err := socket.Write(ctx, websocket.MessageBinary, raw); err != nil {
		t.Fatalf("ack delivery: %v", err)
	}
}

// A delayed removal retry for an old enrollment generation must be an
// idempotent old-scope success: the re-added Host connection, current grant and
// its Device's subscriptions stay usable.
func TestSupersededHostDisableLeavesReAddedGenerationUsable(t *testing.T) {
	h := newHostScopeHarness(t, 2) // current enrollment generation is newer
	ctx := context.Background()

	before, ok := h.ws.Registry().HostScopeConnection("h1")
	if !ok {
		t.Fatal("current Host connection is missing")
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err != nil {
		t.Fatalf("current grant rejected before delayed retry: %v", err)
	}

	scope := store.RevocationScope{
		HostID:               "h1",
		EnrollmentGeneration: 1,
		HostConnections: []store.ScopeConnection{
			{Ref: store.ConnectionRef{Epoch: "old-epoch", ID: 7}, ClientID: "host:h1"},
		},
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d", EnrollmentGeneration: 1,
			GrantGeneration: 1, RevocationGeneration: 1,
		}},
	}
	receipt, err := h.service.DisableHostScope(ctx, scope)
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("superseded receipt = %+v, want absent old-scope success", receipt)
	}
	if !receipt.Scope.EnrollmentSuperseded {
		t.Fatal("superseded receipt lost the replaced marker")
	}

	if !h.ws.HostOnline("h1") {
		t.Fatal("delayed old-generation removal closed the re-added Host connection")
	}
	after, ok := h.ws.Registry().HostScopeConnection("h1")
	if !ok || after != before {
		t.Fatalf("current Host connection changed: before=%+v after=%+v ok=%v", before, after, ok)
	}
	if h.admission.denied[grantKey("h1", "d")] {
		t.Fatal("delayed old-generation removal fenced the current grant")
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err != nil {
		t.Fatalf("current grant became unusable after delayed retry: %v", err)
	}
	if len(h.ws.Registry().DeviceConnections("d")) != 1 {
		t.Fatal("current Device connection disappeared after delayed retry")
	}

	// The current-generation Device subscription must still receive Host lanes.
	h.ws.Publish("host/h1/device/d/event", []byte("current event"), "", true, time.Now().Add(time.Minute))
	event, ok := readHostScopeDeliver(t, h.device, "host/h1/device/d/event", 2*time.Second)
	if !ok {
		t.Fatal("current Device subscription was dropped by the delayed retry")
	}
	ackHostScopeDeliver(t, h.device, event.MessageID)

	// The current-generation Host must still be the acked routing target.
	published := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		published <- h.ws.PublishHostRequestAcknowledged(ctx, "host/h1/request", []byte("request"), "corr", time.Time{}, 0)
	}()
	request, ok := readHostScopeDeliver(t, h.host, "host/h1/request", 2*time.Second)
	if !ok {
		t.Fatal("current Host subscription was dropped by the delayed retry")
	}
	ackHostScopeDeliver(t, h.host, request.MessageID)
	if !<-published {
		t.Fatal("current Host request was not acknowledged after the delayed retry")
	}
}

// A non-superseded Host removal must keep its current behavior: close the
// frozen Host connection, fence the grant and drop the Devices' Host scope.
func TestCurrentGenerationHostDisableStillDropsScopeAndSubscription(t *testing.T) {
	h := newHostScopeHarness(t, 1) // current generation matches the frozen scope
	ctx := context.Background()

	scope := store.RevocationScope{
		HostID:               "h1",
		EnrollmentGeneration: 1,
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d", EnrollmentGeneration: 1,
			GrantGeneration: 1, RevocationGeneration: 1,
		}},
	}
	receipt, err := h.service.DisableHostScope(ctx, scope)
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Absent || len(receipt.Applied) != 1 {
		t.Fatalf("receipt = %+v, want one applied Host connection", receipt)
	}
	if receipt.Scope.EnrollmentSuperseded {
		t.Fatal("current-generation removal was marked superseded")
	}
	deadline := time.Now().Add(3 * time.Second)
	for h.ws.HostOnline("h1") && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if h.ws.HostOnline("h1") {
		t.Fatal("current Host connection was not closed")
	}
	if !h.admission.denied[grantKey("h1", "d")] {
		t.Fatal("current grant was not fenced in admission")
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err == nil {
		t.Fatal("fenced grant still authorized")
	}
	// The Device connection stays open for other Hosts, but its removed Host
	// scope must no longer deliver.
	if len(h.ws.Registry().DeviceConnections("d")) != 1 {
		t.Fatal("non-superseded Host removal closed the Device connection")
	}
	h.ws.Publish("host/h1/device/d/event", []byte("dropped event"), "", true, time.Now().Add(time.Minute))
	if frame, ok := readHostScopeDeliver(t, h.device, "host/h1/device/d/event", 250*time.Millisecond); ok {
		t.Fatalf("Device subscription survived a current-generation Host removal: %+v", frame)
	}
}

// A delayed pending grant revocation from an old enrollment generation must be
// an idempotent old-scope success: the re-added Host's current grant stays
// permitted, the current Device subscription still delivers, and no current
// connection is closed.
func TestSupersededGrantRevocationLeavesReAddedGenerationGrantUsable(t *testing.T) {
	h := newHostScopeHarness(t, 2) // current enrollment generation is newer
	ctx := context.Background()
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err != nil {
		t.Fatalf("current grant rejected before delayed grant retry: %v", err)
	}

	scope := store.RevocationScope{
		HostID:               "h1",
		DeviceID:             "d",
		EnrollmentGeneration: 1,
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d", EnrollmentGeneration: 1,
			GrantGeneration: 1, RevocationGeneration: 1,
		}},
	}
	receipt, err := h.service.EnforceRevocationScope(ctx, scope)
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("superseded grant receipt = %+v, want absent old-scope success", receipt)
	}
	if !receipt.Scope.EnrollmentSuperseded {
		t.Fatal("superseded grant receipt lost the marker")
	}

	if h.admission.denied[grantKey("h1", "d")] {
		t.Fatal("delayed old-generation grant revocation fenced the current grant")
	}
	if !h.store.grants[grantKey("h1", "d")] {
		t.Fatal("delayed old-generation grant revocation revoked the current durable grant")
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err != nil {
		t.Fatalf("current grant became unusable after delayed grant retry: %v", err)
	}
	if !h.ws.HostOnline("h1") {
		t.Fatal("delayed old-generation grant revocation closed the re-added Host connection")
	}
	if len(h.ws.Registry().DeviceConnections("d")) != 1 {
		t.Fatal("current Device connection disappeared after delayed grant retry")
	}

	h.ws.Publish("host/h1/device/d/event", []byte("current event"), "", true, time.Now().Add(time.Minute))
	event, ok := readHostScopeDeliver(t, h.device, "host/h1/device/d/event", 2*time.Second)
	if !ok {
		t.Fatal("current Device subscription was dropped by the delayed old-generation grant revocation")
	}
	ackHostScopeDeliver(t, h.device, event.MessageID)
}

// A current-generation grant revocation keeps its normal behavior: the grant is
// fenced and revoked, and the removed Host scope stops delivering to the shared
// Device connection without closing it.
func TestCurrentGenerationGrantRevocationStillDropsSubscription(t *testing.T) {
	h := newHostScopeHarness(t, 1) // current generation matches the frozen scope
	ctx := context.Background()

	scope := store.RevocationScope{
		HostID:               "h1",
		DeviceID:             "d",
		EnrollmentGeneration: 1,
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d", EnrollmentGeneration: 1,
			GrantGeneration: 1, RevocationGeneration: 1,
		}},
	}
	receipt, err := h.service.EnforceRevocationScope(ctx, scope)
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Scope.EnrollmentSuperseded {
		t.Fatal("current-generation grant revocation was marked superseded")
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("exact grant revocation receipt = %+v, want no closed shared connection", receipt)
	}
	if !h.admission.denied[grantKey("h1", "d")] {
		t.Fatal("current grant was not fenced in admission")
	}
	if h.store.grants[grantKey("h1", "d")] {
		t.Fatal("current durable grant was not revoked")
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err == nil {
		t.Fatal("revoked grant still authorized")
	}
	if len(h.ws.Registry().DeviceConnections("d")) != 1 {
		t.Fatal("exact grant revocation closed the shared Device connection")
	}
	h.ws.Publish("host/h1/device/d/event", []byte("dropped event"), "", true, time.Now().Add(time.Minute))
	if frame, ok := readHostScopeDeliver(t, h.device, "host/h1/device/d/event", 250*time.Millisecond); ok {
		t.Fatalf("Device subscription survived a current-generation grant revocation: %+v", frame)
	}
}

// A delayed grant revocation whose frozen grant generation was replaced by a
// newer grant within the same enrollment must not deny/drop the newer grant:
// the re-added (current) grant stays permitted and its Device subscription keeps
// delivering.
func TestReplacedSameEnrollmentGrantRetryLeavesNewerGrantUsable(t *testing.T) {
	h := newHostScopeHarness(t, 1) // enrollment is current; only the grant generation changed
	ctx := context.Background()
	h.store.grantGens[grantKey("h1", "d")] = store.AdmissionGrant{
		HostID: "h1", DeviceID: "d", Active: true, GrantGeneration: 9, EnrollmentGeneration: 1,
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err != nil {
		t.Fatalf("current grant rejected before delayed grant retry: %v", err)
	}

	scope := store.RevocationScope{
		HostID:               "h1",
		DeviceID:             "d",
		EnrollmentGeneration: 1,
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d", EnrollmentGeneration: 1,
			GrantGeneration: 2, RevocationGeneration: 1,
		}},
	}
	receipt, err := h.service.EnforceRevocationScope(ctx, scope)
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Scope.Grants) != 0 || receipt.Scope.EnrollmentSuperseded {
		t.Fatalf("replaced grant receipt = %+v, want absent with no enforced grants", receipt)
	}

	if h.admission.denied[grantKey("h1", "d")] {
		t.Fatal("retry for a replaced grant generation fenced the newer grant")
	}
	if !h.store.grants[grantKey("h1", "d")] {
		t.Fatal("retry for a replaced grant generation revoked the newer durable grant")
	}
	if err := h.service.AuthorizeHost(ctx, Identity{DeviceID: "d"}, "h1"); err != nil {
		t.Fatalf("newer grant became unusable after replaced-grant retry: %v", err)
	}
	if !h.ws.HostOnline("h1") {
		t.Fatal("replaced-grant retry closed the Host connection")
	}
	if len(h.ws.Registry().DeviceConnections("d")) != 1 {
		t.Fatal("replaced-grant retry closed the current Device connection")
	}

	h.ws.Publish("host/h1/device/d/event", []byte("current event"), "", true, time.Now().Add(time.Minute))
	event, ok := readHostScopeDeliver(t, h.device, "host/h1/device/d/event", 2*time.Second)
	if !ok {
		t.Fatal("current Device subscription was dropped by a retry for a replaced grant generation")
	}
	ackHostScopeDeliver(t, h.device, event.MessageID)
}
