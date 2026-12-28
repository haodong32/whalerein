package ws

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// TestNilServerHelpersFailClosed proves every transport helper is safe on a
// nil receiver, so startup wiring cannot dereference a disabled transport.
func TestNilServerHelpersFailClosed(t *testing.T) {
	var server *Server
	server.SetAuthenticators(relayDeviceAuth{}, relayHostAuth{})
	server.SetInboundHandler(func(ServerMessage) {})
	server.SetHostDeviceGrants(nil)
	server.SetPresenceObserver(func(Principal, Ref, bool) {})
	server.SetBlocker(func(string, string) bool { return true })
	server.Publish("channel", nil, "", false, time.Time{})
	server.PublishWithCode("channel", nil, "", false, time.Time{}, 0)
	if server.PublishHostRequestAcknowledged(context.Background(), "channel", nil, "", time.Time{}, 0) {
		t.Fatal("nil server acknowledged a publish")
	}
	if server.Epoch() != "" || server.DrainUsage() != nil || server.LiveRefs(nil) != nil ||
		server.KickRefs(nil, 0, "") != nil || server.KickRef(Ref{}) ||
		server.KickQuotaSession("s") != 0 || server.KickQuotaDevice("d") != 0 ||
		server.IsHostOnline(context.Background(), "h") || server.Ready() || server.Available() ||
		server.SupportsPairing("h") || server.Blocked(Principal{}) {
		t.Fatal("nil server reported a capability")
	}
	if online, known := server.HostPresence("h"); online || known {
		t.Fatal("nil server reported presence")
	}
	if hosts, devices := server.ServingCounts(); hosts != 0 || devices != 0 {
		t.Fatal("nil server reported serving counts")
	}
	if server.ConnectedDeviceIDs() != nil || server.DeviceConnections("d") != nil {
		t.Fatal("nil server reported connections")
	}
	if _, ok := server.DeviceConnectionSession("d", store.ConnectionRef{}); ok {
		t.Fatal("nil server reported a device session")
	}
	if _, ok := server.HostScopeConnection("h"); ok {
		t.Fatal("nil server reported a Host scope")
	}
	if err := server.EndDeviceSession(context.Background(), "s"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil EndDeviceSession error = %v", err)
	}
	if _, err := server.PublishAndAwait(context.Background(), "h", nil, time.Second); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil PublishAndAwait error = %v", err)
	}
	if err := server.PublishMessage(context.Background(), ServerMessage{}); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil PublishMessage error = %v", err)
	}
	if err := server.PublishRequest(context.Background(), "h", nil); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil PublishRequest error = %v", err)
	}
	if err := server.PublishDeviceEvent(context.Background(), "h", "d", nil); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil PublishDeviceEvent error = %v", err)
	}
	if err := server.PublishValidatedDeviceEvent(context.Background(), "h", "d", nil); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil PublishValidatedDeviceEvent error = %v", err)
	}
	if err := server.PublishDeviceNotice(context.Background(), "h", "d", nil); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil PublishDeviceNotice error = %v", err)
	}
}

