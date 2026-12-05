package authority

import (
	"bytes"
	"context"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/control"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
)

type scopeFake struct{ scopes []store.AuthorityScope }

func (f scopeFake) AuthorityScopes(context.Context, time.Time) ([]store.AuthorityScope, error) {
	return f.scopes, nil
}

type publisherFake struct {
	hostID string
	permit *whalereinv1.ScopedAuthority
	err    error
}

func (p *publisherFake) PublishAuthority(_ context.Context, hostID string, permit *whalereinv1.ScopedAuthority) error {
	p.hostID, p.permit = hostID, permit
	return p.err
}

type routeFake map[string]*whalereinv1.HostRoute

func (f routeFake) Route(hostID string) (*whalereinv1.HostRoute, bool) {
	route, ok := f[hostID]
	return route, ok
}

func TestRenewRequestsTheExactScopeAndCachesThePermit(t *testing.T) {
	proof := make([]byte, 32)
	var received *whalereinv1.AuthorityRenewalRequest
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		received = &whalereinv1.AuthorityRenewalRequest{}
		raw, _ := io.ReadAll(r.Body)
		if err := protojson.Unmarshal(raw, received); err != nil {
			t.Errorf("decode request: %v", err)
		}
		raw, _ = protojson.Marshal(&whalereinv1.AuthorityRenewalResponse{Authority: &whalereinv1.ScopedAuthority{
			AuthorityId: "authority-1", SessionId: received.GetSessionId(),
			HostId: received.GetHostId(), DeviceId: received.GetDeviceId(),
			RouteGeneration: received.GetRouteGeneration(), ServingNodeId: "node-a",
		}})
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(raw)
	}))
	defer server.Close()
	client, err := control.New(control.Config{BaseURL: server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 2, ProofPublicKey: proof,
		}}},
		Routes: routeFake{"host": {
			HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 4,
			State: whalereinv1.RouteState_ROUTE_OPEN,
		}},
		Control: client, NodeID: "node-a", Incarnation: "inc-1", Environment: "test",
	}
	publisher := &publisherFake{}
	worker.Publisher = publisher
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	if received.GetHostId() != "host" || received.GetSessionId() != "session" ||
		received.GetGrantGeneration() != 2 || received.GetRouteGeneration() != 4 ||
		string(received.GetSessionProofPublicKey()) != string(proof) {
		t.Fatalf("request = %#v", received)
	}
	if publisher.hostID != "host" || publisher.permit.GetAuthorityId() != "authority-1" {
		t.Fatalf("published = %#v %#v", publisher.hostID, publisher.permit)
	}
}

func TestRenewSkipsSessionsWithoutACurrentRoute(t *testing.T) {
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session", GrantGeneration: 1,
			ProofPublicKey: make([]byte, 32),
		}}},
		Routes: routeFake{}, NodeID: "node-a", Incarnation: "inc-1",
		Publisher: &publisherFake{},
	}
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	if worker.Publisher.(*publisherFake).permit != nil {
		t.Fatal("permit published without a route")
	}
}

func TestWorkerFailsClosedAndStopsWithContext(t *testing.T) {
	var empty *Worker
	if err := empty.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	empty.Run(context.Background())
	worker := &Worker{Scopes: scopeFake{}, NodeID: "node-a"}
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		http.Error(w, "unavailable for stable-session-fixture", http.StatusServiceUnavailable)
	}))
	defer server.Close()
	client, err := control.New(control.Config{BaseURL: server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	var log bytes.Buffer
	worker = &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "stable-session-fixture",
			GrantGeneration: 1, ProofPublicKey: make([]byte, 32),
		}}},
		Routes:  routeFake{"host": {HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 1}},
		Control: client, NodeID: "node-a", Incarnation: "inc-1", Environment: "test",
		Publisher: &publisherFake{},
		Logger:    slog.New(slog.NewTextHandler(&log, nil)),
	}
	if err := worker.Renew(context.Background()); err == nil {
		t.Fatal("failed permit request was treated as success")
	}
	if worker.Publisher.(*publisherFake).permit != nil {
		t.Fatal("failed request reached the publisher")
	}
	if strings.Contains(log.String(), "stable-session-fixture") ||
		strings.Contains(log.String(), "host_id=") || !strings.Contains(log.String(), "code=authority_unavailable") {
		t.Fatal("authority failure did not produce a redacted event")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	worker.Run(ctx)
}

type wakeScopeSource struct{ calls chan struct{} }

func (s wakeScopeSource) AuthorityScopes(context.Context, time.Time) ([]store.AuthorityScope, error) {
	s.calls <- struct{}{}
	return nil, nil
}

func TestWorkerRenewsOnDemandBeforeTheNextTick(t *testing.T) {
	calls := make(chan struct{}, 2)
	tracker := NewTracker()
	worker := &Worker{
		Scopes: wakeScopeSource{calls: calls}, Control: &control.Client{},
		Publications: tracker, Interval: time.Hour,
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan struct{})
	go func() {
		defer close(done)
		worker.Run(ctx)
	}()
	wait := func() {
		t.Helper()
		select {
		case <-calls:
		case <-time.After(time.Second):
			t.Fatal("authority publisher did not run immediately")
		}
	}
	wait()
	tracker.RequestRenewal()
	wait()
	cancel()
	<-done
}

type scopeError struct{}

func (scopeError) AuthorityScopes(context.Context, time.Time) ([]store.AuthorityScope, error) {
	return nil, context.DeadlineExceeded
}

