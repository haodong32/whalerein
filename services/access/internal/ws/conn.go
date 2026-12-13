package ws

import (
	"context"
	"strconv"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gorilla/websocket"
)

const (
	// sendQueue is the ordered outbound queue depth per connection.
	sendQueue = 256
	// maxSubscriptions bounds one connection's channel set.
	maxSubscriptions = 256
	// dedupeTTL is how long a received message id stays known.
	dedupeTTL = 10 * time.Minute
	// retryInterval is the minimum delay before an unacknowledged reliable
	// message is sent again.
	retryInterval = 500 * time.Millisecond
	// maxPending bounds unacknowledged reliable messages.
	maxPending = 1024
)

// pendingMessage is one reliable delivery awaiting its ACK.
type pendingMessage struct {
	frame   Frame
	nextTry time.Time
	body    []byte
}

// Conn is one authenticated WebSocket connection.
type Conn struct {
	server    *Server
	principal Principal
	socket    *websocket.Conn
	// id is unique within one server epoch; the pair names this connection
	// instance for revocation receipts and usage accounting.
	id    uint64
	epoch string
	// bytesIn and bytesOut are cumulative wire bytes in each direction.
	bytesIn   atomic.Uint64
	bytesOut  atomic.Uint64
	usageOnce atomic.Bool

	send    chan Frame
	closed  chan struct{}
	close   sync.Once
	writeMu sync.Mutex

	pendingMu sync.Mutex
	pending   map[uint64]*pendingMessage

	dedupeMu sync.Mutex
	dedupe   map[uint64]time.Time

	lastPong atomic.Int64
	remote   string
}

func newConn(server *Server, principal Principal, socket *websocket.Conn, remote string, id uint64, epoch string) *Conn {
	conn := &Conn{
		server: server, principal: principal, socket: socket, remote: remote, id: id, epoch: epoch,
		send: make(chan Frame, sendQueue), closed: make(chan struct{}),
		pending: map[uint64]*pendingMessage{}, dedupe: map[uint64]time.Time{},
	}
	conn.lastPong.Store(time.Now().UnixNano())
	return conn
}

func (c *Conn) context() context.Context { return context.Background() }

// run owns the connection until it closes. The caller has already completed
// the handshake and registered the principal.
func (c *Conn) run() {
	c.server.registry.add(c)
	c.server.registry.publishPresence(c.principal, true)
	c.socket.SetReadLimit(int64(c.server.config.MaxFrame))
	go c.writeLoop()
	c.readLoop()
	c.closeWith(websocket.CloseNormalClosure, "closed")
	c.server.registry.remove(c)
	c.server.registry.publishPresence(c.principal, false)
	c.server.releaseIP(c.remote)
	_ = c.socket.Close()
}

func (c *Conn) readLoop() {
	for {
		_, raw, err := c.socket.ReadMessage()
		if err != nil {
			return
		}
		c.bytesIn.Add(uint64(len(raw)))
		frame, err := Decode(raw, c.server.config.MaxFrame)
		if err != nil {
			c.closeWith(websocket.CloseProtocolError, "invalid frame")
			return
		}
		if !c.handle(frame) {
			return
		}
	}
}

