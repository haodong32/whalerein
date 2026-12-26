package main

import (
	"context"
	"log/slog"
	"net"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// TestRunErrPathCancelsWSReadinessWork drives the real runServices error path
// with a real HostReady readiness handler in flight. The outer context stays
// live (as it does when a listener fails rather than receiving SIGTERM), so only
// canceling the shared service context releases ShutdownRelay's readiness wait.
// Without that cancellation ShutdownRelay would wait on the 60s HostReady
// ceiling and the run would hit the worker timeout at budget instead of
// stopping cleanly.
func TestRunErrPathCancelsWSReadinessWork(t *testing.T) {
	server, err := ws.New(ws.Config{
		MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
	}, usageDeviceAuth{}, usageHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	wsListener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	entered := make(chan struct{})
	finished := make(chan struct{})
	serviceCtx, cancelService, err := bindServiceHandlers(context.Background(), server, ws.Handlers{
		VerifyReady: func(context.Context, string, *whalereinv1.HostReady) error { return nil },
		RememberKey: func(context.Context, string, []byte) error { return nil },
		Ready: func(ctx context.Context, _ string, _ *whalereinv1.HostReady) error {
			close(entered)
			<-ctx.Done()
			close(finished)
			return ctx.Err()
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(cancelService)
	serveDone := make(chan struct{})
	go func() {
		_ = server.Serve(serviceCtx, wsListener)
		close(serveDone)
	}()
	t.Cleanup(func() {
		cancelService()
		select {
		case <-serveDone:
		case <-time.After(2 * time.Second):
		}
	})

	dialCtx, dialCancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer dialCancel()
	conn, _, err := websocket.Dial(dialCtx, "ws://"+wsListener.Addr().String()+"/v1/ws", &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": {"Bearer host:host-1:credential"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = conn.CloseNow() })
	deadline := time.Now().Add(2 * time.Second)
	for {
		if hosts, _ := server.ServingCounts(); hosts == 1 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("Host WebSocket connection was not admitted")
		}
		time.Sleep(10 * time.Millisecond)
	}

	advertisement := config.DefaultTransportEffective()
	readyBody, err := proto.Marshal(&whalereinv1.HostReady{
		HostId:                   "host-1",
		RelayVersion:             ws.RelayEpoch,
		IdentityEd25519PublicKey: make([]byte, 32),
		IdentityPqPublicKey:      make([]byte, identity.PublicKeySize-32),
		Receive: &whalereinv1.ReceiveAdvertisement{
			Profile:              advertisement.WireProfile,
			RelayVersion:         ws.RelayEpoch,
			ConnectionGeneration: 2,
			Budget: &whalereinv1.TransportBudget{
				PacketBytes:       advertisement.PacketBytes,
				EnvelopeBytes:     advertisement.EnvelopeBytes,
				BulkConcurrency:   advertisement.BulkConcurrency,
				ReservedBytes:     advertisement.ReservedBytes,
				TransferTimeoutMs: uint32(advertisement.TransferTimeout / time.Millisecond),
			},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	resultBody, err := proto.Marshal(&whalereinv1.HostResult{
		HostId:          "host-1",
		Status:          whalereinv1.OnlineStatus_succeeded,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		RelayVersion:    ws.RelayEpoch,
		ResultBody:      readyBody,
	})
	if err != nil {
		t.Fatal(err)
	}
	raw, err := ws.Encode(ws.Frame{
		Type:      ws.TypePublish,
		MessageID: 1,
		Channel:   ws.HostResultChannel("host-1"),
		Body:      resultBody,
	})
	if err != nil {
		t.Fatal(err)
	}
	writeCtx, writeCancel := context.WithTimeout(context.Background(), 2*time.Second)
	if err := conn.Write(writeCtx, websocket.MessageBinary, raw); err != nil {
		writeCancel()
		t.Fatal(err)
	}
	writeCancel()
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		t.Fatal("HostReady readiness work did not start")
	}

	relayWorker := func(ctx context.Context) error {
		<-ctx.Done()
		server.ShutdownRelay()
		return nil
	}
	idleWorker := func(ctx context.Context) error {
		<-ctx.Done()
		return nil
	}
	cleanup := func(ctx context.Context) { <-ctx.Done() }
	logs := &syncBuffer{}
	result := make(chan error, 1)
	startedAt := time.Now()
	go func() {
		result <- runServices(context.Background(), &http.Server{}, failedListener{},
			relayWorker, idleWorker, idleWorker, nil, cleanup,
			slog.New(slog.NewTextHandler(logs, nil)),
			serviceLifecycle{
				shutdownTimeout: time.Second,
				workerCtx:       serviceCtx,
				cancelWorkers:   cancelService,
			})
	}()
	var runErr error
	select {
	case runErr = <-result:
	case <-time.After(2 * time.Second):
		t.Fatal("runErr shutdown blocked on HostReady readiness work")
	}
	if elapsed := time.Since(startedAt); elapsed >= time.Second {
		t.Fatalf("runErr shutdown took %s; readiness wait was not canceled", elapsed)
	}
	select {
	case <-finished:
	default:
		t.Fatal("HostReady readiness handler did not observe service context cancellation")
	}
	if runErr == nil || !strings.Contains(runErr.Error(), "public server") {
		t.Fatalf("missing listener error: %v", runErr)
	}
	if strings.Contains(runErr.Error(), "workers did not stop") {
		t.Fatalf("shutdown hit the worker timeout instead of canceling readiness work: %v", runErr)
	}
}
