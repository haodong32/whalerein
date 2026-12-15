package ws

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

type relayDeviceAuth struct{}

func (relayDeviceAuth) AuthenticateDeviceToken(_ context.Context, token string) (DeviceIdentity, error) {
	return DeviceIdentity{DeviceID: "d1", SessionID: "s1", ExpiresAt: time.Now().Add(time.Hour)}, nil
}

func (relayDeviceAuth) AuthorizeHost(_ context.Context, _ DeviceIdentity, _ string) error {
	return nil
}

type relayHostAuth struct{}

func (relayHostAuth) AuthenticateBroker(_ context.Context, _, _, _ string) (HostIdentity, error) {
	return HostIdentity{HostID: "h1"}, nil
}

type stubQueryHandler struct {
	mu        sync.Mutex
	admitted  []ServerMessage
	completed []string
	canceled  []store.ConnectionRef
}

func (s *stubQueryHandler) Admit(_ context.Context, msg ServerMessage) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.admitted = append(s.admitted, msg)
	return nil
}

func (s *stubQueryHandler) Complete(_ context.Context, hostID string, msg ServerMessage) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if msg.Correlation == "query-hit" {
		s.completed = append(s.completed, hostID)
		return true
	}
	return false
}

func (s *stubQueryHandler) CancelConnection(ref store.ConnectionRef) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.canceled = append(s.canceled, ref)
}

type stubSelfStatusHandler struct {
	mu   sync.Mutex
	hits []string
}

func (s *stubSelfStatusHandler) Complete(_ context.Context, hostID string, _ *whalereinv1.HostResult) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.hits = append(s.hits, hostID)
	return true
}

type stubRequestLaneHandler struct {
	mu     sync.Mutex
	events []string
}

func (s *stubRequestLaneHandler) Submit(_ context.Context, _ ServerMessage) {
	s.mu.Lock()
	s.events = append(s.events, "submit")
	s.mu.Unlock()
}

func (s *stubRequestLaneHandler) State(_ context.Context, _ ServerMessage) {
	s.mu.Lock()
	s.events = append(s.events, "state")
	s.mu.Unlock()
}

func (s *stubRequestLaneHandler) Renew(_ context.Context, _ ServerMessage) {
	s.mu.Lock()
	s.events = append(s.events, "renew")
	s.mu.Unlock()
}

type stubEventAdmission struct {
	allow bool
	known bool
}

func (s stubEventAdmission) Check(_, _ string) (bool, bool) { return s.allow, s.known }

func newRelayTestServer(t *testing.T) *Server {
	t.Helper()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	srv, err := NewUnbound(Config{MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second}, logger)
	if err != nil {
		t.Fatalf("NewUnbound: %v", err)
	}
	srv.SetAuthenticators(relayDeviceAuth{}, relayHostAuth{})
	return srv
}

func TestChannelConstructorsAndParseChannel(t *testing.T) {
	channels := []string{
		HostRequestChannel("h1"),
		HostResultChannel("h1"),
		HostEventChannel("h1"),
		HostPresenceChannel("h1"),
		DevicePresenceChannel("d1"),
		SelfStatusRequestChannel("h1"),
		SelfStatusReplyChannel("h1"),
		DeviceQueryChannel("h1", "d1"),
		DeviceReplyChannel("h1", "d1"),
		DeviceEventChannel("h1", "d1"),
		DeviceNoticeChannel("h1", "d1"),
		DeviceReadyChannel("h1", "d1"),
		DeviceCommandChannel("h1", "d1"),
		DeviceReadChannel("h1", "d1"),
		DeviceHeartbeatChannel("h1", "d1"),
		DeviceReceiptChannel("h1", "d1"),
		DeviceStateChannel("h1", "d1"),
		DeviceHeartbeatAckChannel("h1", "d1"),
	}
	for _, ch := range channels {
		if _, err := ParseChannel(ch); err != nil {
			t.Fatalf("ParseChannel(%q): %v", ch, err)
		}
	}
	if ValidID("") || ValidID("a/b") || ValidID("a+b") || !ValidID("host-1") {
		t.Fatal("ValidID mismatch")
	}
}

