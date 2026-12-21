package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// TestShutdownRelayReleasesReadinessWaitWhenServiceContextCancels proves the
// WebSocket readiness work is parented to the cancellable service context:
// while that context is live, ShutdownRelay waits for an in-flight HostReady
// handler (up to its 60s ceiling); canceling the service context releases the
// handler and lets ShutdownRelay return without waiting out the ceiling.
func TestShutdownRelayReleasesReadinessWaitWhenServiceContextCancels(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)

	serviceCtx, cancelService := context.WithCancel(context.Background())
	t.Cleanup(cancelService)
	entered := make(chan struct{})
	finished := make(chan struct{})
	if err := server.BindHandlers(serviceCtx, Handlers{
		VerifyReady: func(context.Context, string, *whalereinv1.HostReady) error { return nil },
		RememberKey: func(context.Context, string, []byte) error { return nil },
		Ready: func(ctx context.Context, _ string, _ *whalereinv1.HostReady) error {
			close(entered)
			<-ctx.Done()
			close(finished)
			return ctx.Err()
		},
	}); err != nil {
		t.Fatal(err)
	}

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	conn := dial(t, url, "host:h:host-credential")
	t.Cleanup(func() { _ = conn.CloseNow() })
	waitConnections(t, server, 1)
	writeFrame(t, conn, Frame{
		Type:      TypePublish,
		MessageID: 1,
		Channel:   HostResultChannel("h"),
		Body:      hostReadyResult(t),
	})
	_ = readFrame(t, conn, TypeAck)
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		t.Fatal("HostReady readiness work did not start")
	}

	relayDone := make(chan struct{})
	go func() {
		server.ShutdownRelay()
		close(relayDone)
	}()
	select {
	case <-relayDone:
		t.Fatal("ShutdownRelay returned while HostReady readiness work was still running")
	case <-time.After(50 * time.Millisecond):
	}

	cancelService()
	select {
	case <-finished:
	case <-time.After(time.Second):
		t.Fatal("readiness work did not observe service context cancellation")
	}
	select {
	case <-relayDone:
	case <-time.After(time.Second):
		t.Fatal("ShutdownRelay did not return after service context cancellation")
	}
}