// TestPublisherArgumentValidation refuses malformed or misaddressed server
// replies before they reach the wire.
func TestPublisherArgumentValidation(t *testing.T) {
	server := newRelayTestServer(t)
	server.ConfigureRelay(RelayConfig{Transport: config.DefaultTransportEffective(), PublishTimeout: 50 * time.Millisecond})
	ctx := context.Background()

	if _, err := server.PublishAndAwait(ctx, "h", nil, time.Second); err == nil {
		t.Fatal("nil transient request accepted")
	}
	if _, err := server.PublishAndAwait(ctx, "h", &whalereinv1.HostRequest{}, time.Second); err == nil {
		t.Fatal("empty transient request id accepted")
	}
	server.relay.transient["busy"] = make(chan *whalereinv1.HostResult, 1)
	if _, err := server.PublishAndAwait(ctx, "h", &whalereinv1.HostRequest{RequestId: "busy"}, time.Second); err == nil {
		t.Fatal("duplicate transient request id accepted")
	}
	delete(server.relay.transient, "busy")

	if err := server.PublishRequest(ctx, "h", nil); err == nil {
		t.Fatal("nil Host request accepted")
	}
	if err := server.PublishRequest(ctx, "bad/id", &whalereinv1.HostRequest{}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("invalid Host id error = %v", err)
	}
	if err := server.PublishRequest(ctx, "h", &whalereinv1.HostRequest{HostId: "other"}); err == nil {
		t.Fatal("Host mismatch accepted")
	}
	if err := server.PublishRequest(ctx, "h", &whalereinv1.HostRequest{RequestId: "r"}); !errors.Is(err, ErrPublishNotAcknowledged) {
		t.Fatalf("unacknowledged Host request error = %v", err)
	}
	if err := server.PublishMessage(ctx, ServerMessage{Channel: "bad channel"}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("invalid channel message error = %v", err)
	}
	if err := server.PublishMessage(ctx, ServerMessage{Channel: HostRequestChannel("h")}); !errors.Is(err, ErrPublishNotAcknowledged) {
		t.Fatalf("unacknowledged Host request message error = %v", err)
	}

	if err := server.PublishDeviceEvent(ctx, "bad/id", "d", nil); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("invalid event ids error = %v", err)
	}
	if err := server.PublishDeviceEvent(ctx, "h", "d", []byte("not-protobuf")); !errors.Is(err, ErrPeerTransportUnsupported) {
		t.Fatalf("malformed event error = %v", err)
	}
	badEpoch, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch + 1})
	if err := server.PublishDeviceEvent(ctx, "h", "d", badEpoch); !errors.Is(err, ErrRelayEpoch) {
		t.Fatalf("bad epoch event error = %v", err)
	}
	foreign, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, DeviceId: "other"})
	if err := server.PublishDeviceEvent(ctx, "h", "d", foreign); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign event error = %v", err)
	}
	valid, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, DeviceId: "d"})
	if err := server.PublishDeviceEvent(ctx, "h", "d", valid); err != nil {
		t.Fatalf("valid event error = %v", err)
	}
	if err := server.PublishValidatedDeviceEvent(ctx, "bad/id", "d", nil); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("validated event ids error = %v", err)
	}
	if err := server.PublishValidatedDeviceEvent(ctx, "h", "d", valid); err != nil {
		t.Fatalf("validated event error = %v", err)
	}

	if err := server.PublishDeviceNotice(ctx, "bad/id", "d", nil); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("notice ids error = %v", err)
	}
	if err := server.PublishDeviceNotice(ctx, "h", "d", nil); err == nil {
		t.Fatal("nil notice accepted")
	}
	if err := server.PublishDeviceNotice(ctx, "h", "d", &whalereinv1.RequestStateNotice{}); err == nil {
		t.Fatal("empty notice request accepted")
	}
	if err := server.PublishDeviceNotice(ctx, "h", "d", &whalereinv1.RequestStateNotice{RequestId: "r", HostId: "other", RelayVersion: RelayEpoch}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("notice host mismatch error = %v", err)
	}
	if err := server.PublishDeviceNotice(ctx, "h", "d", &whalereinv1.RequestStateNotice{RequestId: "r", DeviceId: "other", RelayVersion: RelayEpoch}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("notice device mismatch error = %v", err)
	}
	if err := server.PublishDeviceNotice(ctx, "h", "d", &whalereinv1.RequestStateNotice{RequestId: "r", RelayVersion: RelayEpoch + 1}); !errors.Is(err, ErrRelayEpoch) {
		t.Fatalf("notice epoch error = %v", err)
	}
	oversized := &whalereinv1.RequestStateNotice{RequestId: "r", RelayVersion: RelayEpoch, CommandId: strings.Repeat("x", int(server.relay.transport.EnvelopeBytes)+1)}
	if err := server.PublishDeviceNotice(ctx, "h", "d", oversized); !errors.Is(err, ErrMessageBudget) {
		t.Fatalf("oversized notice error = %v", err)
	}
	if err := server.PublishDeviceNotice(ctx, "h", "d", &whalereinv1.RequestStateNotice{RequestId: "r", RelayVersion: RelayEpoch}); err != nil {
		t.Fatalf("valid notice error = %v", err)
	}

	if err := server.PublishRequestReceipt(ctx, "bad/id", "d", &whalereinv1.RequestReceipt{RequestId: "r"}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("receipt ids error = %v", err)
	}
	if err := server.PublishRequestReceipt(ctx, "h", "d", nil); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("nil receipt error = %v", err)
	}
	if err := server.PublishRequestReceipt(ctx, "h", "d", &whalereinv1.RequestReceipt{}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("empty receipt error = %v", err)
	}
	if err := server.PublishRequestReceipt(ctx, "h", "d", &whalereinv1.RequestReceipt{RequestId: "r"}); err != nil {
		t.Fatalf("valid receipt error = %v", err)
	}
	for _, requestID := range []string{"req/1", "req+1", "req#1", "req*1"} {
		if err := server.PublishRequestReceipt(ctx, "h", "d", &whalereinv1.RequestReceipt{RequestId: requestID}); err != nil {
			t.Fatalf("receipt request id %q = %v", requestID, err)
		}
		if err := server.PublishRequestState(ctx, "h", "d", &whalereinv1.RequestState{RequestId: requestID}); err != nil {
			t.Fatalf("state request id %q = %v", requestID, err)
		}
	}
	if err := server.PublishRequestReceipt(ctx, "h:1", "d", &whalereinv1.RequestReceipt{RequestId: "r"}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("receipt colon Host id accepted: %v", err)
	}
	if err := server.PublishRequestReceipt(ctx, "h", "d+1", &whalereinv1.RequestReceipt{RequestId: "r"}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("receipt delimiter Device id accepted: %v", err)
	}
	if err := server.PublishRequestReceipt(ctx, "h", "d", &whalereinv1.RequestReceipt{RequestId: "bad|id"}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("receipt pipe request id accepted: %v", err)
	}
	if err := server.PublishRequestState(ctx, "h", "d", nil); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("nil state error = %v", err)
	}
	if err := server.PublishRequestState(ctx, "h", "d", &whalereinv1.RequestState{RequestId: "r"}); err != nil {
		t.Fatalf("valid state error = %v", err)
	}
	if err := server.PublishRequestStateError(ctx, "h", "d", "r", 0, ReplyHint{}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("zero state error code accepted: %v", err)
	}
	if err := server.PublishRequestStateError(ctx, "h", "d", "r", 404, ReplyHint{}); err != nil {
		t.Fatalf("state error reply = %v", err)
	}
	// request_id is the frame correlation, not a channel segment: opaque
	// request ids keep the channel punctuation ("/", "#", "+", "*").
	for _, requestID := range []string{"r", "req/1", "req+1", "req#1", "req*1"} {
		if err := server.PublishHeartbeatAck(ctx, "h", "d", requestID); err != nil {
			t.Fatalf("heartbeat ack id %q = %v", requestID, err)
		}
		if err := server.PublishHeartbeatAckStatus(ctx, "h", "d", requestID, 404, ReplyHint{}); err != nil {
			t.Fatalf("heartbeat status id %q = %v", requestID, err)
		}
		if err := server.PublishRequestStateError(ctx, "h", "d", requestID, 409, ReplyHint{}); err != nil {
			t.Fatalf("state error id %q = %v", requestID, err)
		}
		if err := server.PublishRequestReceiptError(ctx, "h", "d", requestID, 503, ReplyHint{}); err != nil {
			t.Fatalf("receipt error id %q = %v", requestID, err)
		}
	}
	// Host and Device ids are channel segments, so channel delimiters and the
	// bearer colon remain rejected there.
	for _, tc := range []struct {
		name, hostID, deviceID, requestID string
	}{
		{"host plus", "h+1", "d", "r"},
		{"host slash", "h/1", "d", "r"},
		{"host colon", "h:1", "d", "r"},
		{"device plus", "h", "d+1", "r"},
		{"device hash", "h", "d#1", "r"},
		{"request pipe", "h", "d", "bad|id"},
		{"request space", "h", "d", "bad id"},
	} {
		if err := server.PublishHeartbeatAck(ctx, tc.hostID, tc.deviceID, tc.requestID); !errors.Is(err, ErrInvalidChannel) {
			t.Fatalf("%s accepted: %v", tc.name, err)
		}
	}
	// A device id is not part of the Host bearer, so ':' stays valid there.
	if err := server.PublishHeartbeatAck(ctx, "h", "d:1", "req/1"); err != nil {
		t.Fatalf("device colon + opaque request id = %v", err)
	}
	if err := server.PublishHeartbeatAck(ctx, "h", "d", "r"); err != nil {
		t.Fatalf("heartbeat ack = %v", err)
	}
	if err := server.PublishHeartbeatAckStatus(ctx, "h", "d", "r", 0, ReplyHint{}); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("zero heartbeat status accepted: %v", err)
	}
	if err := server.PublishHeartbeatAckStatus(ctx, "h", "d", "r", 503, ReplyHint{}); err != nil {
		t.Fatalf("heartbeat status = %v", err)
	}
}

