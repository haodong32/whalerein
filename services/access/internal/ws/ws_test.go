package ws

import (
	"bytes"
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"google.golang.org/protobuf/proto"
)

func TestFrameRoundTripCoversEveryType(t *testing.T) {
	for _, kind := range []uint8{TypeSubscribe, TypeUnsubscribe, TypePublish, TypeDeliver, TypeAck, TypeReauth} {
		frame := Frame{
			Type: kind, Flags: flagReliable, MessageID: 42, Deadline: 1_700_000_000_000,
			ErrorCode: 4403, Reason: 29, RetryAfterMs: 90_000, Channel: "host/h/request", Correlation: "corr", Body: []byte{1, 2, 3},
		}
		raw, err := Encode(frame)
		if err != nil {
			t.Fatalf("type %d: %v", kind, err)
		}
		decoded, err := Decode(raw, MaxFrameSize)
		if err != nil {
			t.Fatalf("type %d: %v", kind, err)
		}
		if decoded.Type != frame.Type || decoded.Flags != frame.Flags || decoded.MessageID != frame.MessageID ||
			decoded.Deadline != frame.Deadline || decoded.ErrorCode != frame.ErrorCode ||
			decoded.Reason != frame.Reason || decoded.RetryAfterMs != frame.RetryAfterMs ||
			decoded.Channel != frame.Channel || decoded.Correlation != frame.Correlation ||
			!bytes.Equal(decoded.Body, frame.Body) {
			t.Fatalf("type %d round trip = %+v", kind, decoded)
		}
	}
}

func TestFrameRejectsMalformedAndOversizedInput(t *testing.T) {
	valid, err := Encode(Frame{Type: TypeAck, Body: []byte("body")})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := Decode(valid[:len(valid)-1], MaxFrameSize); !errors.Is(err, ErrShortFrame) {
		t.Fatalf("truncated frame = %v", err)
	}
	if _, err := Decode([]byte{0x08, 0xc8, 0x01}, MaxFrameSize); !errors.Is(err, ErrFrameType) {
		t.Fatalf("bad type = %v", err)
	}
	if _, err := Decode(valid, len(valid)-1); !errors.Is(err, ErrFrameSize) {
		t.Fatalf("oversized frame = %v", err)
	}
	if _, err := Encode(Frame{Type: TypePublish, Body: make([]byte, MaxFrameSize)}); !errors.Is(err, ErrFrameSize) {
		t.Fatalf("oversized encode = %v", err)
	}
	if _, err := Encode(Frame{Type: 250}); !errors.Is(err, ErrFrameType) {
		t.Fatalf("unknown encode type = %v", err)
	}
}

func TestParseChannelAcceptsExactlyTheDocumentedNames(t *testing.T) {
	valid := []string{
		"host/h/request", "host/h/result", "host/h/event", "host/h/live",
		"host/h/svc/self-status/request", "host/h/svc/self-status/reply",
		"host/h/svc/alerts",
		"host/h/device/d/event", "host/h/device/d/notice", "host/h/device/d/live",
		"host/h/device/d/query", "host/h/device/d/reply",
		"host/h/device/d:1/event", "presence/h", "presence/device/d",
		"presence/device/d:1",
	}
	for _, channel := range valid {
		if _, err := parseChannel(channel); err != nil {
			t.Fatalf("valid channel %q rejected: %v", channel, err)
		}
	}
	for _, channel := range []string{
		"", "host", "host/h", "host/h/unknown", "host/h/device", "host/h/device/d/unknown",
		"host/+/request", "host/h/#", "presence", "presence/", "presence/device",
		"host/h+1/request", "host/h:1/request", "host/team:mac/request",
		"host/h|1/request", "host/h /request", "host/h/device/d+1/event",
		"host/h/device/d#1/event", "host/h/device/d/event/", "host/h/device//event",
		"presence/h+1", "presence/h:1", "presence/a|b", "presence/device/d+1",
		"presence/device/d|1", "whalerein/v1/h/h/request", strings.Repeat("a", maxChannelLength+1),
	} {
		if _, err := parseChannel(channel); !errors.Is(err, ErrForbidden) {
			t.Fatalf("invalid channel %q accepted", channel)
		}
	}
}

