package requestlane_test

import (
	"context"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/broker"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/requestlane"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

const (
	itHost   = "h1"
	itDevice = "d1"
	itReq    = "req-it-1"
)

type fakeDeviceAuth struct{}

func (fakeDeviceAuth) AuthenticateDeviceToken(context.Context, string) (ws.DeviceIdentity, error) {
	return ws.DeviceIdentity{DeviceID: itDevice, SessionID: "s1"}, nil
}

func (fakeDeviceAuth) AuthorizeHost(context.Context, ws.DeviceIdentity, string) error { return nil }

type fakeHostAuth struct{}

func (fakeHostAuth) AuthenticateBroker(context.Context, string, string, string) (ws.HostIdentity, error) {
	return ws.HostIdentity{HostID: itHost}, nil
}

type fakeRequests struct{}

func (fakeRequests) SubmitReceipt(_ context.Context, input requests.SubmitInput) (*whalereinv1.RequestReceipt, error) {
	return &whalereinv1.RequestReceipt{RequestId: input.Request.GetRequestId(), Status: whalereinv1.OnlineStatus_received}, nil
}

func (fakeRequests) ReleaseState(context.Context, string, string, string, int64) (*whalereinv1.RequestState, error) {
	return &whalereinv1.RequestState{RequestId: itReq, HostId: itHost, DeviceId: itDevice}, nil
}

func (fakeRequests) HostForRequest(context.Context, string, string) (string, error) {
	return itHost, nil
}

func (fakeRequests) RenewLease(context.Context, string, string, string) error { return nil }

type fakeAuth struct{}

func (fakeAuth) AuthorizeHost(context.Context, auth.Identity, string) error { return nil }

func TestDevicePublishesACommandAndReceivesAReceiptOverWebSocket(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	metrics := diagnostics.NewMetrics()
	server, err := ws.New(ws.Config{MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		fakeDeviceAuth{}, fakeHostAuth{}, logger)
	if err != nil {
		t.Fatalf("ws.New: %v", err)
	}
	var service *broker.Service
	connector := broker.NewWSConnector(func(message broker.Message) { service.HandleMessage(message) }, logger)
	connector.SetServer(server)
	service, err = broker.New(broker.Dependencies{
		Config:    config.BrokerConfig{PublishTimeout: config.Duration(time.Second)},
		Presence:  broker.NewPresence(50*time.Millisecond, metrics, logger),
		Connector: connector, Metrics: metrics, Masker: diagnostics.NewMaskerWithKey([]byte("test")), Logger: logger,
	})
	if err != nil {
		t.Fatalf("broker.New: %v", err)
	}
	lane, err := requestlane.New(requestlane.Dependencies{
		Auth: fakeAuth{}, Requests: fakeRequests{}, Publisher: service, MaxBodyBytes: 1 << 20, Logger: logger,
	})
	if err != nil {
		t.Fatalf("requestlane.New: %v", err)
	}
	if err := service.BindHandlers(broker.Handlers{RequestLane: lane}); err != nil {
		t.Fatalf("BindHandlers: %v", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = service.Run(ctx) }()

	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()

	// Wait until the in-process transport session is subscribed so replies can
	// be published.
	deadline := time.Now().Add(5 * time.Second)
	for {
		err := service.PublishHeartbeatAck(ctx, itHost, itDevice, "ready-probe")
		if err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("transport not ready: %v", err)
		}
		time.Sleep(10 * time.Millisecond)
	}

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	header := http.Header{
		"Sec-WebSocket-Protocol": []string{ws.Subprotocol},
		"Authorization":          []string{"Bearer device-token"},
	}
	client, _, err := websocket.DefaultDialer.Dial(url, header)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer client.Close()

	write := func(frame ws.Frame) {
		t.Helper()
		raw, err := ws.Encode(frame)
		if err != nil {
			t.Fatalf("encode: %v", err)
		}
		if err := client.WriteMessage(websocket.BinaryMessage, raw); err != nil {
			t.Fatalf("write: %v", err)
		}
	}
	read := func(want uint8) ws.Frame {
		t.Helper()
		_ = client.SetReadDeadline(time.Now().Add(5 * time.Second))
		for {
			_, raw, err := client.ReadMessage()
			if err != nil {
				t.Fatalf("read: %v", err)
			}
			frame, err := ws.Decode(raw, ws.MaxFrameSize)
			if err != nil {
				t.Fatalf("decode: %v", err)
			}
			t.Logf("frame type=%d channel=%q error=%d", frame.Type, frame.Channel, frame.ErrorCode)
			if frame.Type == want {
				return frame
			}
		}
	}

	receiptLane := "host/" + itHost + "/device/" + itDevice + "/receipt"
	write(ws.Frame{Type: ws.TypeSubscribe, MessageID: 1, Channel: receiptLane})
	read(ws.TypeAck)

	request := &whalereinv1.HostRequest{
		RequestId: itReq, CommandId: "cmd-1", Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: 1, RelayVersion: broker.RelayEpoch,
		ExpiresAtUnixMs: time.Now().Add(time.Minute).UnixMilli(),
		Body:            []byte("ciphertext"), PayloadDigest: []byte("digest"),
		ChannelId: "channel-1", TraceId: "trace-1", HostId: itHost, DeviceId: itDevice,
	}
	payload, err := proto.Marshal(request)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	write(ws.Frame{Type: ws.TypePublish, MessageID: 2, Channel: "host/" + itHost + "/device/" + itDevice + "/command", Body: payload})

	delivered := read(ws.TypeDeliver)
	if delivered.Channel != receiptLane || delivered.Correlation != itReq {
		t.Fatalf("delivered = %+v", delivered)
	}
	var receipt whalereinv1.RequestReceipt
	if err := proto.Unmarshal(delivered.Body, &receipt); err != nil {
		t.Fatalf("decode receipt: %v", err)
	}
	if receipt.GetRequestId() != itReq || receipt.GetStatus() != whalereinv1.OnlineStatus_received {
		t.Fatalf("receipt id = %q status = %v", receipt.GetRequestId(), receipt.GetStatus())
	}
}