func TestBudgetValidationAndErrors(t *testing.T) {
	if _, _, err := validateAdvertisement(nil); !errors.Is(err, ErrPeerTransportUnsupported) {
		t.Fatalf("nil ad = %v", err)
	}
	adv := accessReceiveAdvertisement(config.TransportEffective{}, 0)
	if adv.GetRelayVersion() != RelayEpoch || adv.GetConnectionGeneration() != 1 {
		t.Fatalf("default ad = %+v", adv)
	}
	if _, _, err := validateAdvertisement(adv); err != nil {
		t.Fatalf("valid ad rejected: %v", err)
	}
	badEpoch := proto.Clone(adv).(*whalereinv1.ReceiveAdvertisement)
	badEpoch.RelayVersion = RelayEpoch + 1
	if _, _, err := validateAdvertisement(badEpoch); !errors.Is(err, ErrRelayEpoch) || transportCodeOf(err) != transportCodeEpoch {
		t.Fatalf("bad epoch = %v", err)
	}
	badGen := proto.Clone(adv).(*whalereinv1.ReceiveAdvertisement)
	badGen.ConnectionGeneration = 0
	if _, _, err := validateAdvertisement(badGen); !errors.Is(err, ErrPeerTransportUnsupported) {
		t.Fatalf("zero gen = %v", err)
	}
	badBudget := proto.Clone(adv).(*whalereinv1.ReceiveAdvertisement)
	badBudget.Budget.PacketBytes = 0
	if _, _, err := validateAdvertisement(badBudget); !errors.Is(err, ErrPeerTransportUnsupported) {
		t.Fatalf("zero packet = %v", err)
	}
	badBudget.Budget.PacketBytes = uint32(badBudget.Budget.EnvelopeBytes) + 1
	if _, _, err := validateAdvertisement(badBudget); !errors.Is(err, ErrPeerTransportUnsupported) {
		t.Fatalf("packet > envelope = %v", err)
	}
	if transportCodeOf(ErrMessageBudget) != transportCodeEnvelope {
		t.Fatal("expected envelope code")
	}
	var nilErr *TransportError
	if nilErr.Error() != "" || nilErr.Unwrap() != nil {
		t.Fatal("nil TransportError mismatch")
	}
	te := transportReject(transportCodeHeader, ErrPeerTransportUnsupported)
	if te.Error() == "" || !errors.Is(te, ErrPeerTransportUnsupported) {
		t.Fatalf("TransportError = %v", te)
	}
}

func TestBlocksPushKickAndMonotonicRevision(t *testing.T) {
	srv := newRelayTestServer(t)
	now := time.UnixMilli(1_800_000_000_000).UTC()
	srv.now = func() time.Time { return now }
	if srv.BrokerEpoch() == "" {
		t.Fatal("empty epoch")
	}
	until := now.Add(time.Minute).UnixMilli()
	line := func(kind, id string, u int64, rev uint64) string {
		return fmt.Sprintf("principal %s %s %d %d", kind, id, u, rev)
	}
	if err := srv.PushBlockSet(context.Background(), false, []string{
		line("device", "d1", until, 2),
		line("session", "s1", until, 2),
	}); err != nil {
		t.Fatalf("PushBlockSet: %v", err)
	}
	if !srv.Blocked(Principal{Kind: KindDevice, DeviceID: "d1"}) || !srv.Blocked(Principal{Kind: KindDevice, SessionID: "s1"}) {
		t.Fatal("expected blocked principals")
	}
	// Stale revision must not clear or shorten a newer block.
	if err := srv.PushBlockSet(context.Background(), false, []string{
		line("device", "d1", now.Add(-time.Second).UnixMilli(), 1),
	}); err != nil {
		t.Fatalf("stale push: %v", err)
	}
	if !srv.Blocked(Principal{Kind: KindDevice, DeviceID: "d1"}) {
		t.Fatal("stale revision cleared block")
	}
	// Clear with stale revision must NOT clear a newer block.
	if err := srv.PushBlockSet(context.Background(), true, []string{line("device", "d1", 0, 1)}); err != nil {
		t.Fatalf("stale clear: %v", err)
	}
	if !srv.Blocked(Principal{Kind: KindDevice, DeviceID: "d1"}) {
		t.Fatal("stale revision cleared newer block")
	}
	// Clear specific principal with until=0 and newer revision (exact format emitted by blocks.Enforcer).
	if err := srv.PushBlockSet(context.Background(), true, []string{line("device", "d1", 0, 3)}); err != nil {
		t.Fatalf("clear specific: %v", err)
	}
	if srv.Blocked(Principal{Kind: KindDevice, DeviceID: "d1"}) {
		t.Fatal("device still blocked")
	}
	// Clear all.
	if err := srv.PushBlockSet(context.Background(), true, nil); err != nil {
		t.Fatalf("clear all: %v", err)
	}
	if srv.Blocked(Principal{Kind: KindDevice, SessionID: "s1"}) {
		t.Fatal("session still blocked")
	}
	// Invalid block lines and kicks.
	if err := srv.PushBlockSet(context.Background(), false, []string{"bad"}); err == nil {
		t.Fatal("expected invalid block line error")
	}
	if err := srv.KickPrincipal(context.Background(), DevicePrincipalPrefix+"d1"); err != nil {
		t.Fatalf("KickPrincipal device: %v", err)
	}
	if err := srv.KickPrincipal(context.Background(), SessionPrincipalPrefix+"s1"); err != nil {
		t.Fatalf("KickPrincipal session: %v", err)
	}
	if err := srv.KickPrincipal(context.Background(), "host:h1"); err == nil {
		t.Fatal("expected invalid kick principal error")
	}
}