func TestChannelAuthorizationIsDerivedFromThePrincipal(t *testing.T) {
	fixture := newAuthFixture()
	ctx := context.Background()
	grants := fakeHostGrants{active: map[string]bool{"h/d": true}}
	hostPrincipal := Principal{Kind: KindHost, HostID: "h"}

	// A Host subscribes only to its own Host scope and presence. Device lanes
	// are publisher lanes for a Host, never subscriptions.
	for _, channel := range []string{"host/h/request", "host/h/result", "presence/h"} {
		if err := authorizeChannel(ctx, fixture, hostPrincipal, channel, DirectionSubscribe); err != nil {
			t.Fatalf("host subscribe %q: %v", channel, err)
		}
	}
	for _, channel := range []string{
		"host/other/request", "presence/other", "presence/device/d",
		"host/h/device/d/query", "host/h/device/d/event",
		// The alert lane is Host-published and consumed by Access only.
		"host/h/svc/alerts", "host/other/svc/alerts",
	} {
		if err := authorizeChannel(ctx, fixture, hostPrincipal, channel, DirectionSubscribe); !errors.Is(err, ErrForbidden) {
			t.Fatalf("host subscribe %q accepted", channel)
		}
	}
	// A Host publishes its own result/event/self-status reply and the granted
	// Host-to-Device data lanes only.
	for _, channel := range []string{
		"host/h/result", "host/h/event", "host/h/svc/self-status/reply",
		"host/h/svc/alerts", "host/h/device/d/event", "host/h/device/d/live",
	} {
		if err := authorizeChannel(ctx, fixture, hostPrincipal, channel, DirectionPublish, grants); err != nil {
			t.Fatalf("host publish %q: %v", channel, err)
		}
	}
	for _, channel := range []string{
		"host/h/request", "host/h/svc/self-status/request",
		"host/other/svc/alerts",
		"host/h/device/d/reply", "host/h/device/d/notice", "host/h/device/d/query",
		"host/h/device/d/command", "host/h/device/d/receipt", "host/other/device/d/event",
	} {
		if err := authorizeChannel(ctx, fixture, hostPrincipal, channel, DirectionPublish, grants); !errors.Is(err, ErrForbidden) {
			t.Fatalf("host publish %q accepted", channel)
		}
	}
	if err := authorizeChannel(ctx, fixture, hostPrincipal, "host/h/device/d/event", DirectionPublish); !errors.Is(err, ErrForbidden) {
		t.Fatal("host device-lane publish was accepted without a grant checker")
	}

	devicePrincipal := Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s"}
	// A Device subscribes its own inbound lanes but not the lanes it publishes.
	for _, channel := range []string{
		"host/h/device/d/event", "host/h/device/d/notice", "host/h/device/d/reply",
		"host/h/device/d/receipt", "host/h/device/d/state", "host/h/device/d/heartbeat-ack",
		"host/h/device/d/live", "presence/h", "presence/device/d",
	} {
		if err := authorizeChannel(ctx, fixture, devicePrincipal, channel, DirectionSubscribe); err != nil {
			t.Fatalf("device subscribe %q: %v", channel, err)
		}
	}
	for _, channel := range []string{
		"host/h/device/d/query", "host/h/device/d/command", "host/h/device/d/read",
		"host/h/device/d/heartbeat", "host/h/request", "presence/other",
		"presence/device/other", "host/h/device/other/event", "host/other/device/d/event",
		"host/h/svc/alerts",
	} {
		if err := authorizeChannel(ctx, fixture, devicePrincipal, channel, DirectionSubscribe); !errors.Is(err, ErrForbidden) {
			t.Fatalf("device subscribe %q accepted", channel)
		}
	}
	// A Device publishes only its own device-origin lanes.
	for _, channel := range []string{
		"host/h/device/d/query", "host/h/device/d/command",
		"host/h/device/d/read", "host/h/device/d/heartbeat",
	} {
		if err := authorizeChannel(ctx, fixture, devicePrincipal, channel, DirectionPublish); err != nil {
			t.Fatalf("device publish %q: %v", channel, err)
		}
	}
	for _, channel := range []string{
		"host/h/device/d/event", "host/h/device/d/notice", "host/h/device/d/reply",
		"host/h/device/d/receipt", "host/h/device/d/state", "host/h/device/d/heartbeat-ack",
		"host/h/device/d/live", "host/other/device/d/command",
		"host/h/svc/alerts", "host/other/svc/alerts",
	} {
		if err := authorizeChannel(ctx, fixture, devicePrincipal, channel, DirectionPublish); !errors.Is(err, ErrForbidden) {
			t.Fatalf("device publish %q accepted", channel)
		}
	}
}

