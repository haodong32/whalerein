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

	"github.com/coder/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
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

func (fakeHostAuth) AuthenticateHost(context.Context, string, string) (ws.HostIdentity, error) {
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
	server, err := ws.New(ws.Config{MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		fakeDeviceAuth{}, fakeHostAuth{}, logger)
	if err != nil {
		t.Fatalf("ws.New: %v", err)
	}
	lane, err := requestlane.New(requestlane.Dependencies{
		Auth: fakeAuth{}, Requests: fakeRequests{}, Publisher: server, MaxBodyBytes: 1 << 20, Logger: logger,
	})
	if err != nil {
		t.Fatalf("requestlane.New: %v", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	if err := server.BindHandlers(ctx, ws.Handlers{RequestLane: lane}); err != nil {
		t.Fatalf("BindHandlers: %v", err)
	}
	defer server.ShutdownRelay()

	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	client, _, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{"Bearer device-token"}},
	})
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer client.CloseNow()

	write := func(frame ws.Frame) {
		t.Helper()
		raw, err := ws.Encode(frame)
		if err != nil {
			t.Fatalf("encode: %v", err)
		}
		if err := client.Write(ctx, websocket.MessageBinary, raw); err != nil {
			t.Fatalf("write: %v", err)
		}
	}
	read := func(want uint8) ws.Frame {
		t.Helper()
		readCtx, readCancel := context.WithTimeout(ctx, 5*time.Second)
		defer readCancel()
		for {
			_, raw, err := client.Read(readCtx)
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
		ProtocolVersion: 1, RelayVersion: ws.RelayEpoch,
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

	// Empty-body read and heartbeat frames carry the request id in correlation
	// (with MessageID 0, matching Core) and must reach RequestLane instead of
	// being rejected as malformed HostRequest payloads.
	stateLane := "host/" + itHost + "/device/" + itDevice + "/state"
	hbAckLane := "host/" + itHost + "/device/" + itDevice + "/heartbeat-ack"
	write(ws.Frame{Type: ws.TypeSubscribe, MessageID: 3, Channel: stateLane})
	read(ws.TypeAck)
	write(ws.Frame{Type: ws.TypeSubscribe, MessageID: 4, Channel: hbAckLane})
	read(ws.TypeAck)

	write(ws.Frame{Type: ws.TypePublish, Channel: "host/" + itHost + "/device/" + itDevice + "/read", Correlation: itReq})
	stateFrame := read(ws.TypeDeliver)
	if stateFrame.Channel != stateLane || stateFrame.Correlation != itReq {
		t.Fatalf("state delivered = %+v", stateFrame)
	}
	var state whalereinv1.RequestState
	if err := proto.Unmarshal(stateFrame.Body, &state); err != nil {
		t.Fatalf("decode state: %v", err)
	}
	if state.GetRequestId() != itReq {
		t.Fatalf("state request id = %q, want %q", state.GetRequestId(), itReq)
	}

	write(ws.Frame{Type: ws.TypePublish, Channel: "host/" + itHost + "/device/" + itDevice + "/heartbeat", Correlation: itReq})
	hbFrame := read(ws.TypeDeliver)
	if hbFrame.Channel != hbAckLane || hbFrame.Correlation != itReq {
		t.Fatalf("heartbeat-ack delivered = %+v", hbFrame)
	}
}
