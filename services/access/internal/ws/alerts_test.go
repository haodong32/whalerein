package ws

import (
	"context"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

// alertBody builds one structurally valid Host session-alert signal.
func alertBody(t *testing.T, hostID string, phase whalereinv1.SessionAlertPhase) []byte {
	t.Helper()
	raw, err := proto.Marshal(&whalereinv1.SessionAlertSignal{
		HostId:          hostID,
		RouteKey:        strings.Repeat("a", 32),
		EventId:         strings.Repeat("b", 32),
		Phase:           phase,
		PendingCount:    1,
		TimestampUnixMs: 1_798_000_000_000,
		RelayVersion:    RelayEpoch,
	})
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func TestSessionAlertChannelParseAndAuthorization(t *testing.T) {
	if _, err := parseChannel(SessionAlertChannel("h")); err != nil {
		t.Fatalf("parse alert channel: %v", err)
	}
	if _, err := parseChannel("host/h/svc/alerts/extra"); !errors.Is(err, ErrForbidden) {
		t.Fatalf("over-long alert channel accepted: %v", err)
	}
	ctx := context.Background()
	fixture := newAuthFixture()
	host := Principal{Kind: KindHost, HostID: "h"}
	device := Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s"}

	if err := authorizeChannel(ctx, fixture, host, SessionAlertChannel("h"), DirectionPublish); err != nil {
		t.Fatalf("host publish own alert channel: %v", err)
	}
	// Only the owning Host may publish: a foreign Host, a Device and a
	// subscription are all refused.
	if err := authorizeChannel(ctx, fixture, host, SessionAlertChannel("other"), DirectionPublish); !errors.Is(err, ErrForbidden) {
		t.Fatalf("foreign host publish accepted: %v", err)
	}
	if err := authorizeChannel(ctx, fixture, host, SessionAlertChannel("h"), DirectionSubscribe); !errors.Is(err, ErrForbidden) {
		t.Fatalf("host subscribe accepted: %v", err)
	}
	for _, direction := range []Direction{DirectionPublish, DirectionSubscribe} {
		if err := authorizeChannel(ctx, fixture, device, SessionAlertChannel("h"), direction); !errors.Is(err, ErrForbidden) {
			t.Fatalf("device %s accepted: %v", direction, err)
		}
	}
}

func TestValidatePublishedSessionAlertBody(t *testing.T) {
	server := newRelayTestServer(t)
	parsed := ParsedChannel{Kind: ChannelHost, HostID: "h", Verb: VerbAlerts}
	valid := alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_APPROVAL)
	if err := server.validatePublishedBody(parsed, valid, ""); err != nil {
		t.Fatalf("valid alert body rejected: %v", err)
	}

	cases := []struct {
		name string
		body []byte
		want error
	}{
		{"short", []byte("nope"), ErrShortFrame},
		{
			"foreign host",
			func() []byte {
				raw, _ := proto.Marshal(&whalereinv1.SessionAlertSignal{
					HostId: "other", RouteKey: strings.Repeat("a", 32),
					EventId:      strings.Repeat("b", 32),
					Phase:        whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING,
					RelayVersion: RelayEpoch,
				})
				return raw
			}(),
			ErrInvalidChannel,
		},
		{
			"empty host",
			func() []byte {
				raw, _ := proto.Marshal(&whalereinv1.SessionAlertSignal{
					RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
					Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING, RelayVersion: RelayEpoch,
				})
				return raw
			}(),
			ErrInvalidChannel,
		},
		{
			"wrong relay epoch",
			func() []byte {
				raw, _ := proto.Marshal(&whalereinv1.SessionAlertSignal{
					HostId: "h", RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
					Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING, RelayVersion: RelayEpoch + 1,
				})
				return raw
			}(),
			ErrRelayEpoch,
		},
		{
			"unspecified phase",
			alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_UNSPECIFIED),
			ErrShortFrame,
		},
		{
			"non-hex route key",
			func() []byte {
				raw, _ := proto.Marshal(&whalereinv1.SessionAlertSignal{
					HostId: "h", RouteKey: strings.Repeat("A", 31) + "z", EventId: strings.Repeat("b", 32),
					Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING, RelayVersion: RelayEpoch,
				})
				return raw
			}(),
			ErrShortFrame,
		},
		{
			"short event id",
			func() []byte {
				raw, _ := proto.Marshal(&whalereinv1.SessionAlertSignal{
					HostId: "h", RouteKey: strings.Repeat("a", 32), EventId: "abc",
					Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING, RelayVersion: RelayEpoch,
				})
				return raw
			}(),
			ErrShortFrame,
		},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			err := server.validatePublishedBody(parsed, test.body, "")
			if !errors.Is(err, test.want) {
				t.Fatalf("error = %v, want %v", err, test.want)
			}
		})
	}
}