// requestBody builds a valid device-origin HostRequest for wire tests.
func requestBody(t *testing.T, hostID, deviceID, requestID string, relayVersion uint32) []byte {
	t.Helper()
	raw, err := proto.Marshal(&whalereinv1.HostRequest{
		RequestId: requestID, HostId: hostID, DeviceId: deviceID,
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		RelayVersion:    relayVersion,
	})
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

// eventBody builds a valid EventEnvelope for Host-origin relay tests.
func eventBody(t *testing.T, hostID, deviceID string, relayVersion uint32) []byte {
	t.Helper()
	raw, err := proto.Marshal(&whalereinv1.EventEnvelope{
		HostId: hostID, DeviceId: deviceID, ChannelId: "channel-1",
		Nonce: []byte("nonce-12byte"), Ciphertext: []byte("ciphertext"),
		RelayVersion: relayVersion,
	})
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func TestRequestLaneDirectionAndPublisherIdentity(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	received := make(chan ServerMessage, 4)
	server.SetInboundHandler(func(message ServerMessage) {
		if message.Channel == "host/h/device/d/command" {
			received <- message
		}
	})
	defer server.SetInboundHandler(nil)

	device := dial(t, url, "device-token")
	defer device.CloseNow()

	// Reply lanes are server-origin only: a device that publishes one is
	// refused and nothing fans out.
	for index, channel := range []string{
		"host/h/device/d/receipt", "host/h/device/d/state", "host/h/device/d/heartbeat-ack",
	} {
		writeFrame(t, device, Frame{Type: TypePublish, MessageID: uint64(100 + index), Channel: channel, Body: []byte("forged")})
		if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusForbidden {
			t.Fatalf("client publish to server lane %q: status %d", channel, ack.ErrorCode)
		}
	}
	select {
	case message := <-received:
		t.Fatalf("server-only lane fanned out: %+v", message)
	default:
	}

	// A call lane accepts the owning device and carries its authenticated
	// identity, not the channel segment.
	writeFrame(t, device, Frame{Type: TypePublish, MessageID: 200, Channel: "host/h/device/d/command", Body: requestBody(t, "h", "d", "req-1", RelayEpoch)})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("device command publish: status %d", ack.ErrorCode)
	}
	select {
	case message := <-received:
		if message.Publisher.Kind != KindDevice || message.Publisher.DeviceID != "d" ||
			message.Publisher.SessionID != "s" || message.Publisher.Connection.ID == 0 ||
			message.Publisher.Connection.Epoch == "" {
			t.Fatalf("publisher = %+v", message.Publisher)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("device command was not routed")
	}

	host := dial(t, url, "host:h:host-credential")
	defer host.CloseNow()
	for index, channel := range []string{
		"host/h/device/d/command", "host/h/device/d/read", "host/h/device/d/heartbeat",
	} {
		writeFrame(t, host, Frame{Type: TypePublish, MessageID: uint64(300 + index), Channel: channel, Body: []byte("x")})
		if ack := readFrame(t, host, TypeAck); ack.ErrorCode != statusForbidden {
			t.Fatalf("host publish to call lane %q: status %d", channel, ack.ErrorCode)
		}
	}
	for index, channel := range []string{
		"host/h/device/d/receipt", "host/h/device/d/state", "host/h/device/d/heartbeat-ack",
	} {
		writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: uint64(400 + index), Channel: channel})
		if ack := readFrame(t, host, TypeAck); ack.ErrorCode != statusForbidden {
			t.Fatalf("host subscribe to reply lane %q: status %d", channel, ack.ErrorCode)
		}
	}

	// The owning device may subscribe to its reply lane and receives the
	// server-published reply.
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 500, Channel: "host/h/device/d/receipt"})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("device subscribe to reply lane: status %d", ack.ErrorCode)
	}
	server.Publish("host/h/device/d/receipt", []byte("receipt"), "req-1", true, time.Now().Add(10*time.Second))
	reply := readFrame(t, device, TypeDeliver)
	if string(reply.Body) != "receipt" || reply.Correlation != "req-1" {
		t.Fatalf("reply = %+v", reply)
	}
}

func TestHandshakeRejectsMissingOrForeignCredentials(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	if _, _, err := websocket.Dial(context.Background(), url, &websocket.DialOptions{Subprotocols: []string{Subprotocol}}); err == nil {
		t.Fatal("connection without credentials was accepted")
	}
	header := http.Header{"Authorization": []string{"Bearer unknown"}}
	if _, _, err := websocket.Dial(context.Background(), url, &websocket.DialOptions{Subprotocols: []string{Subprotocol}, HTTPHeader: header}); err == nil {
		t.Fatal("unknown permit was accepted")
	}
	// A permit presented in the URL query must not authenticate.
	if _, _, err := websocket.Dial(context.Background(), url+"?access_token=device-token", &websocket.DialOptions{Subprotocols: []string{Subprotocol}}); err == nil {
		t.Fatal("query credential was accepted")
	}
}