func TestWorkerReportsScopeErrorsAndSkipsForeignRoutes(t *testing.T) {
	worker := &Worker{Scopes: scopeError{}, Control: &control.Client{}, NodeID: "node-a", Incarnation: "inc-1"}
	if err := worker.Renew(context.Background()); err == nil {
		t.Fatal("scope error was hidden")
	}
	worker = &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 1, ProofPublicKey: make([]byte, 32),
		}}},
		Routes: routeFake{"host": {HostId: "host", NodeId: "node-b", Incarnation: "inc-1", Generation: 1}},
		NodeID: "node-a", Incarnation: "inc-1", Publisher: &publisherFake{},
	}
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	if worker.Publisher.(*publisherFake).permit != nil {
		t.Fatal("foreign route reached the publisher")
	}
}

func TestWorkerReportsPermitDeliveryFailureAfterCaching(t *testing.T) {
	proof := make([]byte, 32)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		raw, _ := protojson.Marshal(&whalereinv1.AuthorityRenewalResponse{Authority: &whalereinv1.ScopedAuthority{
			AuthorityId: "authority-1", SessionId: "session", HostId: "host", DeviceId: "device",
		}})
		_, _ = w.Write(raw)
	}))
	defer server.Close()
	client, err := control.New(control.Config{BaseURL: server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 1, ProofPublicKey: proof,
		}}},
		Routes:  routeFake{"host": {HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 1}},
		Control: client, Publisher: &publisherFake{err: context.DeadlineExceeded},
		NodeID: "node-a", Incarnation: "inc-1", Environment: "test",
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	}
	if err := worker.Renew(context.Background()); err == nil {
		t.Fatal("delivery failure was hidden")
	}
	if worker.Publisher.(*publisherFake).permit == nil {
		t.Fatal("verified permit was not handed to the publisher")
	}
}

func TestRenewWithoutRoutesOrClockIsANoOp(t *testing.T) {
	publisher := &publisherFake{}
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 1, ProofPublicKey: make([]byte, 32),
		}}},
		Control: &control.Client{}, Publisher: publisher,
		Now: func() time.Time { return time.Unix(1, 0) },
	}
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	if publisher.permit != nil {
		t.Fatal("permit published without a route source")
	}
}

// The publication pipeline exposes a delivered record only after the Host
// accepted the exact authority.
func TestRenewRecordsDeliveredAuthorityState(t *testing.T) {
	var received *whalereinv1.AuthorityRenewalRequest
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		received = &whalereinv1.AuthorityRenewalRequest{}
		raw, _ := io.ReadAll(r.Body)
		if err := protojson.Unmarshal(raw, received); err != nil {
			t.Errorf("decode request: %v", err)
		}
		raw, _ = protojson.Marshal(&whalereinv1.AuthorityRenewalResponse{Authority: &whalereinv1.ScopedAuthority{
			AuthorityId: "authority-1", SessionId: received.GetSessionId(),
			HostId: received.GetHostId(), DeviceId: received.GetDeviceId(),
		}})
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(raw)
	}))
	defer server.Close()
	client, err := control.New(control.Config{BaseURL: server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	tracker := NewTracker()
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 7, ProofPublicKey: make([]byte, 32),
		}}},
		Routes:       routeFake{"host": {HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 2}},
		Control:      client,
		Publisher:    &publisherFake{},
		Publications: tracker,
		NodeID:       "node-a", Incarnation: "inc-1", Environment: "test",
	}
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	publication, ok := tracker.Publication("host", "device", "session")
	if !ok || publication.State != PublicationDelivered || publication.AuthorityID != "authority-1" ||
		publication.GrantGeneration != 7 {
		t.Fatalf("delivered publication = %+v, ok=%v", publication, ok)
	}
}

// A delivery failure is visible with its reason and never becomes delivered,
// so a managed policy cannot silently authorize from the same scope.
func TestRenewRecordsFailedAuthorityAndKeepsItVisible(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		raw, _ := protojson.Marshal(&whalereinv1.AuthorityRenewalResponse{Authority: &whalereinv1.ScopedAuthority{
			AuthorityId: "authority-1", SessionId: "session", HostId: "host", DeviceId: "device",
		}})
		_, _ = w.Write(raw)
	}))
	defer server.Close()
	client, err := control.New(control.Config{BaseURL: server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	tracker := NewTracker()
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{{
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 1, ProofPublicKey: make([]byte, 32),
		}}},
		Routes:       routeFake{"host": {HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 1}},
		Control:      client,
		Publisher:    &publisherFake{err: context.DeadlineExceeded},
		Publications: tracker,
		NodeID:       "node-a", Incarnation: "inc-1", Environment: "test",
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	}
	if err := worker.Renew(context.Background()); err == nil {
		t.Fatal("delivery failure was hidden")
	}
	publication, ok := tracker.Publication("host", "device", "session")
	if !ok || publication.State != PublicationFailed || publication.Reason == "" {
		t.Fatalf("failed publication = %+v, ok=%v", publication, ok)
	}
}

// A missing or foreign route records an explicit failure instead of leaving an
// older delivered record usable.
func TestRenewFailsClosedWhenTheHostRouteIsGone(t *testing.T) {
	tracker := NewTracker()
	scope := store.AuthorityScope{
		HostID: "host", DeviceID: "device", SessionID: "session",
		GrantGeneration: 1, ProofPublicKey: make([]byte, 32),
	}
	tracker.Delivered(scope, "authority-1", time.Now().UTC())
	worker := &Worker{
		Scopes: scopeFake{scopes: []store.AuthorityScope{scope}},
		Routes: routeFake{}, Control: &control.Client{}, Publications: tracker,
		NodeID: "node-a", Incarnation: "inc-1",
	}
	if err := worker.Renew(context.Background()); err != nil {
		t.Fatal(err)
	}
	publication, ok := tracker.Publication("host", "device", "session")
	if !ok || publication.State != PublicationFailed || publication.Reason != "host route is not current" {
		t.Fatalf("lost route publication = %+v, ok=%v", publication, ok)
	}
}
