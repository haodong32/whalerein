package ws

import (
	"context"
	"encoding/hex"
	"errors"
	"strconv"
	"strings"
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
	// writeTimeout bounds one socket write. A peer that stops reading must not
	// wedge the writer, its kick or its per-IP slot.
	writeTimeout = 10 * time.Second
	// closeTimeout bounds the best-effort CLOSE exchange during teardown.
	closeTimeout = time.Second
	// maxQueuedBytes bounds the outbound queue by bytes, not only by frames, so
	// a full queue cannot pin gigabytes of 1 MiB frames.
	maxQueuedBytes = 8 << 20
	// maxPendingBytes bounds unacknowledged reliable payloads per connection.
	maxPendingBytes = 8 << 20
	// maxDedupeEntries bounds the inbound message-id window.
	maxDedupeEntries = 65536
	// authCacheTTL bounds how long one channel decision is reused. Revocation
	// invalidates the cache directly instead of waiting for it to expire.
	authCacheTTL = 5 * time.Second
)

// permitReauthGrace lets a peer refresh an expired permit in band before the
// transport closes it, while non-REAUTH frames are refused immediately. It is a
// variable so tests can shorten it.
var permitReauthGrace = 10 * time.Second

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

	pendingMu  sync.Mutex
	ackWaiters map[uint64]chan struct{}
	pending    map[uint64]*pendingMessage

	dedupeMu sync.Mutex
	dedupe   map[uint64]time.Time

	lastPong atomic.Int64
	remote   string

	permitExpiry atomic.Int64

	ctx       context.Context
	cancel    context.CancelFunc
	queued    atomic.Int64
	pendBytes atomic.Int64

	authMu    sync.Mutex
	authCache map[string]time.Time

	dedupeOrder []uint64
}

func newConn(server *Server, principal Principal, socket *websocket.Conn, remote string, id uint64, epoch string, expiry time.Time) *Conn {
	ctx, cancel := context.WithCancel(context.Background())
	conn := &Conn{
		server: server, principal: principal, socket: socket, remote: remote, id: id, epoch: epoch,
		send: make(chan Frame, sendQueue), closed: make(chan struct{}),
		pending: map[uint64]*pendingMessage{}, ackWaiters: map[uint64]chan struct{}{},
		dedupe:    map[uint64]time.Time{},
		authCache: map[string]time.Time{}, ctx: ctx, cancel: cancel,
	}
	conn.lastPong.Store(time.Now().UnixNano())
	if !expiry.IsZero() {
		conn.permitExpiry.Store(expiry.UnixMilli())
	}
	return conn
}

func (c *Conn) context() context.Context { return c.ctx }

// expired reports whether the permit bound to this connection has passed.
func (c *Conn) expired() bool {
	expiry := c.permitExpiry.Load()
	return expiry > 0 && time.Now().UnixMilli() >= expiry
}

// invalidateAuth drops every cached channel decision. Revocation calls it so a
// stale allow cannot outlive the durable fence.
func (c *Conn) invalidateAuth() {
	c.authMu.Lock()
	c.authCache = map[string]time.Time{}
	c.authMu.Unlock()
}

// authorized runs the durable channel check, reusing a recent decision. The
// cache is short-lived and revocation invalidates it explicitly.
func (c *Conn) authorized(channel string, direction Direction) error {
	key := string(direction) + "|" + channel
	c.authMu.Lock()
	expiry, ok := c.authCache[key]
	c.authMu.Unlock()
	if ok && time.Now().Before(expiry) {
		return nil
	}
	err := c.server.authorize(c.context(), c.principal, channel, direction)
	if err != nil {
		return err
	}
	c.authMu.Lock()
	c.authCache[key] = time.Now().Add(authCacheTTL)
	c.authMu.Unlock()
	return nil
}

// publisher returns the authenticated identity of this connection instance.
// It travels with inbound messages so downstream handlers never infer the
// publisher from a client-supplied channel segment.
func (c *Conn) publisher() Publisher {
	return Publisher{
		Kind:       c.principal.Kind,
		HostID:     c.principal.HostID,
		DeviceID:   c.principal.DeviceID,
		SessionID:  c.principal.SessionID,
		Connection: c.ref(),
	}
}