// TestPublishAndAwaitRoundTripsTheHostResult proves the transient request path
// publishes an acknowledged Host request and resolves the matching HostResult.
func TestPublishAndAwaitRoundTripsTheHostResult(t *testing.T) {
	server := newRelayTestServer(t)
	server.ConfigureRelay(RelayConfig{Transport: config.DefaultTransportEffective(), PublishTimeout: time.Second})
	if err := server.BindHandlers(context.Background(), Handlers{}); err != nil {
		t.Fatal(err)
	}
	defer server.ShutdownRelay()
	url := newTestURL(t, server)

	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	done := make(chan *whalereinv1.HostResult, 1)
	fail := make(chan error, 1)
	go func() {
		result, err := server.PublishAndAwait(context.Background(), "h",
			&whalereinv1.HostRequest{RequestId: "req-1", HostId: "h", Kind: whalereinv1.RequestKind_REQUEST_KIND_QUERY}, 3*time.Second)
		if err != nil {
			fail <- err
			return
		}
		done <- result
	}()

	delivery := readDeliverOn(t, host, HostRequestChannel("h"))
	var request whalereinv1.HostRequest
	if err := proto.Unmarshal(delivery.Body, &request); err != nil {
		t.Fatal(err)
	}
	if request.GetRelayVersion() != RelayEpoch || request.GetRequestId() != "req-1" {
		t.Fatalf("relayed request = %s", request.String())
	}
	// The Host acknowledges the delivery so the publish completes.
	writeFrame(t, host, Frame{Type: TypeAck, MessageID: delivery.MessageID})

	result, _ := proto.Marshal(&whalereinv1.HostResult{
		RequestId: "req-1", HostId: "h", RelayVersion: RelayEpoch,
		Status: whalereinv1.OnlineStatus_succeeded, ResultBody: []byte("answer"),
	})
	writeFrame(t, host, Frame{Type: TypePublish, MessageID: 2, Channel: HostResultChannel("h"), Body: result})

	select {
	case err := <-fail:
		t.Fatalf("PublishAndAwait: %v", err)
	case got := <-done:
		if got.GetResultBody()[0] != 'a' {
			t.Fatalf("result = %+v", got)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("transient request did not resolve")
	}
}

// TestPublishAndAwaitTimesOutAndHonorsCancellation proves a Host that
// acknowledges but never answers cannot pin the caller past its budget.
func TestPublishAndAwaitTimesOutAndHonorsCancellation(t *testing.T) {
	server := newRelayTestServer(t)
	server.ConfigureRelay(RelayConfig{Transport: config.DefaultTransportEffective(), PublishTimeout: time.Second})
	if err := server.BindHandlers(context.Background(), Handlers{}); err != nil {
		t.Fatal(err)
	}
	defer server.ShutdownRelay()
	url := newTestURL(t, server)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	readAndAck := func() {
		t.Helper()
		delivery := readDeliverOn(t, host, HostRequestChannel("h"))
		writeFrame(t, host, Frame{Type: TypeAck, MessageID: delivery.MessageID})
	}

	timedOut := make(chan error, 1)
	go func() {
		_, err := server.PublishAndAwait(context.Background(), "h",
			&whalereinv1.HostRequest{RequestId: "req-timeout", HostId: "h"}, 100*time.Millisecond)
		timedOut <- err
	}()
	readAndAck()
	if err := <-timedOut; !errors.Is(err, ErrTimeout) {
		t.Fatalf("timeout error = %v", err)
	}

	ctx, cancel := context.WithCancel(context.Background())
	cancelled := make(chan error, 1)
	go func() {
		_, err := server.PublishAndAwait(ctx, "h",
			&whalereinv1.HostRequest{RequestId: "req-cancel", HostId: "h"}, 3*time.Second)
		cancelled <- err
	}()
	readAndAck()
	// Wait for the server to process the acknowledgement (its per-connection
	// loop is ordered) before cancelling the caller's context.
	writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: 99, Channel: "presence/h"})
	for {
		if ack := readFrame(t, host, TypeAck); ack.MessageID == 99 {
			break
		}
	}
	cancel()
	if err := <-cancelled; !errors.Is(err, context.Canceled) {
		t.Fatalf("cancellation error = %v", err)
	}
}