func TestRelayDispatchPublishAndEventRouter(t *testing.T) {
	srv := newRelayTestServer(t)
	srv.ConfigureRelay(RelayConfig{
		Transport:      config.DefaultTransportEffective(),
		PublishTimeout: 200 * time.Millisecond,
		DeviceHosts:    func(context.Context, string) ([]string, error) { return []string{"h1"}, nil },
	})
	srv.SetTransport(config.DefaultTransportEffective())

	q := &stubQueryHandler{}
	ss := &stubSelfStatusHandler{}
	rl := &stubRequestLaneHandler{}
	var gotResults int
	var gotReady int
	var mu sync.Mutex

	router, err := NewEventRouter(EventRouterDependencies{
		Admission: stubEventAdmission{allow: true, known: true},
		Publisher: srv,
	})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	if err := srv.BindHandlers(ctx, Handlers{
		Result: func(_ context.Context, _ string, _ *whalereinv1.HostResult) error {
			mu.Lock()
			gotResults++
			mu.Unlock()
			return nil
		},
		Event:       router.Handle,
		Query:       q,
		SelfStatus:  ss,
		RequestLane: rl,
		VerifyReady: func(context.Context, string, *whalereinv1.HostReady) error { return nil },
		RememberKey: func(context.Context, string, []byte) error { return nil },
		Ready: func(context.Context, string, *whalereinv1.HostReady) error {
			mu.Lock()
			gotReady++
			mu.Unlock()
			return nil
		},
	}); err != nil {
		t.Fatalf("BindHandlers: %v", err)
	}
	defer srv.ShutdownRelay()

	// Dispatch query, request lane, device ready, self-status reply, event, durable result.
	srv.handleRelayMessage(ServerMessage{Channel: DeviceQueryChannel("h1", "d1")})
	srv.handleRelayMessage(ServerMessage{Channel: DeviceCommandChannel("h1", "d1")})
	srv.handleRelayMessage(ServerMessage{Channel: DeviceReadChannel("h1", "d1")})
	srv.handleRelayMessage(ServerMessage{Channel: DeviceHeartbeatChannel("h1", "d1")})
	advBytes, _ := proto.Marshal(accessReceiveAdvertisement(config.DefaultTransportEffective(), 1))
	srv.handleRelayMessage(ServerMessage{Channel: DeviceReadyChannel("h1", "d1"), Body: advBytes})

	ssRes, _ := proto.Marshal(&whalereinv1.HostResult{
		HostId: "h1", ProtocolVersion: config.MinSupportedProtocolVersion, RelayVersion: RelayEpoch,
	})
	srv.handleRelayMessage(ServerMessage{Channel: SelfStatusReplyChannel("h1"), Body: ssRes})

	evBytes, _ := proto.Marshal(&whalereinv1.EventEnvelope{
		HostId: "h1", DeviceId: "d1", RelayVersion: RelayEpoch,
	})
	srv.handleRelayMessage(ServerMessage{Channel: HostEventChannel("h1"), Body: evBytes})

	resBytes, _ := proto.Marshal(&whalereinv1.HostResult{
		HostId: "h1", RequestId: "req-1", RelayVersion: RelayEpoch,
	})
	srv.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h1"), Body: resBytes})
	srv.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h1"), Body: resBytes, Correlation: "query-hit"})

	readyBody, _ := proto.Marshal(&whalereinv1.HostReady{
		HostId: "h1", RelayVersion: RelayEpoch,
		IdentityEd25519PublicKey: make([]byte, 32),
		IdentityPqPublicKey:      make([]byte, identity.PublicKeySize-32),
		Receive:                  accessReceiveAdvertisement(config.DefaultTransportEffective(), 2),
	})
	readyRes, _ := proto.Marshal(&whalereinv1.HostResult{
		HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded,
		ProtocolVersion: config.MinSupportedProtocolVersion, RelayVersion: RelayEpoch, ResultBody: readyBody,
	})
	srv.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h1"), Body: readyRes})

	// Wait briefly for bounded readiness goroutine.
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		mu.Lock()
		r := gotReady
		mu.Unlock()
		if r > 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	mu.Lock()
	if gotResults != 1 || gotReady != 1 {
		t.Fatalf("gotResults=%d gotReady=%d", gotResults, gotReady)
	}
	mu.Unlock()
	if len(q.admitted) != 1 || len(q.completed) != 1 || len(ss.hits) != 1 || len(rl.events) != 3 {
		t.Fatalf("dispatch counts mismatch: q=%d/%d ss=%d rl=%d", len(q.admitted), len(q.completed), len(ss.hits), len(rl.events))
	}

	// Outbound typed publishers.
	if err := srv.PublishDeviceNotice(ctx, "h1", "d1", &whalereinv1.RequestStateNotice{
		RequestId: "r1", RelayVersion: RelayEpoch,
	}); err != nil {
		t.Fatalf("PublishDeviceNotice: %v", err)
	}
	if err := srv.PublishRequestReceipt(ctx, "h1", "d1", &whalereinv1.RequestReceipt{RequestId: "r1"}); err != nil {
		t.Fatalf("PublishRequestReceipt: %v", err)
	}
	if err := srv.PublishRequestState(ctx, "h1", "d1", &whalereinv1.RequestState{RequestId: "r1"}); err != nil {
		t.Fatalf("PublishRequestState: %v", err)
	}
	if err := srv.PublishRequestStateError(ctx, "h1", "d1", "r1", 404); err != nil {
		t.Fatalf("PublishRequestStateError: %v", err)
	}
	if err := srv.PublishHeartbeatAck(ctx, "h1", "d1", "r1"); err != nil {
		t.Fatalf("PublishHeartbeatAck: %v", err)
	}
	if err := srv.PublishHeartbeatAckStatus(ctx, "h1", "d1", "r1", 403); err != nil {
		t.Fatalf("PublishHeartbeatAckStatus: %v", err)
	}
	if err := srv.PublishPresence(ctx, "h1", []byte(`{"event":"connection_closed"}`)); err != nil {
		t.Fatalf("PublishPresence: %v", err)
	}
	if err := srv.PublishMessage(ctx, ServerMessage{Channel: DeviceReplyChannel("h1", "d1"), Body: []byte("ok")}); err != nil {
		t.Fatalf("PublishMessage reply: %v", err)
	}
	if !srv.Available() || !srv.Ready() || !srv.SupportsPairing("h1") {
		t.Fatal("server availability flags false")
	}
	if err := srv.EndDeviceSession(ctx, "s1"); err != nil {
		t.Fatalf("EndDeviceSession: %v", err)
	}

	// Live WebSocket connection presence & offline cancel hook.
	hs := httptest.NewServer(srv.Handler())
	defer hs.Close()
	wsURL := "ws" + strings.TrimPrefix(hs.URL, "http") + "/v1/ws"
	dialer := websocket.Dialer{Subprotocols: []string{Subprotocol}}
	devConn, _, err := dialer.Dial(wsURL, http.Header{"Authorization": {"Bearer dev-token"}})
	if err != nil {
		t.Fatalf("dial device: %v", err)
	}
	hostConn, _, err := dialer.Dial(wsURL, http.Header{"Authorization": {"Bearer host:h1:cred"}})
	if err != nil {
		t.Fatalf("dial host: %v", err)
	}
	defer hostConn.Close()

	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		hosts, devices := srv.ServingCounts()
		if hosts == 1 && devices == 1 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	hosts, devices := srv.ServingCounts()
	if hosts != 1 || devices != 1 || !srv.IsHostOnline(ctx, "h1") {
		t.Fatalf("counts = %d/%d", hosts, devices)
	}
	if online, known := srv.HostPresence("h1"); !online || !known {
		t.Fatalf("HostPresence = %v/%v", online, known)
	}
	if _, ok := srv.HostScopeConnection("h1"); !ok {
		t.Fatal("missing HostScopeConnection")
	}
	conns := srv.DeviceConnections("d1")
	if len(conns) != 1 {
		t.Fatalf("DeviceConnections = %d", len(conns))
	}
	if sid, ok := srv.DeviceConnectionSession("d1", conns[0].Ref); !ok || sid != "s1" {
		t.Fatalf("DeviceConnectionSession = %q/%v", sid, ok)
	}

	// Closing device triggers handleDeviceOffline -> query.CancelConnection.
	_ = devConn.Close()
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		q.mu.Lock()
		n := len(q.canceled)
		q.mu.Unlock()
		if n > 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	q.mu.Lock()
	if len(q.canceled) == 0 {
		t.Fatal("device close did not cancel query connection")
	}
	q.mu.Unlock()
}
