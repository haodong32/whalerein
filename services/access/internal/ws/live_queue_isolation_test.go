package ws

import (
	"bytes"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func newBlockedSocketConn(t *testing.T, server *Server, principal Principal) (*Conn, *websocket.Conn) {
	t.Helper()
	serverConnCh := make(chan *websocket.Conn, 1)
	hold := make(chan struct{})

	httpServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		sock, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		serverConnCh <- sock
		<-hold
	}))
	// LIFO cleanup: unblock the handler before httpServer.Close waits for it.
	t.Cleanup(httpServer.Close)
	t.Cleanup(func() { close(hold) })

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http")
	clientSock, _, err := websocket.Dial(t.Context(), url, nil)
	if err != nil {
		t.Fatalf("dial test socket: %v", err)
	}
	t.Cleanup(func() { _ = clientSock.CloseNow() })

	serverSock := <-serverConnCh
	t.Cleanup(func() { _ = serverSock.CloseNow() })

	conn := newConn(server, principal, serverSock, "127.0.0.1", 1, server.Epoch(), time.Time{}, 0)
	t.Cleanup(func() { conn.fail() })
	server.registry.add(conn)
	t.Cleanup(func() { server.registry.remove(conn) })
	return conn, clientSock
}

func TestLiveBestEffortBurstDoesNotEvictReliableOrDropControlAck(t *testing.T) {
	t.Run("reliable_delivery_survives_live_burst", func(t *testing.T) {
		server := newTestServer(t, newAuthFixture())
		principal := Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}
		conn, _ := newBlockedSocketConn(t, server, principal)
		fence := server.registry.fenceEpoch(principal)

		// Flood the outbound queue with sendQueue (256) best-effort /live frames.
		for i := 0; i < sendQueue; i++ {
			conn.deliver(fence, "host/h/device/d/live", []byte("delta"), "", false, time.Time{}, 0)
		}
		if got := len(conn.send); got != 0 {
			t.Fatalf("best-effort /live frames occupied %d reliable send slots, want 0", got)
		}
		if got := len(conn.liveSend); got != bestEffortQueueLimit {
			t.Fatalf("best-effort /live frames occupied %d liveSend slots, want %d", got, bestEffortQueueLimit)
		}

		// A reliable event frame must still enqueue without evicting the connection with 4408.
		_, ok := conn.deliverFrame(fence, "host/h/device/d/event", []byte("important-event"), "corr-1", true, time.Time{}, 0, ReplyHint{}, false)
		if !ok {
			t.Fatalf("reliable delivery failed after best-effort /live burst (closed=%v, queued=%d)", conn.isClosed(), len(conn.send))
		}
		if conn.isClosed() {
			t.Fatal("connection was evicted with CloseSlowConsumer after best-effort /live burst")
		}
	})

	t.Run("control_ack_not_silently_dropped_after_live_burst", func(t *testing.T) {
		server := newTestServer(t, newAuthFixture())
		principal := Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}
		conn, _ := newBlockedSocketConn(t, server, principal)
		fence := server.registry.fenceEpoch(principal)

		// Flood the outbound queue with sendQueue (256) best-effort /live frames.
		for i := 0; i < sendQueue; i++ {
			conn.deliver(fence, "host/h/device/d/live", []byte("delta"), "", false, time.Time{}, 0)
		}

		// Subscribe must enqueue its TypeAck rather than silently dropping it.
		if !conn.handle(Frame{Type: TypeSubscribe, MessageID: 42, Channel: "host/h/device/d/event"}) {
			t.Fatal("handle(TypeSubscribe) unexpectedly closed connection")
		}
		if conn.isClosed() {
			t.Fatal("connection closed after TypeSubscribe despite only best-effort /live burst")
		}

		foundAck := false
		for len(conn.send) > 0 {
			f := <-conn.send
			if f.Type == TypeAck && f.MessageID == 42 {
				foundAck = true
				break
			}
		}
		if !foundAck {
			t.Fatal("TypeAck for TypeSubscribe (MessageID=42) was silently dropped from outbound queue")
		}
	})

	t.Run("best_effort_byte_budget_reserves_headroom_for_reliable_and_ack", func(t *testing.T) {
		server := newTestServer(t, newAuthFixture())
		principal := Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}
		conn, _ := newBlockedSocketConn(t, server, principal)
		fence := server.registry.fenceEpoch(principal)

		// Send large 512 KiB best-effort frames past bestEffortBytesLimit (4 MiB)
		// while staying well under bestEffortQueueLimit (128 frames).
		largeBody := bytes.Repeat([]byte("x"), 512<<10)
		for i := 0; i < 20; i++ {
			conn.deliver(fence, "host/h/device/d/live", largeBody, "", false, time.Time{}, 0)
		}
		if queued := conn.queued.Load(); queued != 0 {
			t.Fatalf("reliable byte occupancy after best-effort burst = %d, want 0", queued)
		}
		if liveQueued := conn.liveQueued.Load(); liveQueued <= 0 || liveQueued > bestEffortBytesLimit {
			t.Fatalf("best-effort byte occupancy = %d, want (0, %d]", liveQueued, bestEffortBytesLimit)
		}

		// Reliable delivery and control ACK still fit in the reserved half.
		_, ok := conn.deliverFrame(fence, "host/h/device/d/event", largeBody, "corr-big", true, time.Time{}, 0, ReplyHint{}, false)
		if !ok || conn.isClosed() {
			t.Fatalf("reliable delivery failed after best-effort byte burst: ok=%v closed=%v", ok, conn.isClosed())
		}
		if !conn.handle(Frame{Type: TypeSubscribe, MessageID: 77, Channel: "host/h/device/d/event"}) || conn.isClosed() {
			t.Fatal("TypeSubscribe failed after best-effort byte burst")
		}
	})

	t.Run("control_ack_closes_slow_consumer_when_queue_saturated_by_reliable", func(t *testing.T) {
		for _, mode := range []string{"ack", "sendAck"} {
			t.Run(mode, func(t *testing.T) {
				server := newTestServer(t, newAuthFixture())
				principal := Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}
				conn, _ := newBlockedSocketConn(t, server, principal)
				fence := server.registry.fenceEpoch(principal)

				// Fill the entire sendQueue with reliable deliveries.
				for i := 0; i < sendQueue; i++ {
					_, ok := conn.deliverFrame(fence, "host/h/device/d/event", []byte("r"), "", true, time.Time{}, 0, ReplyHint{}, false)
					if !ok {
						t.Fatalf("reliable frame %d unexpectedly failed to enqueue", i)
					}
				}
				if conn.isClosed() {
					t.Fatal("connection closed before queue overflow")
				}

				if mode == "ack" {
					conn.ack(Frame{Type: TypeSubscribe, MessageID: 99, Channel: "host/h/device/d/event"}, statusOK)
				} else {
					conn.sendAck(Frame{Type: TypePublish, MessageID: 99, Correlation: "c1"})
				}
				if !conn.isClosed() {
					t.Fatalf("%s silently dropped ACK instead of closing slow consumer", mode)
				}
			})
		}
	})
}