// TestRelayDispatchDropsMalformedAndUnhandledMessages proves a bad or
// unhandled frame is bounded and logged instead of crashing or fanning out.
func TestRelayDispatchDropsMalformedAndUnhandledMessages(t *testing.T) {
	server := newRelayTestServer(t)
	// No handlers at all: every lane is dropped without a panic.
	server.handleRelayMessage(ServerMessage{Channel: "bogus"})
	server.handleRelayMessage(ServerMessage{Channel: DeviceQueryChannel("h", "d")})
	server.handleRelayMessage(ServerMessage{Channel: DeviceCommandChannel("h", "d")})
	server.handleRelayMessage(ServerMessage{Channel: SelfStatusReplyChannel("h")})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: []byte("bad")})

	var results, events, readies int
	server.BindHandlers(context.Background(), Handlers{
		Result: func(context.Context, string, *whalereinv1.HostResult) error { results++; return errors.New("rejected") },
		Event:  func(context.Context, string, []byte) error { events++; return errors.New("rejected") },
		Ready:  func(context.Context, string, *whalereinv1.HostReady) error { readies++; return errors.New("rejected") },
	})
	defer server.ShutdownRelay()

	server.handleRelayMessage(ServerMessage{Channel: "bogus"})
	server.handleRelayMessage(ServerMessage{Channel: DeviceQueryChannel("h", "d")})
	server.handleRelayMessage(ServerMessage{Channel: DeviceCommandChannel("h", "d")})
	server.handleRelayMessage(ServerMessage{Channel: HostEventChannel("h"), Body: []byte("bad")})

	badEpochResult, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch + 1})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: badEpochResult})
	foreignResult, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch, HostId: "other", RequestId: "r"})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: foreignResult})
	unhandledResult, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch, RequestId: "r"})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: unhandledResult})
	if results != 1 {
		t.Fatalf("result handler calls = %d", results)
	}

	failedReady, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch, HostId: "h", Status: whalereinv1.OnlineStatus_failed})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: failedReady})
	shortReady, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch, HostId: "h", Status: whalereinv1.OnlineStatus_succeeded})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: shortReady})
	badReadyBody, _ := proto.Marshal(&whalereinv1.HostResult{
		RelayVersion: RelayEpoch, HostId: "h", Status: whalereinv1.OnlineStatus_succeeded,
		ProtocolVersion: config.MinSupportedProtocolVersion, ResultBody: []byte{0xff},
	})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: badReadyBody})
	noAdvertisement, _ := proto.Marshal(&whalereinv1.HostResult{
		RelayVersion: RelayEpoch, HostId: "h", Status: whalereinv1.OnlineStatus_succeeded,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		ResultBody:      mustMarshal(t, &whalereinv1.HostReady{HostId: "h", RelayVersion: RelayEpoch}),
	})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: noAdvertisement})
	mismatchedReady, _ := proto.Marshal(&whalereinv1.HostResult{
		RelayVersion: RelayEpoch, HostId: "h", Status: whalereinv1.OnlineStatus_succeeded,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		ResultBody: mustMarshal(t, &whalereinv1.HostReady{
			HostId: "other", RelayVersion: RelayEpoch,
			Receive: accessReceiveAdvertisement(config.DefaultTransportEffective(), 1),
		}),
	})
	server.handleRelayMessage(ServerMessage{Channel: HostResultChannel("h"), Body: mismatchedReady})
	if readies != 0 {
		t.Fatalf("ready handler ran for an invalid readiness: %d", readies)
	}

	server.handleRelayMessage(ServerMessage{Channel: SelfStatusReplyChannel("h"), Body: []byte("bad")})
	noProtocol, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch, HostId: "h"})
	server.handleRelayMessage(ServerMessage{Channel: SelfStatusReplyChannel("h"), Body: noProtocol})
	wrongHost, _ := proto.Marshal(&whalereinv1.HostResult{
		RelayVersion: RelayEpoch, HostId: "other", ProtocolVersion: config.MinSupportedProtocolVersion,
	})
	server.handleRelayMessage(ServerMessage{Channel: SelfStatusReplyChannel("h"), Body: wrongHost})
	validSelfStatus, _ := proto.Marshal(&whalereinv1.HostResult{
		RelayVersion: RelayEpoch, HostId: "h", ProtocolVersion: config.MinSupportedProtocolVersion,
	})
	server.handleRelayMessage(ServerMessage{Channel: SelfStatusReplyChannel("h"), Body: validSelfStatus})

	badEvent, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch + 1, HostId: "h"})
	server.handleRelayMessage(ServerMessage{Channel: HostEventChannel("h"), Body: badEvent})
	validEvent, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, HostId: "h"})
	server.handleRelayMessage(ServerMessage{Channel: HostEventChannel("h"), Body: validEvent})
	if events != 1 {
		t.Fatalf("event handler calls = %d", events)
	}
}

// readDeliverOn drains presence and control deliveries until the requested
// channel arrives, acknowledging reliable frames it skips.
func readDeliverOn(t *testing.T, socket *websocket.Conn, channel string) Frame {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			t.Fatalf("read delivery on %q: %v", channel, err)
		}
		frame, err := Decode(raw, MaxFrameSize)
		if err != nil {
			t.Fatal(err)
		}
		if frame.Type != TypeDeliver {
			continue
		}
		if frame.Channel == channel {
			return frame
		}
		if frame.MessageID != 0 {
			writeFrame(t, socket, Frame{Type: TypeAck, MessageID: frame.MessageID})
		}
	}
}