func TestHandleSessionAlertForwardsVerifiedHostSignal(t *testing.T) {
	server := newRelayTestServer(t)
	type captured struct {
		hostID string
		signal *whalereinv1.SessionAlertSignal
	}
	var mu sync.Mutex
	var got []captured
	if err := server.BindHandlers(context.Background(), Handlers{
		SessionAlert: func(_ context.Context, hostID string, signal *whalereinv1.SessionAlertSignal) {
			mu.Lock()
			defer mu.Unlock()
			got = append(got, captured{hostID: hostID, signal: signal})
		},
	}); err != nil {
		t.Fatal(err)
	}
	defer server.ShutdownRelay()

	server.handleRelayMessage(ServerMessage{
		Channel: SessionAlertChannel("h"),
		Body:    alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_QUESTION),
	})
	mu.Lock()
	if len(got) != 1 {
		mu.Unlock()
		t.Fatalf("handler calls = %d", len(got))
	}
	if got[0].hostID != "h" || got[0].signal.GetPhase() != whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_QUESTION {
		mu.Unlock()
		t.Fatalf("forwarded alert = %+v", got[0])
	}
	mu.Unlock()

	// A foreign host id, a bad epoch, a bad body, an unknown phase and a
	// missing handler are all dropped before forwarding.
	server.handleRelayMessage(ServerMessage{Channel: SessionAlertChannel("h"), Body: alertBody(t, "other", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING)})
	badEpoch, _ := proto.Marshal(&whalereinv1.SessionAlertSignal{
		HostId: "h", RouteKey: strings.Repeat("a", 32), EventId: strings.Repeat("b", 32),
		Phase: whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING, RelayVersion: RelayEpoch + 1,
	})
	server.handleRelayMessage(ServerMessage{Channel: SessionAlertChannel("h"), Body: badEpoch})
	server.handleRelayMessage(ServerMessage{Channel: SessionAlertChannel("h"), Body: []byte("bad")})
	server.handleRelayMessage(ServerMessage{Channel: SessionAlertChannel("h"), Body: alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_UNSPECIFIED)})
	mu.Lock()
	if len(got) != 1 {
		mu.Unlock()
		t.Fatalf("invalid alerts forwarded: %d", len(got))
	}
	mu.Unlock()

	if err := server.BindHandlers(context.Background(), Handlers{}); err != nil {
		t.Fatal(err)
	}
	server.handleRelayMessage(ServerMessage{Channel: SessionAlertChannel("h"), Body: alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_COMPLETED)})
}

// TestSessionAlertPublishOverWebSocket proves the reliable publish is
// acknowledged and consumed, while a Device cannot reach the lane at all.
func TestSessionAlertPublishOverWebSocket(t *testing.T) {
	server := newRelayTestServer(t)
	server.ConfigureRelay(RelayConfig{PublishTimeout: time.Second})
	delivered := make(chan string, 4)
	if err := server.BindHandlers(context.Background(), Handlers{
		SessionAlert: func(_ context.Context, hostID string, _ *whalereinv1.SessionAlertSignal) {
			delivered <- hostID
		},
	}); err != nil {
		t.Fatal(err)
	}
	defer server.ShutdownRelay()
	url := newTestURL(t, server)

	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	writeFrame(t, host, Frame{
		Type: TypePublish, MessageID: 1, Channel: SessionAlertChannel("h"),
		Body: alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_COMPLETED),
	})
	if status := readAck(t, host, 1); status != 0 {
		t.Fatalf("alert publish ack status = %d", status)
	}
	select {
	case hostID := <-delivered:
		if hostID != "h" {
			t.Fatalf("delivered host = %q", hostID)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("session alert was not forwarded")
	}

	// A Device publish and subscription on the alert lane are refused.
	device := dial(t, url, "device-token")
	waitConnections(t, server, 2)
	writeFrame(t, device, Frame{Type: TypePublish, MessageID: 2, Channel: SessionAlertChannel("h"), Body: alertBody(t, "h", whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING)})
	if status := readAck(t, device, 2); status != statusForbidden {
		t.Fatalf("device publish ack status = %d", status)
	}
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 3, Channel: SessionAlertChannel("h")})
	if status := readAck(t, device, 3); status != statusForbidden {
		t.Fatalf("device subscribe ack status = %d", status)
	}
}