func TestSubscribePublishAndAckAcrossConnections(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	host := dial(t, url, "host:h:host-credential")
	device := dial(t, url, "device-token")
	waitConnections(t, server, 2)

	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	event := eventBody(t, "h", "d", RelayEpoch)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	ack := readFrame(t, device, TypeAck)
	if ack.ErrorCode != statusOK {
		t.Fatalf("subscribe ack = %+v", ack)
	}

	writeFrame(t, host, Frame{Type: TypePublish, Channel: "host/h/device/d/event",
		MessageID: 11, Flags: flagReliable, Deadline: time.Now().Add(time.Minute).UnixMilli(),
		Body: event})
	delivered := readFrame(t, device, TypeDeliver)
	if delivered.Channel != "host/h/device/d/event" || !bytes.Equal(delivered.Body, event) || delivered.MessageID == 0 {
		t.Fatalf("delivery = %+v", delivered)
	}
	writeFrame(t, device, Frame{Type: TypeAck, MessageID: delivered.MessageID})

	// A best-effort message skips the pending table.
	live := eventBody(t, "h", "d", RelayEpoch)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 2, Channel: "host/h/device/d/live"})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("live subscribe ack = %+v", ack)
	}
	writeFrame(t, host, Frame{Type: TypePublish, Channel: "host/h/device/d/live", Body: live})
	bestEffort := readFrame(t, device, TypeDeliver)
	if bestEffort.MessageID != 0 || !bytes.Equal(bestEffort.Body, live) {
		t.Fatalf("best-effort delivery = %+v", bestEffort)
	}
}

func TestSubscriptionToAForeignChannelIsRefused(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/other/device/d/query"})
	ack := readFrame(t, device, TypeAck)
	if ack.ErrorCode != statusForbidden {
		t.Fatalf("foreign subscription ack = %+v", ack)
	}
}

func TestRevocationKickClosesWithApplicationCode(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	if kicked := server.Registry().KickSession("s"); kicked != 1 {
		t.Fatalf("kicked = %d", kicked)
	}
	err := readUntilClosed(t, device)
	if int(websocket.CloseStatus(err)) != CloseRevoked {
		t.Fatalf("kick close = %v", err)
	}
	waitConnections(t, server, 0)
}

func TestReauthRequiresTheSameSession(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, device, Frame{Type: TypeReauth, Body: []byte("device-token")})
	time.Sleep(50 * time.Millisecond)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("reauth ack = %+v", ack)
	}
	writeFrame(t, device, Frame{Type: TypeReauth, Body: []byte("other-session-token")})
	err := readUntilClosed(t, device)
	if int(websocket.CloseStatus(err)) != CloseReauthFailed {
		t.Fatalf("reauth close = %v", err)
	}
}

// --- fixtures ---------------------------------------------------------------

type authFixture struct {
	devices      map[string]DeviceIdentity
	grants       map[string]bool
	authorizeErr error
}

func newAuthFixture() *authFixture {
	return &authFixture{
		devices: map[string]DeviceIdentity{
			"device-token":        {DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(time.Minute)},
			"other-session-token": {DeviceID: "d", SessionID: "other", ExpiresAt: time.Now().Add(time.Minute)},
		},
		grants: map[string]bool{"s/h": true, "s/h2": true},
	}
}

func (f *authFixture) AuthenticateDeviceToken(_ context.Context, token string) (DeviceIdentity, error) {
	identity, ok := f.devices[token]
	if !ok {
		return DeviceIdentity{}, ErrUnauthorized
	}
	return identity, nil
}

func (f *authFixture) AuthorizeHost(_ context.Context, identity DeviceIdentity, hostID string) error {
	if f.authorizeErr != nil {
		return f.authorizeErr
	}
	if f.grants[identity.SessionID+"/"+hostID] {
		return nil
	}
	return ErrForbidden
}

func (f *authFixture) AuthenticateHost(_ context.Context, hostID, credential string) (HostIdentity, error) {
	if (hostID == "h" || hostID == "h2") && credential == "host-credential" {
		return HostIdentity{HostID: hostID}, nil
	}
	return HostIdentity{}, ErrUnauthorized
}

func newTestServer(t *testing.T, fixture *authFixture) *Server {
	t.Helper()
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	return server
}

func dial(t *testing.T, url, token string) *websocket.Conn {
	t.Helper()
	header := http.Header{
		"Authorization": []string{"Bearer " + token},
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	socket, response, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{Subprotocol},
		HTTPHeader:   header,
	})
	if err != nil {
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		t.Fatalf("dial: %v (status %d)", err, status)
	}
	t.Cleanup(func() { _ = socket.CloseNow() })
	return socket
}