func mustMarshal(t *testing.T, message proto.Message) []byte {
	t.Helper()
	raw, err := proto.Marshal(message)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

// TestRegistryKickHelpersAndAccessors exercises the live-connection accessors
// and every kick shape a revocation receipt can use.
func TestRegistryKickHelpersAndAccessors(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	url := newTestURL(t, server)
	host := dial(t, url, "host:h:host-credential")
	device := dial(t, url, "device-token")
	waitConnections(t, server, 2)

	if hosts, devices := server.ServingCounts(); hosts != 1 || devices != 1 {
		t.Fatalf("serving counts = %d/%d", hosts, devices)
	}
	if ids := server.ConnectedDeviceIDs(); !ids["d"] || len(ids) != 1 {
		t.Fatalf("connected devices = %+v", ids)
	}
	if got := server.Registry().PrincipalConnections(Principal{Kind: KindDevice, DeviceID: "d"}); got != 1 {
		t.Fatalf("device principal connections = %d", got)
	}
	if refs := server.LiveRefs(func(p Principal) bool { return p.Kind == KindHost }); len(refs) != 1 {
		t.Fatalf("Host refs = %+v", refs)
	}
	if refs := server.KickRefs(func(Principal) bool { return false }, CloseRevoked, "none"); len(refs) != 0 {
		t.Fatalf("nonmatching kick refs = %+v", refs)
	}
	if server.KickRef(Ref{}) {
		t.Fatal("invalid ref was kicked")
	}
	refs := server.LiveRefs(func(p Principal) bool { return p.Kind == KindDevice })
	if len(refs) != 1 {
		t.Fatalf("device refs = %+v", refs)
	}
	if !server.KickRef(refs[0]) {
		t.Fatal("KickRef did not close the live instance")
	}
	waitConnections(t, server, 1)
	if server.KickRef(refs[0]) {
		t.Fatal("KickRef closed an already removed instance")
	}

	// Unsubscribing a channel removes it from the connection's owned set and
	// stops delivery without closing the socket.
	writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "presence/h"})
	_ = readFrame(t, host, TypeAck)
	writeFrame(t, host, Frame{Type: TypeUnsubscribe, MessageID: 2, Channel: "presence/h"})
	if ack := readFrame(t, host, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("unsubscribe ack = %+v", ack)
	}

	if kicked := server.KickHost("h"); kicked != 1 {
		t.Fatalf("KickRefs/KickHost closed %d", kicked)
	}
	waitConnections(t, server, 0)
	if _, ok := server.Registry().HostConnection("h"); ok {
		t.Fatal("HostConnection returned a closed Host")
	}
	if _, ok := server.Registry().HostScopeConnection("h"); ok {
		t.Fatal("HostScopeConnection returned a closed Host")
	}
	if _, ok := server.Registry().DeviceConnectionSession("d", store.ConnectionRef{}); ok {
		t.Fatal("DeviceConnectionSession accepted an empty ref")
	}
	if _, ok := server.Registry().DeviceConnectionSession("", store.ConnectionRef{Epoch: "e", ID: 1}); ok {
		t.Fatal("DeviceConnectionSession accepted an empty device")
	}
	_ = device.CloseNow()
}

func TestKickHostPreservesZeroRTTDeviceConnections(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	url := newTestURL(t, server)

	host := dial(t, url, "host:h:host-credential")
	defer host.CloseNow()
	device := dial(t, url+"?host_id=h", "device-token")
	defer device.CloseNow()
	waitConnections(t, server, 2)

	// Re-enrollment or eviction kicks the Host connection, while 0-RTT Device
	// connections carrying the same HostID remain open for selective scope drops.
	if kicked := server.KickHost("h"); kicked != 1 {
		t.Fatalf("KickHost closed %d connections, want 1", kicked)
	}
	waitConnections(t, server, 1)
	if _, ok := server.Registry().HostConnection("h"); ok {
		t.Fatal("HostConnection still present after KickHost")
	}
	if ids := server.ConnectedDeviceIDs(); !ids["d"] || len(ids) != 1 {
		t.Fatalf("connected devices after KickHost = %+v, want only d", ids)
	}

	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("0-RTT device subscribe ack after KickHost = %+v, want OK", ack)
	}
}

// TestServerValidationHandshakesAndServe proves the transport refuses a partial
// or invalid configuration and maps handshake refusals to HTTP statuses.
func TestServerValidationHandshakesAndServe(t *testing.T) {
	if _, err := New(Config{}, nil, relayHostAuth{}, nil); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("nil device authenticator error = %v", err)
	}
	if _, err := New(Config{}, relayDeviceAuth{}, nil, nil); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("nil Host authenticator error = %v", err)
	}
	if _, err := New(Config{MaxFrame: MaxFrameSize + 1}, relayDeviceAuth{}, relayHostAuth{}, nil); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("oversize max frame error = %v", err)
	}
	if _, err := New(Config{PingInterval: time.Second, IdleTimeout: time.Second}, relayDeviceAuth{}, relayHostAuth{}, nil); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("idle <= ping error = %v", err)
	}
	if _, err := New(Config{MaxConnectionsPerIP: -1, MaxConnectionsPerPrincipal: -1}, relayDeviceAuth{}, relayHostAuth{}, nil); err != nil {
		t.Fatalf("defaults error = %v", err)
	}
	if _, err := NewUnbound(Config{MaxFrame: MaxFrameSize + 1}, nil); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("unbound oversize error = %v", err)
	}

	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	dialStatus := func(header http.Header, subprotocols []string) int {
		t.Helper()
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		socket, response, err := websocket.Dial(ctx, url, &websocket.DialOptions{Subprotocols: subprotocols, HTTPHeader: header})
		if socket != nil {
			_ = socket.CloseNow()
		}
		if response == nil {
			t.Fatalf("no HTTP response: %v", err)
		}
		return response.StatusCode
	}
	if status := dialStatus(http.Header{"Authorization": {"Bearer device-token"}}, nil); status != http.StatusBadRequest {
		t.Fatalf("missing subprotocol status = %d", status)
	}
	if status := dialStatus(http.Header{"Authorization": {"device-token"}}, []string{Subprotocol}); status != http.StatusUnauthorized {
		t.Fatalf("missing bearer status = %d", status)
	}
	if status := dialStatus(http.Header{"Authorization": {"Bearer host:h"}}, []string{Subprotocol}); status != http.StatusUnauthorized {
		t.Fatalf("malformed Host token status = %d", status)
	}
	if status := dialStatus(http.Header{"Authorization": {"Bearer host::cred"}}, []string{Subprotocol}); status != http.StatusUnauthorized {
		t.Fatalf("empty Host id status = %d", status)
	}
	if status := dialStatus(http.Header{"Authorization": {"Bearer host:h:wrong"}}, []string{Subprotocol}); status != http.StatusUnauthorized {
		t.Fatalf("wrong Host credential status = %d", status)
	}
	if status := dialStatus(http.Header{"Authorization": {"Bearer unknown-token"}}, []string{Subprotocol}); status != http.StatusUnauthorized {
		t.Fatalf("unknown device token status = %d", status)
	}

	// A Host identity that disagrees with the requested id is refused.
	mismatched := &mismatchedHostAuth{}
	mismatchServer, err := New(Config{MaxFrame: MaxFrameSize}, relayDeviceAuth{}, mismatched, nil)
	if err != nil {
		t.Fatal(err)
	}
	mismatchHTTP := httptest.NewServer(mismatchServer.Handler())
	defer mismatchHTTP.Close()
	mismatchURL := "ws" + strings.TrimPrefix(mismatchHTTP.URL, "http") + "/v1/ws"
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	_, response, err := websocket.Dial(ctx, mismatchURL, &websocket.DialOptions{
		Subprotocols: []string{Subprotocol},
		HTTPHeader:   http.Header{"Authorization": {"Bearer host:h:cred"}},
	})
	if err == nil || response == nil || response.StatusCode != http.StatusUnauthorized {
		t.Fatalf("mismatched Host identity = %v, status %v", err, response)
	}

	if got := clientIP(&http.Request{RemoteAddr: "198.51.100.9"}); got != "198.51.100.9" {
		t.Fatalf("clientIP without port = %q", got)
	}
	if principalKey(Principal{Kind: "other"}) != "other" {
		t.Fatalf("unknown principal key = %q", principalKey(Principal{Kind: "other"}))
	}

	// Serve owns a real listener and shuts down cleanly when its context ends.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	serveServer := newTestServer(t, newAuthFixture())
	serveCtx, stop := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- serveServer.Serve(serveCtx, listener) }()
	time.Sleep(20 * time.Millisecond)
	stop()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("Serve: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("Serve did not stop")
	}
}