// handle processes one frame and reports whether the connection stays open.
func (c *Conn) handle(frame Frame) bool {
	switch frame.Type {
	case TypeSubscribe:
		if err := c.server.authorize(c.context(), c.principal, frame.Channel); err != nil {
			c.ack(frame, statusForbidden)
			return true
		}
		if !c.server.registry.subscribe(c, frame.Channel) {
			c.ack(frame, statusTooManySubscriptions)
			return true
		}
		c.ack(frame, statusOK)
	case TypeUnsubscribe:
		c.server.registry.unsubscribe(c, frame.Channel)
		c.ack(frame, statusOK)
	case TypePublish:
		if err := c.server.authorize(c.context(), c.principal, frame.Channel); err != nil {
			// A publish to a foreign channel is a protocol violation, not a
			// silently dropped message.
			c.closeWith(CloseRevoked, "channel is not authorized")
			return false
		}
		if frame.MessageID != 0 && c.seenInbound(frame.MessageID) {
			c.sendAck(frame)
			return true
		}
		deadline := time.UnixMilli(frame.Deadline)
		reliable := !isLiveChannel(frame.Channel)
		c.server.registry.publish(frame.Channel, frame.Body, frame.Correlation, reliable, deadline)
		if frame.MessageID != 0 {
			c.sendAck(frame)
		}
	case TypeAck:
		c.acknowledge(frame.MessageID)
	case TypePing:
		c.enqueue(Frame{Type: TypePong, MessageID: frame.MessageID})
		c.lastPong.Store(time.Now().UnixNano())
	case TypePong:
		c.lastPong.Store(time.Now().UnixNano())
	case TypeReauth:
		if c.principal.Kind != KindDevice {
			c.closeWith(ClosePermitExpired, "reauth is not accepted for this principal")
			return false
		}
		refreshed, err := c.server.authenticator.AuthenticateDeviceToken(c.context(), string(frame.Body))
		if err != nil {
			c.closeWith(ClosePermitExpired, "permit refresh failed")
			return false
		}
		if refreshed.DeviceID != c.principal.DeviceID || refreshed.SessionID != c.principal.SessionID {
			c.closeWith(CloseReauthFailed, "permit belongs to another session")
			return false
		}
		c.lastPong.Store(time.Now().UnixNano())
	case TypeClose:
		return false
	case TypeDeliver:
		c.closeWith(websocket.CloseProtocolError, "deliver is server-to-client only")
		return false
	default:
		c.closeWith(websocket.CloseProtocolError, "unsupported frame")
		return false
	}
	return true
}

// status codes carried by ACK frames for control requests.
const (
	statusOK                   uint32 = 0
	statusForbidden            uint32 = 1
	statusTooManySubscriptions uint32 = 2
)

func (c *Conn) ack(frame Frame, status uint32) {
	c.enqueue(Frame{Type: TypeAck, MessageID: frame.MessageID, Correlation: frame.Channel, ErrorCode: status})
}

func (c *Conn) sendAck(frame Frame) {
	c.enqueue(Frame{Type: TypeAck, MessageID: frame.MessageID, Correlation: frame.Correlation})
}

func (c *Conn) writeLoop() {
	ping := time.NewTicker(c.server.config.PingInterval)
	defer ping.Stop()
	retry := time.NewTicker(retryInterval)
	defer retry.Stop()
	for {
		select {
		case <-c.closed:
			return
		case frame := <-c.send:
			if !c.writeFrame(frame) {
				return
			}
		case <-ping.C:
			if time.Since(time.Unix(0, c.lastPong.Load())) > c.server.config.IdleTimeout {
				c.closeWith(ClosePermitExpired, "idle timeout")
				return
			}
			if !c.writeFrame(Frame{Type: TypePing}) {
				return
			}
		case <-retry.C:
			c.retryPending()
		}
	}
}

func (c *Conn) writeFrame(frame Frame) bool {
	raw, err := Encode(frame)
	if err != nil {
		return false
	}
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	err = c.socket.WriteMessage(websocket.BinaryMessage, raw)
	if err == nil {
		c.bytesOut.Add(uint64(len(raw)))
	}
	if err != nil {
		c.closeWith(websocket.CloseAbnormalClosure, "write failed")
		return false
	}
	return true
}

// deliver enqueues one routed message. Reliable messages carry a fresh message
// id and stay pending until the peer acknowledges them.
func (c *Conn) deliver(channel string, body []byte, correlation string, reliable bool, deadline time.Time) {
	frame := Frame{Type: TypeDeliver, Channel: channel, Body: body, Correlation: correlation}
	if reliable {
		frame.MessageID = c.server.nextMessageID()
		frame.Flags = flagReliable
		frame.Deadline = deadline.UnixMilli()
		c.pendingMu.Lock()
		if len(c.pending) >= maxPending {
			c.pendingMu.Unlock()
			c.closeWith(CloseSlowConsumer, "too many unacknowledged messages")
			return
		}
		c.pending[frame.MessageID] = &pendingMessage{frame: frame, nextTry: time.Now(), body: body}
		c.pendingMu.Unlock()
	}
	if !c.enqueue(frame) && reliable {
		c.closeWith(CloseSlowConsumer, "outbound queue is full")
	}
}