func writeFrame(t *testing.T, socket *websocket.Conn, frame Frame) {
	t.Helper()
	raw, err := Encode(frame)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := socket.Write(ctx, websocket.MessageBinary, raw); err != nil {
		t.Fatal(err)
	}
}

// readUntilClosed drains frames until the socket reports the close.
func readUntilClosed(t *testing.T, socket *websocket.Conn) error {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	for {
		if _, _, err := socket.Read(ctx); err != nil {
			return err
		}
	}
}

func readFrame(t *testing.T, socket *websocket.Conn, want uint8) Frame {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	seen := []uint8{}
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			t.Fatalf("read frame type %d: %v (seen %v)", want, err, seen)
		}
		frame, err := Decode(raw, MaxFrameSize)
		if err != nil {
			t.Fatal(err)
		}
		seen = append(seen, frame.Type)
		if frame.Type == want {
			return frame
		}
	}
}

func waitConnections(t *testing.T, server *Server, want int) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		hosts, devices := server.Registry().Counts()
		if hosts+devices == want {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	hosts, devices := server.Registry().Counts()
	t.Fatalf("connections = %d hosts + %d devices, want %d", hosts, devices, want)
}

// TestUsageCountersAreCumulativeWithoutDoubleCounting proves the in-process
// metering contract: each direction is counted once per connection instance,
// a repeated drain is idempotent, a reconnect is a new reference, and a
// connection that closes before a tick still reports its final counters.
func TestUsageCountersAreCumulativeWithoutDoubleCounting(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	_ = readFrame(t, device, TypeAck)

	usageByReference := func() map[string]UsageSample {
		out := map[string]UsageSample{}
		for _, sample := range server.DrainUsage() {
			if previous, ok := out[sample.Reference]; ok && previous.OutBytes == sample.OutBytes && previous.InBytes == sample.InBytes {
				continue
			}
			out[sample.Reference] = sample
		}
		return out
	}
	// The outbound counter is added after socket.Write returns, so a client
	// can read an acknowledgement before the server-side drain observes those
	// bytes. Wait for the cumulative accounting instead of assuming immediate
	// visibility after the read; live samples remain in every drain.
	waitUsage := func(ready func(map[string]UsageSample) bool) map[string]UsageSample {
		t.Helper()
		deadline := time.Now().Add(2 * time.Second)
		for {
			usage := usageByReference()
			if ready(usage) || !time.Now().Before(deadline) {
				return usage
			}
			time.Sleep(5 * time.Millisecond)
		}
	}
	first := waitUsage(func(usage map[string]UsageSample) bool {
		if len(usage) != 1 {
			return false
		}
		for _, sample := range usage {
			return sample.InBytes > 0 && sample.OutBytes > 0
		}
		return false
	})
	if len(first) != 1 {
		t.Fatalf("usage = %+v", first)
	}
	var reference string
	var firstSample UsageSample
	for ref, sample := range first {
		reference, firstSample = ref, sample
	}
	if firstSample.Kind != KindDevice || firstSample.DeviceID != "d" || firstSample.ConnSeq != 1 ||
		firstSample.Epoch != server.Epoch() || firstSample.InBytes == 0 || firstSample.OutBytes == 0 {
		t.Fatalf("sample = %+v", firstSample)
	}
	// A drain without traffic must not double count, and the closed-usage
	// buffer must not replay the same connection.
	again := usageByReference()
	if len(again) != 1 || again[reference].InBytes != firstSample.InBytes || again[reference].OutBytes != firstSample.OutBytes {
		t.Fatalf("repeated drain = %+v", again)
	}

	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 2, Channel: "host/h/device/d/live"})
	_ = readFrame(t, device, TypeAck)
	grown := waitUsage(func(usage map[string]UsageSample) bool {
		sample, ok := usage[reference]
		return ok && sample.InBytes > firstSample.InBytes && sample.OutBytes > firstSample.OutBytes
	})
	// The live sample is keyed by the connection reference. Match the same
	// instance by its stable identity fields instead of re-reading the exact
	// key, so a concurrent drain cannot turn a healthy sample into a zero
	// lookup.
	grownSample, ok := grown[reference]
	if !ok {
		for _, sample := range grown {
			if sample.Kind == firstSample.Kind && sample.DeviceID == firstSample.DeviceID && sample.ConnSeq == firstSample.ConnSeq {
				grownSample, ok = sample, true
				break
			}
		}
	}
	if !ok || len(grown) != 1 || grownSample.InBytes <= firstSample.InBytes || grownSample.OutBytes <= firstSample.OutBytes {
		t.Fatalf("grown = %+v (reference %q, first %+v)", grown, reference, firstSample)
	}

	// Close the connection and drain: the final counters arrive exactly once.
	_ = device.CloseNow()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if hosts, devices := server.Counts(); hosts == 0 && devices == 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	final := usageByReference()
	sample, ok := final[reference]
	if !ok || sample.InBytes < grown[reference].InBytes || sample.OutBytes < grown[reference].OutBytes {
		t.Fatalf("final = %+v", final)
	}
	if replay := usageByReference(); len(replay) != 0 {
		t.Fatalf("closed connection replayed: %+v", replay)
	}

	// A reconnect is a new reference with counters that start over; the
	// per-reference totals therefore never regress globally.
	reconnected := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, reconnected, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	_ = readFrame(t, reconnected, TypeAck)
	next := waitUsage(func(usage map[string]UsageSample) bool {
		return len(usage) == 1
	})
	if len(next) != 1 {
		t.Fatalf("reconnect usage = %+v", next)
	}
	for ref, value := range next {
		if ref == reference || value.Epoch != server.Epoch() || value.ConnSeq != 1 || value.Reference == "" {
			t.Fatalf("reconnect reference = %q %+v", ref, value)
		}
	}
}