type mismatchedHostAuth struct{}

func (mismatchedHostAuth) AuthenticateHost(context.Context, string, string) (HostIdentity, error) {
	return HostIdentity{HostID: "someone-else"}, nil
}

// TestFrameStringAndBodyValidation covers the diagnostic rendering and the
// per-channel body validation that guards an ACK with status zero.
func TestFrameStringAndBodyValidation(t *testing.T) {
	server := newRelayTestServer(t)
	for _, frameType := range []uint8{TypeSubscribe, TypeUnsubscribe, TypePublish, TypeDeliver, TypeAck, TypeReauth, 0xff} {
		if (Frame{Type: frameType}).String() == "" {
			t.Fatalf("frame type %d rendered empty", frameType)
		}
	}
	server.Publish("host/h/result", nil, "", false, time.Time{})
	if parsed, err := ParseChannel(HostResultChannel("h")); err != nil || parsed.HostID != "h" {
		t.Fatalf("parse result channel = %+v, %v", parsed, err)
	}
	for _, channel := range []string{"", "host", "host/h", "host//request", "presence/", "unknown/h/x", "host/h/device/d/unknown"} {
		if _, err := ParseChannel(channel); err == nil {
			t.Fatalf("invalid channel %q parsed", channel)
		}
	}
	if transportCodeOf(errors.New("plain")) != "transport_error" {
		t.Fatal("untyped error code mismatch")
	}
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelHost, Verb: VerbResult, HostID: "h"}, []byte("bad"), ""); !errors.Is(err, ErrShortFrame) {
		t.Fatalf("bad result body error = %v", err)
	}
	badResult, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch + 1})
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelHost, Verb: VerbResult, HostID: "h"}, badResult, ""); !errors.Is(err, ErrRelayEpoch) {
		t.Fatalf("bad result epoch error = %v", err)
	}
	foreignResult, _ := proto.Marshal(&whalereinv1.HostResult{RelayVersion: RelayEpoch, HostId: "other"})
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelHost, Verb: VerbResult, HostID: "h"}, foreignResult, ""); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign result error = %v", err)
	}
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelHost, Verb: VerbEvent, HostID: "h"}, []byte("bad"), ""); !errors.Is(err, ErrShortFrame) {
		t.Fatalf("bad event body error = %v", err)
	}
	badDeviceEvent, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, DeviceId: "other"})
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelDevice, Verb: VerbEvent, HostID: "h", DeviceID: "d"}, badDeviceEvent, ""); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign device event error = %v", err)
	}
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelDevice, Verb: VerbCommand, HostID: "h", DeviceID: "d"}, []byte("bad"), ""); !errors.Is(err, ErrShortFrame) {
		t.Fatalf("bad command body error = %v", err)
	}
	foreignCommand, _ := proto.Marshal(&whalereinv1.HostRequest{RelayVersion: RelayEpoch, HostId: "other"})
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelDevice, Verb: VerbCommand, HostID: "h", DeviceID: "d"}, foreignCommand, ""); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign command error = %v", err)
	}
	foreignDeviceCommand, _ := proto.Marshal(&whalereinv1.HostRequest{RelayVersion: RelayEpoch, DeviceId: "other"})
	if err := server.validatePublishedBody(ParsedChannel{Kind: ChannelDevice, Verb: VerbCommand, HostID: "h", DeviceID: "d"}, foreignDeviceCommand, ""); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign device command error = %v", err)
	}
	for _, verb := range []string{VerbRead, VerbHeartbeat} {
		channel := ParsedChannel{Kind: ChannelDevice, Verb: verb, HostID: "h", DeviceID: "d"}
		if err := server.validatePublishedBody(channel, nil, "req-1"); err != nil {
			t.Fatalf("%s empty body with correlation error = %v", verb, err)
		}
		if err := server.validatePublishedBody(channel, nil, ""); !errors.Is(err, ErrShortFrame) {
			t.Fatalf("%s empty correlation error = %v", verb, err)
		}
		if err := server.validatePublishedBody(channel, []byte("unexpected"), "req-1"); !errors.Is(err, ErrShortFrame) {
			t.Fatalf("%s non-empty body error = %v", verb, err)
		}
	}
}