func (c *Conn) enqueue(frame Frame) bool {
	select {
	case c.send <- frame:
		return true
	case <-c.closed:
		return false
	default:
		return false
	}
}

func (c *Conn) acknowledge(messageID uint64) {
	c.pendingMu.Lock()
	delete(c.pending, messageID)
	c.pendingMu.Unlock()
}

func (c *Conn) retryPending() {
	now := time.Now()
	c.pendingMu.Lock()
	expired := make([]uint64, 0)
	resend := make([]Frame, 0)
	for id, pending := range c.pending {
		if pending.frame.Deadline > 0 && now.UnixMilli() >= pending.frame.Deadline {
			expired = append(expired, id)
			continue
		}
		if now.Before(pending.nextTry) {
			continue
		}
		pending.nextTry = now.Add(retryInterval)
		resend = append(resend, pending.frame)
	}
	for _, id := range expired {
		delete(c.pending, id)
	}
	c.pendingMu.Unlock()
	for _, frame := range resend {
		c.enqueue(frame)
	}
}

// seenInbound records a message id and reports whether it was already handled.
func (c *Conn) seenInbound(messageID uint64) bool {
	c.dedupeMu.Lock()
	defer c.dedupeMu.Unlock()
	now := time.Now()
	for id, at := range c.dedupe {
		if now.Sub(at) > dedupeTTL {
			delete(c.dedupe, id)
		}
	}
	if _, exists := c.dedupe[messageID]; exists {
		return true
	}
	c.dedupe[messageID] = now
	return false
}

// closeWith closes the connection once with the given code after sending a
// CLOSE frame so the peer can distinguish a revocation from a network drop.
func (c *Conn) closeWith(code int, reason string) {
	c.close.Do(func() {
		_ = c.writeFrame(Frame{Type: TypeClose, ErrorCode: uint32(code), Body: []byte(reason)})
		_ = c.socket.WriteControl(websocket.CloseMessage,
			websocket.FormatCloseMessage(code, reason), time.Now().Add(time.Second))
		close(c.closed)
	})
}

func (c *Conn) isClosed() bool {
	select {
	case <-c.closed:
		return true
	default:
		return false
	}
}

// flags carried on delivery frames.
const (
	flagReliable   uint16 = 1
	flagBestEffort uint16 = 0
)

// UsageSample is one cumulative byte reading for one connection instance.
// Reference names the instance; ConnSeq is always 1 because a new connection
// starts a new reference and its counters start at zero.
type UsageSample struct {
	Kind      string
	HostID    string
	DeviceID  string
	Reference string
	Epoch     string
	InBytes   uint64
	OutBytes  uint64
	ConnSeq   uint64
}

// Ref names one live connection instance for revocation receipts.
type Ref struct {
	Epoch     string
	ID        uint64
	ClientID  string
	Kind      string
	HostID    string
	DeviceID  string
	SessionID string
}

func (c *Conn) clientID() string {
	switch c.principal.Kind {
	case KindHost:
		return "host:" + c.principal.HostID
	case KindDevice:
		if c.principal.SessionID != "" {
			return "session:" + c.principal.SessionID
		}
		return "device:" + c.principal.DeviceID
	}
	return ""
}

func (c *Conn) usage() UsageSample {
	return UsageSample{
		Kind:      c.principal.Kind,
		HostID:    c.principal.HostID,
		DeviceID:  c.principal.DeviceID,
		Reference: c.epoch + ":" + strconv.FormatUint(c.id, 10),
		Epoch:     c.epoch,
		InBytes:   c.bytesIn.Load(),
		OutBytes:  c.bytesOut.Load(),
		ConnSeq:   1,
	}
}

func (c *Conn) ref() Ref {
	return Ref{
		Epoch: c.epoch, ID: c.id, ClientID: c.clientID(), Kind: c.principal.Kind,
		HostID: c.principal.HostID, DeviceID: c.principal.DeviceID, SessionID: c.principal.SessionID,
	}
}