// TestPublicMountRoutesTheUpgradePath proves the transport works when mounted
// on a public mux at exactly /v1/ws, which is the single-port deployment shape:
// the upgrade reaches the transport, other paths keep their own handler, and a
// missing subprotocol or credential is refused before the upgrade.
func TestPublicMountRoutesTheUpgradePath(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	public := http.NewServeMux()
	public.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	})
	mux := http.NewServeMux()
	mux.Handle("/v1/ws", server.Handler())
	mux.Handle("/", public)
	httpServer := httptest.NewServer(mux)
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	response, err := http.Get(httpServer.URL + "/v1/ws")
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusBadRequest {
		t.Fatalf("upgrade without subprotocol = %d, want 400", response.StatusCode)
	}

	_, rejected, err := websocket.Dial(context.Background(), url, &websocket.DialOptions{Subprotocols: []string{Subprotocol}})
	if err == nil {
		t.Fatal("upgrade without a credential was accepted")
	}
	if rejected == nil || rejected.StatusCode != http.StatusUnauthorized {
		t.Fatalf("upgrade without a credential = %v, want 401", rejected)
	}

	response, err = http.Get(httpServer.URL + "/healthz")
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusOK {
		t.Fatalf("fallback route = %d, want 200", response.StatusCode)
	}

	host := dial(t, url, "host:h:host-credential")
	device := dial(t, url, "device-token")
	waitConnections(t, server, 2)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("subscribe ack = %+v", ack)
	}
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	event := eventBody(t, "h", "d", RelayEpoch)
	writeFrame(t, host, Frame{Type: TypePublish, Channel: "host/h/device/d/event",
		MessageID: 7, Flags: flagReliable, Body: event})
	delivered := readFrame(t, device, TypeDeliver)
	if !bytes.Equal(delivered.Body, event) {
		t.Fatalf("delivery over the public mount = %+v", delivered)
	}
	writeFrame(t, device, Frame{Type: TypeAck, MessageID: delivered.MessageID})
}

// TestPublishWithoutDeadlineReachesServerSubscriptions proves a zero frame
// deadline means "no deadline". Treating it as the Unix epoch made every
// Access-side subscription drop messages published without one.
func TestServerReplyCarriesTheStatusOnTheFrame(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	device := dial(t, url, "device-token")
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/receipt"})
	_ = readFrame(t, device, TypeAck)

	server.PublishWithCode("host/h/device/d/receipt", nil, "req-1", true, time.Now().Add(time.Minute), 404)
	frame := readFrame(t, device, TypeDeliver)
	if frame.ErrorCode != 404 || string(frame.Correlation) != "req-1" || len(frame.Body) != 0 {
		t.Fatalf("reply frame = %+v", frame)
	}
}