// TestAuthorizeChannelRejectsUnscopedPrincipals covers the defensive branches
// that a forged or empty principal would reach.
func TestAuthorizeChannelRejectsUnscopedPrincipals(t *testing.T) {
	device := relayDeviceAuth{}
	ctx := context.Background()
	if err := authorizeChannel(ctx, device, Principal{Kind: KindHost}, HostPresenceChannel("h"), DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("empty Host id error = %v", err)
	}
	if err := authorizeChannel(ctx, device, Principal{Kind: KindDevice}, "host/h/device/d/event", DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("empty Device id error = %v", err)
	}
	if err := authorizeChannel(ctx, device, Principal{Kind: "unknown", DeviceID: "d"}, DeviceEventChannel("h", "d"), DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("unknown principal error = %v", err)
	}
	if err := authorizeChannel(ctx, nil, Principal{Kind: KindHost, HostID: "h"}, DevicePresenceChannel("d"), DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("presence without grant checker error = %v", err)
	}
	if err := authorizeChannel(ctx, nil, Principal{Kind: KindDevice, DeviceID: "d"}, HostPresenceChannel("h"), DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("Host presence without authenticator error = %v", err)
	}
	if err := hostDeviceGrant(ctx, nil, "h", "d"); !errors.Is(err, ErrForbidden) {
		t.Fatalf("nil grant checker error = %v", err)
	}
	if err := hostDeviceGrant(ctx, failingGrants{}, "h", ""); !errors.Is(err, ErrForbidden) {
		t.Fatalf("empty grant device error = %v", err)
	}
	if err := hostDeviceGrant(ctx, failingGrants{}, "h", "d"); !errors.Is(err, ErrForbidden) {
		t.Fatalf("denied grant error = %v", err)
	}
	if err := hostDeviceGrant(ctx, failingGrants{unavailable: true}, "h", "d"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("unavailable grant error = %v", err)
	}
	if channels := presenceChannels(Principal{Kind: "unknown"}); channels != nil {
		t.Fatalf("unknown principal presence = %+v", channels)
	}
}

type failingGrants struct{ unavailable bool }

func (f failingGrants) HostHasDeviceGrant(context.Context, string, string) error {
	if f.unavailable {
		return ErrUnavailable
	}
	return ErrForbidden
}

// TestAccessReadyAdvertisementIsBoundedAndDeduplicated proves the readiness
// advertisement is prepared, deduplicated per fingerprint and delivered to the
// exact Host over the acknowledged request lane.
func TestAccessReadyAdvertisementIsBoundedAndDeduplicated(t *testing.T) {
	server := newRelayTestServer(t)
	server.ConfigureRelay(RelayConfig{Transport: config.DefaultTransportEffective(), PublishTimeout: 2 * time.Second})
	if err := server.BindHandlers(context.Background(), Handlers{}); err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	server.publishAccessReady("", accessReceiveAdvertisement(config.DefaultTransportEffective(), 1))
	server.publishAccessReady("h", nil)

	advertisement := accessReceiveAdvertisement(config.DefaultTransportEffective(), 3)
	server.publishAccessReady("h", advertisement)
	delivery := readDeliverOn(t, host, HostRequestChannel("h"))
	var request whalereinv1.HostRequest
	if err := proto.Unmarshal(delivery.Body, &request); err != nil {
		t.Fatal(err)
	}
	if request.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_ACCESS_READY {
		t.Fatalf("advertisement kind = %s", request.GetKind())
	}
	writeFrame(t, host, Frame{Type: TypeAck, MessageID: delivery.MessageID})

	// The same fingerprint is recorded once; publishAccessReady returns before
	// starting any new readiness work.
	server.publishAccessReady("h", advertisement)
	server.relay.advertisedMu.Lock()
	fingerprint := server.relay.advertised["h"]
	server.relay.advertisedMu.Unlock()
	if fingerprint == "" {
		t.Fatal("advertised fingerprint was not recorded")
	}

	// A changed generation is a new advertisement.
	server.publishAccessReady("h", accessReceiveAdvertisement(config.DefaultTransportEffective(), 4))
	delivery = readDeliverOn(t, host, HostRequestChannel("h"))
	writeFrame(t, host, Frame{Type: TypeAck, MessageID: delivery.MessageID})

	// Closing the Host clears its advertised fingerprint.
	_ = host.CloseNow()
	waitConnections(t, server, 0)
	server.relay.advertisedMu.Lock()
	remaining := len(server.relay.advertised)
	server.relay.advertisedMu.Unlock()
	if remaining != 0 {
		t.Fatalf("advertised fingerprints after close = %d", remaining)
	}

	// Readiness work is refused after shutdown.
	server.ShutdownRelay()
	if server.startReadinessWork(readyWorkKey{hostID: "h", kind: "ready"}, time.Second, func(context.Context) {}) {
		t.Fatal("readiness work started after shutdown")
	}
}

// TestVerifyAndRememberReadyFailsClosed covers the verification dependency and
// proof refusal branches of a Host readiness result.
func TestVerifyAndRememberReadyFailsClosed(t *testing.T) {
	server := newRelayTestServer(t)
	ready := &whalereinv1.HostReady{HostId: "h"}
	if err := server.verifyAndRememberReady("h", ready); err == nil {
		t.Fatal("readiness without handlers was accepted")
	}
	server.BindHandlers(context.Background(), Handlers{
		VerifyReady: func(context.Context, string, *whalereinv1.HostReady) error { return errors.New("bad proof") },
		RememberKey: func(context.Context, string, []byte) error { return nil },
	})
	defer server.ShutdownRelay()
	ready.IdentityEd25519PublicKey = make([]byte, 32)
	ready.IdentityPqPublicKey = make([]byte, identity.PublicKeySize-32)
	if err := server.verifyAndRememberReady("h", ready); err == nil {
		t.Fatal("refused readiness proof was remembered")
	}
}

type eventPublisher struct {
	published int
	err       error
}

func (p *eventPublisher) PublishDeviceEvent(context.Context, string, string, []byte) error {
	p.published++
	return p.err
}

