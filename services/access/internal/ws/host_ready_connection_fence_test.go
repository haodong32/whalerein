package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

func TestHostReadyFromSupersededConnectionIsIgnored(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)

	var verified atomic.Int32
	var ready atomic.Int32
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	if err := server.BindHandlers(ctx, Handlers{
		VerifyReady: func(context.Context, string, *whalereinv1.HostReady) error {
			verified.Add(1)
			return nil
		},
		RememberKey: func(context.Context, string, []byte) error { return nil },
		Ready: func(context.Context, string, *whalereinv1.HostReady) error {
			ready.Add(1)
			return nil
		},
	}); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.ShutdownRelay)

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	first := dial(t, url, "host:h:host-credential")
	// Connection ids follow the accept order and HostConnection treats the
	// highest id as current, so the first connection must be admitted before
	// the second dial. Two racing handshakes could otherwise give the earlier
	// dial the higher id and make this test assert the opposite fence.
	waitConnections(t, server, 1)
	second := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 2)

	readyResult := hostReadyResult(t)

	writeFrame(t, first, Frame{
		Type:      TypePublish,
		MessageID: 1,
		Channel:   HostResultChannel("h"),
		Body:      readyResult,
	})
	_ = readFrame(t, first, TypeAck)
	if got := verified.Load(); got != 0 {
		t.Fatalf("superseded HostReady reached VerifyReady %d times", got)
	}

	writeFrame(t, second, Frame{
		Type:      TypePublish,
		MessageID: 2,
		Channel:   HostResultChannel("h"),
		Body:      readyResult,
	})
	_ = readFrame(t, second, TypeAck)
	if got := verified.Load(); got != 1 {
		t.Fatalf("current HostReady reached VerifyReady %d times, want 1", got)
	}
	deadline := time.Now().Add(2 * time.Second)
	for ready.Load() == 0 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if got := ready.Load(); got != 1 {
		t.Fatalf("current HostReady ran readiness %d times, want 1", got)
	}
}

func TestSupersededHostReadyDoesNotRunAsyncReadiness(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)

	var verified atomic.Int32
	var ready atomic.Int32
	entered := make(chan struct{})
	release := make(chan struct{})
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	if err := server.BindHandlers(ctx, Handlers{
		VerifyReady: func(context.Context, string, *whalereinv1.HostReady) error {
			if verified.Add(1) == 1 {
				close(entered)
				<-release
			}
			return nil
		},
		RememberKey: func(context.Context, string, []byte) error { return nil },
		Ready: func(context.Context, string, *whalereinv1.HostReady) error {
			ready.Add(1)
			return nil
		},
	}); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.ShutdownRelay)

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	first := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	readyResult := hostReadyResult(t)
	writeFrame(t, first, Frame{
		Type:      TypePublish,
		MessageID: 1,
		Channel:   HostResultChannel("h"),
		Body:      readyResult,
	})
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		t.Fatal("the first HostReady never reached VerifyReady")
	}

	_ = dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 2)
	close(release)
	_ = readFrame(t, first, TypeAck)

	deadline := time.Now().Add(500 * time.Millisecond)
	for ready.Load() == 0 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if got := ready.Load(); got != 0 {
		t.Fatalf("superseded HostReady ran asynchronous readiness %d times", got)
	}
}

func hostReadyResult(t *testing.T) []byte {
	t.Helper()
	readyBody, err := proto.Marshal(&whalereinv1.HostReady{
		HostId:                   "h",
		RelayVersion:             RelayEpoch,
		IdentityEd25519PublicKey: make([]byte, 32),
		IdentityPqPublicKey:      make([]byte, identity.PublicKeySize-32),
		Receive:                  accessReceiveAdvertisement(config.DefaultTransportEffective(), 2),
	})
	if err != nil {
		t.Fatal(err)
	}
	readyResult, err := proto.Marshal(&whalereinv1.HostResult{
		HostId:          "h",
		Status:          whalereinv1.OnlineStatus_succeeded,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		RelayVersion:    RelayEpoch,
		ResultBody:      readyBody,
	})
	if err != nil {
		t.Fatal(err)
	}
	return readyResult
}