// TestRetryableRepliesCarryTheReasonAndRetryHint proves the receipt, state and
// heartbeat-ack status replies put the optional reason and retry hint on the
// frame, and that a reply without a hint leaves both fields zero.
func TestRetryableRepliesCarryTheReasonAndRetryHint(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	device := dial(t, url, "device-token")
	for i, channel := range []string{"host/h/device/d/receipt", "host/h/device/d/state", "host/h/device/d/heartbeat-ack"} {
		writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: uint64(i + 1), Channel: channel})
		_ = readFrame(t, device, TypeAck)
	}
	ctx := context.Background()
	hint := ReplyHint{Reason: 29, RetryAfterMs: 1500}
	publishers := map[string]func(ReplyHint) error{
		"host/h/device/d/receipt":       func(h ReplyHint) error { return server.PublishRequestReceiptError(ctx, "h", "d", "req-1", 503, h) },
		"host/h/device/d/state":         func(h ReplyHint) error { return server.PublishRequestStateError(ctx, "h", "d", "req-1", 503, h) },
		"host/h/device/d/heartbeat-ack": func(h ReplyHint) error { return server.PublishHeartbeatAckStatus(ctx, "h", "d", "req-1", 503, h) },
	}
	for channel, publish := range publishers {
		if err := publish(hint); err != nil {
			t.Fatalf("%s publish: %v", channel, err)
		}
		frame := readFrame(t, device, TypeDeliver)
		if frame.Channel != channel || frame.ErrorCode != 503 || frame.Reason != 29 || frame.RetryAfterMs != 1500 {
			t.Fatalf("%s hinted frame = %+v", channel, frame)
		}
		if err := publish(ReplyHint{}); err != nil {
			t.Fatalf("%s publish: %v", channel, err)
		}
		frame = readFrame(t, device, TypeDeliver)
		if frame.ErrorCode != 503 || frame.Reason != 0 || frame.RetryAfterMs != 0 {
			t.Fatalf("%s unhinted frame = %+v", channel, frame)
		}
	}
}

func TestPublishWithoutDeadlineReachesServerSubscriptions(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	received := make(chan ServerMessage, 1)
	server.SetInboundHandler(func(message ServerMessage) {
		if message.Channel == "host/h/device/d/command" {
			select {
			case received <- message:
			default:
			}
		}
	})
	defer server.SetInboundHandler(nil)

	body := requestBody(t, "h", "d", "req-1", RelayEpoch)
	device := dial(t, url, "device-token")
	writeFrame(t, device, Frame{Type: TypePublish, MessageID: 1, Channel: "host/h/device/d/command", Body: body})
	_ = readFrame(t, device, TypeAck)

	select {
	case message := <-received:
		if !message.Deadline.IsZero() {
			t.Fatalf("deadline = %v, want zero", message.Deadline)
		}
		if !bytes.Equal(message.Body, body) || message.Publisher.DeviceID != "d" {
			t.Fatalf("message = %+v", message)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("server subscription did not receive the publish")
	}
}

type fakeHostGrants struct {
	active map[string]bool
	fail   bool
}

func (f fakeHostGrants) HostHasDeviceGrant(_ context.Context, hostID, deviceID string) error {
	if f.fail {
		return ErrUnavailable
	}
	if f.active[hostID+"/"+deviceID] {
		return nil
	}
	return ErrForbidden
}

// A Host follows one Device's presence lane only while it holds an active
// grant for that Device, and never publishes there.
func TestHostDevicePresenceRequiresAnActiveGrant(t *testing.T) {
	fixture := newAuthFixture()
	ctx := context.Background()
	host := Principal{Kind: KindHost, HostID: "h"}
	grants := fakeHostGrants{active: map[string]bool{"h/d": true}}

	if err := authorizeChannel(ctx, fixture, host, "presence/device/d", DirectionSubscribe, grants); err != nil {
		t.Fatalf("granted device presence: %v", err)
	}
	if err := authorizeChannel(ctx, fixture, host, "presence/device/other", DirectionSubscribe, grants); !errors.Is(err, ErrForbidden) {
		t.Fatalf("foreign device presence accepted: %v", err)
	}
	if err := authorizeChannel(ctx, fixture, host, "presence/device/d", DirectionPublish, grants); !errors.Is(err, ErrForbidden) {
		t.Fatalf("host presence publish accepted: %v", err)
	}
	if err := authorizeChannel(ctx, fixture, host, "presence/device/d", DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("presence accepted without a grant checker: %v", err)
	}
	if err := authorizeChannel(ctx, fixture, host, "presence/device/d", DirectionSubscribe, fakeHostGrants{fail: true}); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("store failure did not surface as unavailable: %v", err)
	}
}