// run owns the connection until it closes. The caller has already completed
// the handshake and registered the principal.
func (c *Conn) run() {
	c.server.registry.add(c)
	c.server.registry.publishPresence(c.principal, true)
	c.socket.SetReadLimit(int64(c.server.config.MaxFrame))
	go c.writeLoop()
	c.readLoop()
	c.closeWith(websocket.CloseNormalClosure, "closed")
	c.cancel()
	c.server.registry.remove(c)
	c.server.registry.publishPresence(c.principal, false)
	c.server.releaseIP(c.remote)
	c.server.releasePrincipal(c.principal)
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
			head := raw
			if len(head) > 48 {
				head = head[:48]
			}
			c.server.logger.Debug("ws frame rejected",
				"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
				"error", err.Error(), "length", len(raw), "head", hex.EncodeToString(head))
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
	// An expired permit refuses every frame except an in-band REAUTH, which may
	// still present a fresh permit for the same session.
	if c.expired() && frame.Type != TypeReauth {
		c.closeWith(ClosePermitExpired, "permit expired")
		return false
	}
	switch frame.Type {
	case TypeSubscribe:
		c.server.logger.Debug("ws subscribe",
			"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
			"channel", frame.Channel)
		if err := c.authorized(frame.Channel, DirectionSubscribe); err != nil {
			if errors.Is(err, ErrUnavailable) {
				c.closeWith(websocket.CloseInternalServerErr, "authority is unavailable")
				return false
			}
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
		// Presence is server-published only. A client that publishes there
		// could forge liveness for another principal, so the request is refused
		// without fan-out and without closing the connection.
		if strings.HasPrefix(frame.Channel, "presence/") {
			c.ack(frame, statusForbidden)
			return true
		}
		if err := c.authorized(frame.Channel, DirectionPublish); err != nil {
			if errors.Is(err, ErrUnavailable) {
				c.closeWith(websocket.CloseInternalServerErr, "authority is unavailable")
				return false
			}
			// A publish to a foreign channel is a policy violation, not a
			// revocation: refuse it and keep the connection usable.
			c.ack(frame, statusForbidden)
			return true
		}
		c.server.logger.Debug("ws publish",
			"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
			"channel", frame.Channel, "bytes", len(frame.Body))
		if frame.MessageID != 0 && c.seenInbound(frame.MessageID) {
			c.sendAck(frame)
			return true
		}
		// A zero deadline means "no deadline", not the Unix epoch. Treating
		// epoch as a real deadline made every Access-side subscription drop
		// frames published without one.
		deadline := time.Time{}
		if frame.Deadline != 0 {
			deadline = time.UnixMilli(frame.Deadline)
		}
		reliable := !isLiveChannel(frame.Channel)
		c.server.registry.publishFrom(c.publisher(), frame.Channel, frame.Body, frame.Correlation, reliable, deadline)
		if frame.MessageID != 0 {
			c.sendAck(frame)
		}
	case TypeAck:
		c.acknowledge(frame.MessageID)
	case TypePing:
		c.server.logger.Debug("ws ping",
			"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID))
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
		if err != nil || refreshed.ExpiresAt.IsZero() || !refreshed.ExpiresAt.After(time.Now()) {
			c.closeWith(CloseReauthFailed, "permit refresh failed")
			return false
		}
		if refreshed.DeviceID != c.principal.DeviceID || refreshed.SessionID != c.principal.SessionID {
			c.closeWith(CloseReauthFailed, "permit belongs to another session")
			return false
		}
		if c.server.Blocked(c.principal) {
			c.closeWith(ClosePolicyViolation, "principal is blocked")
			return false
		}
		c.permitExpiry.Store(refreshed.ExpiresAt.UnixMilli())
		c.invalidateAuth()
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
	c.server.logger.Debug("ws ack",
		"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
		"message_id", frame.MessageID, "status", status, "correlation", frame.Channel)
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
	expiry := time.NewTicker(time.Second)
	defer expiry.Stop()
	for {
		select {
		case <-c.closed:
			return
		case frame := <-c.send:
			c.releaseQueued(frame)
			if !c.writeFrame(frame) {
				return
			}
		case <-expiry.C:
			// A permit that passed its deadline without a successful REAUTH
			// ends the connection even when the peer sends nothing.
			deadline := c.permitExpiry.Load()
			if deadline > 0 && time.Now().UnixMilli() >= deadline+permitReauthGrace.Milliseconds() {
				c.closeWith(ClosePermitExpired, "permit expired")
				return
			}
		case <-ping.C:
			if time.Since(time.Unix(0, c.lastPong.Load())) > c.server.config.IdleTimeout {
				c.closeWith(CloseIdleTimeout, "idle timeout")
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
	_ = c.socket.SetWriteDeadline(time.Now().Add(writeTimeout))
	err = c.socket.WriteMessage(websocket.BinaryMessage, raw)
	if err == nil {
		c.bytesOut.Add(uint64(len(raw)))
	}
	if err != nil {
		// Tear down without taking writeMu again: this goroutine holds it.
		c.fail()
		return false
	}
	return true
}

// deliver enqueues one routed message. Reliable messages carry a fresh message
// id and stay pending until the peer acknowledges them.
func (c *Conn) deliver(channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32) {
	_, _ = c.deliverWithAck(channel, body, correlation, reliable, deadline, errorCode, false)
}

// deliverWithAck delivers one reliable message and returns a channel closed when
// the peer acknowledges it. A caller that needs delivery proof waits on the
// channel instead of assuming the transport wrote the frame.
func (c *Conn) deliverWithAck(channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32, wantAck bool) (<-chan struct{}, bool) {
	frame := Frame{Type: TypeDeliver, Channel: channel, Body: body, Correlation: correlation, ErrorCode: errorCode}
	var ack chan struct{}
	if reliable {
		frame.MessageID = c.server.nextMessageID()
		frame.Flags = flagReliable
		frame.Deadline = deadline.UnixMilli()
		c.pendingMu.Lock()
		if len(c.pending) >= maxPending || c.pendBytes.Load()+int64(len(body)) > maxPendingBytes {
			c.pendingMu.Unlock()
			c.closeWith(CloseSlowConsumer, "too many unacknowledged messages")
			return nil, false
		}
		c.pendBytes.Add(int64(len(body)))
		c.pending[frame.MessageID] = &pendingMessage{frame: frame, nextTry: time.Now(), body: body}
		if wantAck {
			ack = make(chan struct{})
			c.ackWaiters[frame.MessageID] = ack
		}
		c.pendingMu.Unlock()
	}
	if !c.enqueue(frame) && reliable {
		c.closeWith(CloseSlowConsumer, "outbound queue is full")
		return nil, false
	}
	return ack, reliable
}

func (c *Conn) enqueue(frame Frame) bool {
	size := int64(len(frame.Channel) + len(frame.Correlation) + len(frame.Body) + frameHeaderSize)
	if c.queued.Add(size) > maxQueuedBytes {
		c.queued.Add(-size)
		return false
	}
	select {
	case c.send <- frame:
		return true
	case <-c.closed:
		c.queued.Add(-size)
		return false
	default:
		c.queued.Add(-size)
		return false
	}
}

// frameSize accounting is released by the writer once the frame is written.
func (c *Conn) releaseQueued(frame Frame) {
	c.queued.Add(-int64(len(frame.Channel) + len(frame.Correlation) + len(frame.Body) + frameHeaderSize))
}

const frameHeaderSize = 2 + 2 + 8 + 8 + 8 + 4 + 2 + 2 + 4

func (c *Conn) acknowledge(messageID uint64) {
	c.pendingMu.Lock()
	if pending, ok := c.pending[messageID]; ok {
		c.pendBytes.Add(-int64(len(pending.body)))
		delete(c.pending, messageID)
	}
	if waiter, ok := c.ackWaiters[messageID]; ok {
		close(waiter)
		delete(c.ackWaiters, messageID)
	}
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
		if pending, ok := c.pending[id]; ok {
			c.pendBytes.Add(-int64(len(pending.body)))
			delete(c.pending, id)
		}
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
	if _, exists := c.dedupe[messageID]; exists {
		return true
	}
	// Evict expired entries from the front of the insertion ring and enforce a
	// hard capacity, so a client sending unique ids cannot grow the map for ten
	// minutes or force a full scan per frame.
	for len(c.dedupeOrder) > 0 {
		oldest := c.dedupeOrder[0]
		at, ok := c.dedupe[oldest]
		if ok && now.Sub(at) <= dedupeTTL && len(c.dedupe) < maxDedupeEntries {
			break
		}
		c.dedupeOrder = c.dedupeOrder[1:]
		delete(c.dedupe, oldest)
	}
	c.dedupe[messageID] = now
	c.dedupeOrder = append(c.dedupeOrder, messageID)
	return false
}

// closeWith closes the connection once with the given code after a best-effort
// CLOSE frame so the peer can distinguish a revocation from a network drop.
// The canceled context and the closed channel are published first, so a stuck
// data write can never keep the registry entry or the per-IP slot alive.
func (c *Conn) closeWith(code int, reason string) {
	c.close.Do(func() {
		c.server.logger.Debug("ws connection closing",
			"kind", c.principal.Kind, "device", pseudonym(c.principal.DeviceID),
			"host", pseudonym(c.principal.HostID), "code", code, "reason", reason)
		close(c.closed)
		c.cancel()
		// A data write may still hold writeMu behind a dead peer. The write
		// deadline bounds it; TryLock avoids waiting for it here.
		if c.writeMu.TryLock() {
			_ = c.socket.SetWriteDeadline(time.Now().Add(closeTimeout))
			raw, err := Encode(Frame{Type: TypeClose, ErrorCode: uint32(code), Body: []byte(reason)})
			if err == nil {
				_ = c.socket.WriteMessage(websocket.BinaryMessage, raw)
			}
			c.writeMu.Unlock()
		}
		_ = c.socket.WriteControl(websocket.CloseMessage,
			websocket.FormatCloseMessage(code, reason), time.Now().Add(closeTimeout))
		// Force the blocking ReadMessage to return so run() always removes the
		// registry entry and releases the IP and principal slots. A peer that
		// keeps TCP open without reading or writing must not pin a slot.
		_ = c.socket.SetReadDeadline(time.Now())
		_ = c.socket.Close()
	})
}

// fail tears down after a write error without re-entering writeMu.
func (c *Conn) fail() {
	c.close.Do(func() {
		close(c.closed)
		c.cancel()
		_ = c.socket.WriteControl(websocket.CloseMessage,
			websocket.FormatCloseMessage(websocket.CloseAbnormalClosure, "write failed"),
			time.Now().Add(closeTimeout))
		_ = c.socket.SetReadDeadline(time.Now())
		_ = c.socket.Close()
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