// TestEventRouterRejectsMalformedAndUnauthorizedEvents covers the admission,
// scope and epoch refusal branches before any Device fan-out.
func TestEventRouterRejectsMalformedAndUnauthorizedEvents(t *testing.T) {
	if _, err := NewEventRouter(EventRouterDependencies{}); err == nil {
		t.Fatal("router without admission was built")
	}
	if _, err := NewEventRouter(EventRouterDependencies{Admission: stubEventAdmission{allow: true, known: true}}); err == nil {
		t.Fatal("router without publisher was built")
	}
	publisher := &eventPublisher{}
	router, err := NewEventRouter(EventRouterDependencies{
		Admission: stubEventAdmission{allow: true, known: true},
		Publisher: publisher,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	if err := router.Handle(ctx, "", nil); err == nil {
		t.Fatal("event without a Host id was accepted")
	}
	if err := router.Handle(ctx, "h", []byte("bad")); err == nil {
		t.Fatal("malformed event was accepted")
	}
	foreign, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, HostId: "other", DeviceId: "d"})
	if err := router.Handle(ctx, "h", foreign); err == nil {
		t.Fatal("foreign event was accepted")
	}
	noDevice, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, HostId: "h"})
	if err := router.Handle(ctx, "h", noDevice); err == nil {
		t.Fatal("event without a Device id was accepted")
	}

	denied, _ := NewEventRouter(EventRouterDependencies{
		Admission: stubEventAdmission{allow: false, known: true}, Publisher: publisher,
	})
	valid, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, HostId: "h", DeviceId: "d"})
	if err := denied.Handle(ctx, "h", valid); err != nil || publisher.published != 0 {
		t.Fatalf("denied event err=%v published=%d", err, publisher.published)
	}
	unknown, _ := NewEventRouter(EventRouterDependencies{
		Admission: stubEventAdmission{allow: false, known: false}, Publisher: publisher,
	})
	if err := unknown.Handle(ctx, "h", valid); err != nil || publisher.published != 0 {
		t.Fatalf("unknown grant event err=%v published=%d", err, publisher.published)
	}
	badEpoch, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch + 1, HostId: "h", DeviceId: "d"})
	if err := router.Handle(ctx, "h", badEpoch); !errors.Is(err, ErrRelayEpoch) {
		t.Fatalf("bad epoch event error = %v", err)
	}
	if err := router.Handle(ctx, "h", valid); err != nil || publisher.published != 1 {
		t.Fatalf("valid event err=%v published=%d", err, publisher.published)
	}
	publisher.err = errors.New("device lane full")
	if err := router.Handle(ctx, "h", valid); err == nil {
		t.Fatal("publish failure was reported as success")
	}
}

type unavailableDeviceAuth struct{ relayDeviceAuth }

func (unavailableDeviceAuth) AuthenticateDeviceToken(context.Context, string) (DeviceIdentity, error) {
	return DeviceIdentity{}, ErrUnavailable
}

type unavailableHostAuth struct{ relayHostAuth }

func (unavailableHostAuth) AuthenticateHost(context.Context, string, string) (HostIdentity, error) {
	return HostIdentity{}, ErrUnavailable
}

// TestHandshakeMapsEveryRefusalToAnHTTPStatus covers the disabled, blocked and
// malformed-upgrade paths that never reach a WebSocket connection.
func TestHandshakeMapsEveryRefusalToAnHTTPStatus(t *testing.T) {
	if _, err := NewUnbound(Config{MaxFrame: MaxFrameSize}, nil); err != nil {
		t.Fatalf("nil logger is not the default: %v", err)
	}
	statusFor := func(server *Server, header http.Header) int {
		t.Helper()
		httpServer := httptest.NewServer(server.Handler())
		defer httpServer.Close()
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
		socket, response, err := websocket.Dial(ctx, url, &websocket.DialOptions{
			Subprotocols: []string{Subprotocol}, HTTPHeader: header,
		})
		if socket != nil {
			_ = socket.CloseNow()
		}
		if response == nil {
			t.Fatalf("no HTTP response: %v", err)
		}
		return response.StatusCode
	}

	unavailable, err := New(Config{MaxFrame: MaxFrameSize}, unavailableDeviceAuth{}, relayHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if status := statusFor(unavailable, http.Header{"Authorization": {"Bearer token"}}); status != http.StatusServiceUnavailable {
		t.Fatalf("unavailable device auth status = %d", status)
	}
	unavailableHost, err := New(Config{MaxFrame: MaxFrameSize}, relayDeviceAuth{}, unavailableHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if status := statusFor(unavailableHost, http.Header{"Authorization": {"Bearer host:h:cred"}}); status != http.StatusServiceUnavailable {
		t.Fatalf("unavailable Host auth status = %d", status)
	}
	if status := statusFor(newTestServer(t, newAuthFixture()), http.Header{"Authorization": {"Bearer "}}); status != http.StatusUnauthorized {
		t.Fatalf("empty bearer status = %d", status)
	}

	blocked := newTestServer(t, newAuthFixture())
	blocked.SetBlocker(func(string, string) bool { return true })
	if status := statusFor(blocked, http.Header{"Authorization": {"Bearer device-token"}}); status != http.StatusTooManyRequests {
		t.Fatalf("blocked principal status = %d", status)
	}

	// A plain HTTP request with the subprotocol header fails the upgrade after
	// the admission slots were reserved, and both slots must be released.
	plain := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(plain.Handler())
	defer httpServer.Close()
	request, err := http.NewRequest(http.MethodGet, httpServer.URL+"/v1/ws", nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Sec-WebSocket-Protocol", Subprotocol)
	request.Header.Set("Authorization", "Bearer device-token")
	response, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusUpgradeRequired {
		t.Fatalf("failed upgrade status = %d", response.StatusCode)
	}
	for index := 0; index < DefaultMaxConnectionsPerPrincipal; index++ {
		if !plain.acquirePrincipal(Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s"}) {
			t.Fatalf("principal slot %d leaked after a failed upgrade", index)
		}
	}

	// A listener closed before Serve reports the transport error instead of
	// returning nil.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	_ = listener.Close()
	if err := newTestServer(t, newAuthFixture()).Serve(context.Background(), listener); err == nil {
		t.Fatal("Serve on a closed listener reported success")
	}
}

// TestValidateEventBodyRejectsScopeMismatches covers the Host and Device scope
// checks that run before an event is acknowledged.
func TestValidateEventBodyRejectsScopeMismatches(t *testing.T) {
	foreignHost, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, HostId: "other"})
	if err := validateEventBody(foreignHost, "h", ""); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign host event error = %v", err)
	}
	foreignDevice, _ := proto.Marshal(&whalereinv1.EventEnvelope{RelayVersion: RelayEpoch, DeviceId: "other"})
	if err := validateEventBody(foreignDevice, "", "d"); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("foreign device event error = %v", err)
	}
}