func TestDeviceHandshakeAutoSubscribesBoundHostChannels(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	wsURL := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	// Unauthorized host_id is rejected at handshake with 403.
	header := http.Header{
		"Authorization": []string{"Bearer device-token"},
	}
	_, resp, err := websocket.Dial(context.Background(), wsURL+"?host_id=other", &websocket.DialOptions{
		Subprotocols: []string{Subprotocol},
		HTTPHeader:   header,
	})
	if err == nil {
		t.Fatal("expected unauthorized host_id handshake failure")
	}
	if resp == nil || resp.StatusCode != http.StatusForbidden {
		t.Fatalf("status = %v, want 403", resp)
	}
	// Authorized host_id auto-subscribes all fixed channels immediately without
	// SUBSCRIBE frames, and bound Device presence transitions route directly to
	// the Host without SUBSCRIBE frames.
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	host := dial(t, wsURL, "host:h:host-credential")
	waitConnections(t, server, 1)
	conn := dial(t, wsURL+"?host_id=h", "device-token")
	waitConnections(t, server, 2)
	// A bound Device learns the Host's current presence at registration instead
	// of inferring it from its own Access subscription.
	snapshot := readFrame(t, conn, TypeDeliver)
	if snapshot.Channel != HostPresenceChannel("h") || len(snapshot.Body) != 1 || snapshot.Body[0] != 1 {
		t.Fatalf("host presence snapshot = %+v", snapshot)
	}
	server.Registry().publish(DeviceEventChannel("h", "d"), []byte("hello"), "", true, time.Time{})
	delivered := readFrame(t, conn, TypeDeliver)
	if delivered.Channel != DeviceEventChannel("h", "d") || string(delivered.Body) != "hello" {
		t.Fatalf("delivered = %+v", delivered)
	}
	// Closing the bound Device emits its offline transition directly to the Host.
	_ = conn.CloseNow()
	waitConnections(t, server, 1)
	for {
		frame := readFrame(t, host, TypeDeliver)
		if frame.Channel == DevicePresenceChannel("d") && len(frame.Body) == 1 && frame.Body[0] == 0 {
			break
		}
	}
}

func TestOverlappingDeviceReconnectDoesNotEmitSpuriousOffline(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	wsURL := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	host := dial(t, wsURL, "host:h:host-credential")
	waitConnections(t, server, 1)

	first := dial(t, wsURL+"?host_id=h", "device-token")
	waitConnections(t, server, 2)
	// Drain initial online transition (1).
	for {
		frame := readFrame(t, host, TypeDeliver)
		if frame.Channel == DevicePresenceChannel("d") && len(frame.Body) == 1 && frame.Body[0] == 1 {
			break
		}
	}

	// Open a second overlapping connection for the same device before closing the first.
	second := dial(t, wsURL+"?host_id=h", "device-token")
	waitConnections(t, server, 3)

	// Closing the superseded connection must NOT publish offline (0) while second is live.
	_ = first.CloseNow()
	waitConnections(t, server, 2)

	// Publish a probe message to the host; if a spurious offline frame had been
	// queued ahead of it, we would observe it before the probe.
	server.Registry().publish(HostRequestChannel("h"), []byte("probe"), "", true, time.Time{})
	for {
		frame := readFrame(t, host, TypeDeliver)
		if frame.Channel == DevicePresenceChannel("d") && len(frame.Body) == 1 && frame.Body[0] == 0 {
			t.Fatal("received spurious device offline while replacement connection is still live")
		}
		if frame.Channel == HostRequestChannel("h") && string(frame.Body) == "probe" {
			break
		}
	}

	// Closing the last live connection MUST publish offline (0).
	_ = second.CloseNow()
	waitConnections(t, server, 1)
	for {
		frame := readFrame(t, host, TypeDeliver)
		if frame.Channel == DevicePresenceChannel("d") && len(frame.Body) == 1 && frame.Body[0] == 0 {
			break
		}
	}
}

// A close before ACK is not proof that no replacement Host will arrive: the
// same Host may reconnect and ACK inside the publish context. With no
// replacement, the wait ends at the context deadline rather than failing fast.
func TestPublishHostRequestAcknowledgedWaitsOutContextWhenPeerClosesWithoutReplacement(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	wsURL := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	host := dial(t, wsURL, "host:h:host-credential")
	waitConnections(t, server, 1)

	// Close the host shortly after publishHostRequestAcknowledged starts waiting on ACK.
	go func() {
		time.Sleep(30 * time.Millisecond)
		_ = host.CloseNow()
	}()

	ctx, cancel := context.WithTimeout(context.Background(), 250*time.Millisecond)
	defer cancel()
	start := time.Now()
	if server.Registry().publishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("payload"), "corr", time.Time{}, 0) {
		t.Fatal("expected publishHostRequestAcknowledged to fail when host closes before ACK")
	}
	if elapsed := time.Since(start); elapsed < 200*time.Millisecond {
		t.Fatalf("publishHostRequestAcknowledged returned after %v; a closed socket was treated as a final failure", elapsed)
	}
}