func TestLiveQueuePriorityReliablePreemptsQueuedLive(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	principal := Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}
	conn, clientSock := newBlockedSocketConn(t, server, principal)
	fence := server.registry.fenceEpoch(principal)

	// Before writeLoop starts (simulating a blocked socket write), enqueue 20
	// best-effort /live frames followed by 1 reliable event frame.
	const liveCount = 20
	for i := 0; i < liveCount; i++ {
		conn.deliver(fence, "host/h/device/d/live", []byte(fmt.Sprintf("live-%d", i)), "", false, time.Time{}, 0)
	}
	_, ok := conn.deliverFrame(fence, "host/h/device/d/event", []byte("urgent-event"), "corr-urgent", true, time.Time{}, 0, ReplyHint{}, false)
	if !ok {
		t.Fatal("reliable event failed to enqueue behind /live frames")
	}

	// Release the writer loop; the reliable event must be delivered BEFORE
	// the queued /live frames.
	go conn.writeLoop()

	first := readFrame(t, clientSock, TypeDeliver)
	if first.Channel != "host/h/device/d/event" || string(first.Body) != "urgent-event" || first.MessageID == 0 {
		t.Fatalf("first delivered frame = {channel:%q body:%q msgID:%d}, want reliable urgent-event before queued /live frames",
			first.Channel, string(first.Body), first.MessageID)
	}

	// All 20 queued /live frames should still follow in FIFO order.
	for i := 0; i < liveCount; i++ {
		f := readFrame(t, clientSock, TypeDeliver)
		want := fmt.Sprintf("live-%d", i)
		if f.Channel != "host/h/device/d/live" || string(f.Body) != want || f.MessageID != 0 {
			t.Fatalf("live frame %d = {channel:%q body:%q msgID:%d}, want %q",
				i, f.Channel, string(f.Body), f.MessageID, want)
		}
	}
}

func TestWriteLoopPermitExpiryNotStarvedBySustainedSendTraffic(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	principal := Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}

	serverConnCh := make(chan *websocket.Conn, 1)
	hold := make(chan struct{})
	httpServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		sock, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		serverConnCh <- sock
		<-hold
	}))
	t.Cleanup(httpServer.Close)
	t.Cleanup(func() { close(hold) })

	url := "ws" + strings.TrimPrefix(httpServer.URL, "http")
	clientSock, _, err := websocket.Dial(t.Context(), url, nil)
	if err != nil {
		t.Fatalf("dial test socket: %v", err)
	}
	t.Cleanup(func() { _ = clientSock.CloseNow() })

	serverSock := <-serverConnCh
	t.Cleanup(func() { _ = serverSock.CloseNow() })

	expiredAt := time.Now().Add(-permitReauthGrace - time.Second)
	conn := newConn(server, principal, serverSock, "127.0.0.1", 1, server.Epoch(), expiredAt, 0)
	t.Cleanup(func() { conn.fail() })
	server.registry.add(conn)
	t.Cleanup(func() { server.registry.remove(conn) })

	// Drain clientSock so writeLoop never blocks on socket writes.
	drainDone := make(chan struct{})
	go func() {
		defer close(drainDone)
		for {
			if _, _, err := clientSock.Read(t.Context()); err != nil {
				return
			}
		}
	}()

	// Pre-fill conn.send to capacity and keep it continuously saturated so
	// stage 1 of writeLoop always sees a ready frame in conn.send.
	frame := Frame{Type: TypeAck, MessageID: 1}
	for len(conn.send) < cap(conn.send) {
		conn.send <- frame
	}
	stopFeed := make(chan struct{})
	feedDone := make(chan struct{})
	go func() {
		defer close(feedDone)
		for {
			select {
			case <-stopFeed:
				return
			case <-conn.closed:
				return
			case conn.send <- frame:
			}
		}
	}()
	t.Cleanup(func() {
		close(stopFeed)
		<-feedDone
	})

	go conn.writeLoop()

	select {
	case <-conn.closed:
		// Success: permit expiry closed the connection despite sustained c.send traffic.
	case <-time.After(2500 * time.Millisecond):
		t.Fatal("expired permit connection did not close within 2.5s under sustained c.send traffic (expiry.C starved)")
	}
}
