package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func publishAckServer(t *testing.T) (*Server, string) {
	t.Helper()
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	return server, "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
}

// A reliable publish is only "published" once the peer acknowledged the
// delivery; a dropped ACK must surface as a failed publish, not as success.
func TestPublishAcknowledgedWaitsForThePeerAck(t *testing.T) {
	server, url := publishAckServer(t)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	subscribe := Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/request"}
	writeFrame(t, host, subscribe)
	if ack := readFrame(t, host, TypeAck); ack.MessageID != 1 {
		t.Fatalf("subscribe ack id = %d", ack.MessageID)
	}

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		done <- server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
	}()

	deliver := readFrame(t, host, TypeDeliver)
	if deliver.MessageID == 0 {
		t.Fatal("reliable delivery carried no message id")
	}
	writeFrame(t, host, Frame{Type: TypeAck, MessageID: deliver.MessageID})
	if ok := <-done; !ok {
		t.Fatal("an acknowledged publish reported failure")
	}
}

func TestPublishAcknowledgedFailsWithoutAClientAck(t *testing.T) {
	server, url := publishAckServer(t)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/request"})
	_ = readFrame(t, host, TypeAck)

	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("an unacknowledged publish reported success")
	}
}

func TestPublishAcknowledgedFailsWithoutSubscribers(t *testing.T) {
	server, _ := publishAckServer(t)
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish with no subscriber reported success")
	}
}
