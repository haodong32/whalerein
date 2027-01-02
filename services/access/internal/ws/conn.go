package ws

import (
	"context"
	"errors"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/coder/websocket"
)

const (
	// sendQueue is the ordered outbound queue depth per connection.
	sendQueue = 256
	// maxSubscriptions bounds one connection's channel set.
	maxSubscriptions = 256
	// maxPending bounds unacknowledged reliable messages.
	maxPending = 1024
	// writeTimeout bounds one socket write. A peer that stops reading must not
	// wedge the writer, its kick or its per-IP slot.
	writeTimeout = 10 * time.Second
	// maxQueuedBytes bounds the outbound queue by bytes, not only by frames, so
	// a full queue cannot pin gigabytes of 1 MiB frames.
	maxQueuedBytes = 8 << 20
	// bestEffortQueueLimit and bestEffortBytesLimit bound the dedicated
	// best-effort (/live) channel so droppable streaming bursts can never
	// evict reliable deliveries, drop control ACKs, or sit FIFO-ahead of them.
	bestEffortQueueLimit = sendQueue / 2
	bestEffortBytesLimit = maxQueuedBytes / 2
	// maxPendingBytes bounds unacknowledged reliable payloads per connection.
	maxPendingBytes = 8 << 20
	// authCacheTTL bounds how long one channel decision is reused. Revocation
	// invalidates the cache directly instead of waiting for it to expire.
	authCacheTTL = 5 * time.Second
)

// closeTimeoutNanos bounds the best-effort CLOSE exchange during teardown so a
// peer that stopped reading cannot stall kick or disconnect cleanup for
// coder/websocket's 5-second default close handshake. Stored atomically so
// tests can tune it without racing background close goroutines.
var closeTimeoutNanos atomic.Int64

func init() {
	closeTimeoutNanos.Store(int64(time.Second))
}

func currentCloseTimeout() time.Duration {
	return time.Duration(closeTimeoutNanos.Load())
}

// permitReauthGrace lets a peer refresh an expired permit in band before the
// transport closes it, while non-REAUTH frames are refused immediately. It is a
// variable so tests can shorten it.
var permitReauthGrace = 10 * time.Second

// pendingMessage tracks one unacknowledged reliable delivery for slow-consumer
// backpressure and deadline pruning. TCP already delivers bytes reliably on a
// live WebSocket, so the server never retains or resends payload copies.
type pendingMessage struct {
	bytes    int64
	deadline int64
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
	bytesIn  atomic.Uint64
	bytesOut atomic.Uint64
	// usageSeq numbers the drains of this connection: 1 on the first reading,
	// then one per later drain or the final closed reading. The meter uses it
	// to tell a fresh connection from a reference whose baseline it no longer
	// holds after an eviction or an earlier Access process.
	usageSeq  atomic.Uint64
	usageOnce atomic.Bool

	send     chan Frame
	liveSend chan Frame
	closed   chan struct{}
	close    sync.Once

	pendingMu sync.Mutex
	// ackWaiters carries the delivery result: true for a peer ACK, false for a
	// pruned expired waiter.
	ackWaiters map[uint64]chan bool
	pending    map[uint64]*pendingMessage

	remote string

	// permitMu serializes the expiry decision with a REAUTH refresh. A refresh
	// in flight also defers the expiry close so a peer that is refreshing is
	// never clobbered by the ticker.
	permitMu       sync.Mutex
	permitExpiry   atomic.Int64
	reauthInFlight atomic.Int64
	// presenceDeferred is set when the connection registers with an already
	// expired permit. The connection stays available for the in-band REAUTH
	// grace, but online presence is published only after a refresh extends the
	// permit instead of racing the 4401 close.
	presenceDeferred atomic.Bool

	// fence is the registry fence epoch this connection last proved. Registry
	// subscription compares it under the registry lock.
	fence uint64
	// handshakeEpoch is the registry revocation epoch captured before the
	// handshake authenticated the principal. Registration refuses the
	// connection when a revocation or enforcement action happened since then.
	handshakeEpoch uint64

	ctx        context.Context
	cancel     context.CancelFunc
	queued     atomic.Int64
	liveQueued atomic.Int64
	pendBytes  atomic.Int64

	authMu    sync.Mutex
	authCache map[string]time.Time
}

func newConn(server *Server, principal Principal, socket *websocket.Conn, remote string, id uint64, epoch string, expiry time.Time, handshakeEpoch uint64) *Conn {
	ctx, cancel := context.WithCancel(context.Background())
	conn := &Conn{
		server: server, principal: principal, socket: socket, remote: remote, id: id, epoch: epoch,
		handshakeEpoch: handshakeEpoch,
		send:           make(chan Frame, sendQueue),
		liveSend:       make(chan Frame, bestEffortQueueLimit),
		closed:         make(chan struct{}),
		pending:        map[uint64]*pendingMessage{}, ackWaiters: map[uint64]chan bool{},
		authCache: map[string]time.Time{}, ctx: ctx, cancel: cancel,
	}
	if !expiry.IsZero() {
		conn.permitExpiry.Store(expiry.UnixMilli())
	}
	return conn
}

func (c *Conn) context() context.Context { return c.ctx }

// closeIfPermitExpired closes the connection with 4401 only when the permit is
// still expired at the moment of the close and no REAUTH is in flight. The check
// and the close run under permitMu, the same lock REAUTH uses to publish a
// refreshed deadline, so a concurrent refresh is never clobbered.
func (c *Conn) closeIfPermitExpired(now time.Time, grace time.Duration) bool {
	c.permitMu.Lock()
	defer c.permitMu.Unlock()
	if c.reauthInFlight.Load() > 0 {
		return false
	}
	deadline := c.permitExpiry.Load()
	if deadline <= 0 || now.UnixMilli() < deadline+grace.Milliseconds() {
		return false
	}
	c.closeWith(ClosePermitExpired, "permit expired")
	return true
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
		// A cached allow is usable only while the principal's fence is unchanged.
		// If it moved, the durable check below decides again.
		if c.server.registry.fenceEpoch(c.principal) == c.fence {
			return nil
		}
		c.invalidateAuth()
	}
	// Capture the fence before the durable check: a revocation that lands while
	// the check runs must invalidate the allow before it can be installed.
	fence := c.server.registry.fenceEpoch(c.principal)
	err := c.server.authorize(c.context(), c.principal, channel, direction)
	if err != nil {
		return err
	}
	if !c.server.registry.commitFence(c, fence) {
		return ErrForbidden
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
	expired := c.permitExpiry.Load() > 0 && c.permitExpiry.Load() <= time.Now().UnixMilli()
	c.presenceDeferred.Store(expired)
	admitted, transition := c.server.registry.tryAdd(c)
	if !admitted {
		// A revocation or enforcement action landed between this handshake's
		// authentication and registration. Refuse the connection before any
		// subscription exists; 1013 is a retryable close so an unrelated
		// enforcement does not look like a credential rejection.
		c.server.logger.Debug("ws handshake admission fenced by a concurrent revocation",
			"kind", c.principal.Kind, "device", pseudonym(c.principal.DeviceID),
			"host", pseudonym(c.principal.HostID))
		c.closeWith(int(websocket.StatusTryAgainLater), "authority changed during handshake")
		c.cancel()
		c.server.releaseIP(c.remote)
		c.server.releasePrincipal(c.principal)
		return
	}
	if transition && !expired {
		c.server.registry.publishPresence(c.principal, true)
	}
	// A bound Device learns the Host's current presence immediately instead of
	// inferring liveness from its own Access subscription. The snapshot is
	// ordered against concurrent Host connect/disconnect transitions by the
	// registry's presence sequencer.
	if c.principal.Kind == KindDevice && c.principal.HostID != "" {
		c.server.registry.sendHostPresenceSnapshot(c)
	}
	c.socket.SetReadLimit(int64(c.server.config.MaxFrame))
	go c.writeLoop()
	go c.pingLoop()
	c.readLoop()
	c.closeWith(int(websocket.StatusNormalClosure), "closed")
	c.cancel()
	if c.server.registry.remove(c) {
		c.server.registry.publishPresence(c.principal, false)
	}
	c.server.releaseIP(c.remote)
	c.server.releasePrincipal(c.principal)
}

func (c *Conn) readLoop() {
	for {
		messageType, raw, err := c.socket.Read(c.ctx)
		if err != nil {
			return
		}
		if messageType != websocket.MessageBinary {
			// The wire contract is binary protobuf. A text frame is not a
			// recoverable policy refusal, so close with 1003.
			c.closeWith(int(websocket.StatusUnsupportedData), "binary frames only")
			return
		}
		c.bytesIn.Add(uint64(len(raw)))
		frame, err := Decode(raw, c.server.config.MaxFrame)
		if err != nil {
			// Never log frame bytes: a malformed REAUTH frame can carry the head
			// of the bearer permit. Length and decode error are enough to debug.
			c.server.logger.Debug("ws frame rejected",
				"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
				"error", err.Error(), "length", len(raw))
			code := websocket.StatusProtocolError
			if errors.Is(err, ErrFrameSize) {
				code = websocket.StatusMessageTooBig
			}
			c.closeWith(int(code), "invalid frame")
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
	if frame.Type != TypeReauth && c.closeIfPermitExpired(time.Now(), 0) {
		return false
	}
	switch frame.Type {
	case TypeSubscribe:
		c.server.logger.Debug("ws subscribe",
			"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
			"channel", frame.Channel)
		if err := c.authorized(frame.Channel, DirectionSubscribe); err != nil {
			if errors.Is(err, ErrUnavailable) {
				c.closeWith(int(websocket.StatusInternalError), "authority is unavailable")
				return false
			}
			c.ack(frame, statusForbidden)
			return true
		}
		ok, fenced := c.server.registry.subscribe(c, frame.Channel)
		if fenced {
			// The fence moved after the allow decision. Drop the cache so the
			// peer's retry re-runs the durable check instead of reusing the allow.
			c.invalidateAuth()
			c.ack(frame, statusForbidden)
			return true
		}
		if !ok {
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
				c.closeWith(int(websocket.StatusInternalError), "authority is unavailable")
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
		// A zero deadline means "no deadline", not the Unix epoch. Treating
		// epoch as a real deadline made every Access-side subscription drop
		// frames published without one.
		deadline := time.Time{}
		if frame.Deadline != 0 {
			deadline = time.UnixMilli(frame.Deadline)
		}
		// Validate the relay epoch and body shape before acknowledging. An ACK
		// with status 0 promises that Access accepted and routed the frame.
		parsed, parseErr := ParseChannel(frame.Channel)
		if parseErr != nil || c.server.validatePublishedBody(parsed, frame.Body, frame.Correlation) != nil {
			if frame.MessageID != 0 {
				c.ack(frame, statusForbidden)
			}
			return true
		}
		reliable := !isLiveChannel(frame.Channel)
		c.server.registry.publishFrom(c.publisher(), c.id, frame.Channel, frame.Body, frame.Correlation, reliable, deadline)
		if frame.MessageID != 0 {
			c.sendAck(frame)
		}
	case TypeAck:
		c.acknowledge(frame.MessageID)
	case TypeReauth:
		if c.principal.Kind != KindDevice {
			c.closeWith(ClosePermitExpired, "reauth is not accepted for this principal")
			return false
		}
		c.reauthInFlight.Add(1)
		defer c.reauthInFlight.Add(-1)
		refreshed, err := c.server.authenticator.AuthenticateDeviceToken(c.context(), string(frame.Body))
		if err != nil {
			// An unavailable authority store or stale revocation cursor is
			// retryable infrastructure, not proof that the permit is bad. Report
			// it as 1011 so the client treats it like other service outages
			// instead of starting permit refresh/reconnect churn.
			if errors.Is(err, ErrUnavailable) {
				c.closeWith(int(websocket.StatusInternalError), "authority is unavailable")
				return false
			}
			c.closeWith(CloseReauthFailed, "permit refresh failed")
			return false
		}
		if refreshed.ExpiresAt.IsZero() || !refreshed.ExpiresAt.After(time.Now()) {
			c.closeWith(CloseReauthFailed, "permit refresh failed")
			return false
		}
		if refreshed.DeviceID != c.principal.DeviceID || refreshed.SessionID != c.principal.SessionID {
			c.closeWith(CloseReauthFailed, "permit belongs to another session")
			return false
		}
		if c.server.Blocked(c.principal) {
			// A quota block is retryable cost protection, not a policy
			// violation. Closing with 4410 keeps the pairing and grants and
			// tells Core to back off and reconnect after the reset.
			c.closeWith(CloseQuotaExceeded, "quota_exhausted")
			return false
		}
		// Keep the refresh and the expiry decision mutually exclusive. The
		// in-flight marker defers the ticker close while verification runs.
		c.permitMu.Lock()
		c.permitExpiry.Store(refreshed.ExpiresAt.UnixMilli())
		c.permitMu.Unlock()
		c.invalidateAuth()
		if c.presenceDeferred.CompareAndSwap(true, false) {
			c.server.registry.publishPresence(c.principal, true)
		}
	case TypeDeliver:
		c.closeWith(int(websocket.StatusProtocolError), "deliver is server-to-client only")
		return false
	default:
		c.closeWith(int(websocket.StatusProtocolError), "unsupported frame")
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
	correlation := frame.Correlation
	if correlation == "" {
		correlation = frame.Channel
	}
	c.server.logger.Debug("ws ack",
		"device", pseudonym(c.principal.DeviceID), "host", pseudonym(c.principal.HostID),
		"message_id", frame.MessageID, "status", status, "correlation", correlation)
	if !c.enqueue(Frame{Type: TypeAck, MessageID: frame.MessageID, Correlation: correlation, ErrorCode: status}) {
		c.closeWith(CloseSlowConsumer, "outbound queue is full")
	}
}

func (c *Conn) sendAck(frame Frame) {
	if !c.enqueue(Frame{Type: TypeAck, MessageID: frame.MessageID, Correlation: frame.Correlation}) {
		c.closeWith(CloseSlowConsumer, "outbound queue is full")
	}
}

func (c *Conn) writeLoop() {
	expiry := time.NewTicker(time.Second)
	defer expiry.Stop()
	var presenceCache presenceAuthCache
	for {
		// Check shutdown and permit-expiry ticks before draining c.send so
		// sustained reliable/control traffic never starves expiry enforcement.
		select {
		case <-c.closed:
			return
		case <-expiry.C:
			now := time.Now()
			if c.closeIfPermitExpired(now, permitReauthGrace) {
				return
			}
			c.pruneExpiredPending(now)
			continue
		default:
		}
		// Strictly prioritize shutdown and reliable/control frames over queued
		// best-effort /live frames so a burst of /live deltas never delays
		// reliable deliveries or control ACKs.
		select {
		case <-c.closed:
			return
		case frame := <-c.send:
			if !c.writeQueued(frame, false, &presenceCache) {
				return
			}
			continue
		default:
		}
		select {
		case <-c.closed:
			return
		case frame := <-c.send:
			if !c.writeQueued(frame, false, &presenceCache) {
				return
			}
		case frame := <-c.liveSend:
			if !c.writeQueued(frame, true, &presenceCache) {
				return
			}
		case <-expiry.C:
			// A permit that passed its deadline without a successful REAUTH
			// ends the connection even when the peer sends nothing.
			now := time.Now()
			if c.closeIfPermitExpired(now, permitReauthGrace) {
				return
			}
			c.pruneExpiredPending(now)
		}
	}
}

func (c *Conn) writeQueued(frame Frame, bestEffort bool, presenceCache *presenceAuthCache) bool {
	if bestEffort {
		c.releaseLiveQueued(frame)
	} else {
		c.releaseQueued(frame)
	}
	if !c.deliverable(frame, presenceCache) {
		c.dropQueuedDelivery(frame)
		return true
	}
	return c.writeFrame(frame)
}

// presenceAuthCache caches direct presence authorization results inside one
// writeLoop goroutine for the current principal fence epoch, so a burst of
// queued presence frames after an unrelated revocation does not re-query
// SQLite once per frame.
type presenceAuthCache struct {
	epoch   uint64
	allowed map[string]bool
}

// deliverable re-checks a queued frame at final delivery. A delivery carries
// the recipient's fence epoch from when it was queued; while that epoch is
// unchanged no revocation has touched this principal and the frame may be
// written. If the fence moved, the channel must still be subscribed (an
// unaffected Host scope on a multi-Host Device, or the Host request lane) or,
// for a direct presence push that is not a subscription, the grant must still
// authorize it. Anything else was queued for a revoked scope and is dropped
// before it reaches the transport. A connection whose close began drops queued
// frames too; only bytes already handed to the socket may still arrive.
func (c *Conn) deliverable(frame Frame, cache *presenceAuthCache) bool {
	if c.isClosed() {
		return false
	}
	if frame.Type != TypeDeliver {
		return true
	}
	registry := c.server.registry
	if registry == nil {
		return false
	}
	currentEpoch := registry.fenceEpoch(c.principal)
	if frame.deliveryFence == currentEpoch {
		return true
	}
	if registry.subscribed(c, frame.Channel) {
		return true
	}
	if strings.HasPrefix(frame.Channel, devicePresencePrefix) {
		if cache != nil {
			if cache.epoch != currentEpoch {
				cache.epoch = currentEpoch
				clear(cache.allowed)
			}
			if ok, hit := cache.allowed[frame.Channel]; hit {
				return ok
			}
		}
		// A direct presence push is not a subscription, so re-run the current
		// durable grant check without touching the read loop's auth cache or
		// fence state.
		ok := c.server.authorize(c.context(), c.principal, frame.Channel, DirectionSubscribe) == nil
		if cache != nil {
			if cache.allowed == nil {
				cache.allowed = make(map[string]bool)
			}
			cache.allowed[frame.Channel] = ok
		}
		return ok
	}
	return false
}

// dropQueuedDelivery removes the pending accounting for one reliable delivery
// that was dropped before reaching the transport and wakes its publisher with
// a negative acknowledgement.
func (c *Conn) dropQueuedDelivery(frame Frame) {
	if frame.Flags&flagReliable == 0 || frame.MessageID == 0 {
		return
	}
	c.pendingMu.Lock()
	if pending, ok := c.pending[frame.MessageID]; ok {
		c.pendBytes.Add(-pending.bytes)
		delete(c.pending, frame.MessageID)
	}
	if waiter, ok := c.ackWaiters[frame.MessageID]; ok {
		waiter <- false
		delete(c.ackWaiters, frame.MessageID)
	}
	c.pendingMu.Unlock()
}

func (c *Conn) pingLoop() {
	ping := time.NewTicker(c.server.config.PingInterval)
	defer ping.Stop()
	for {
		select {
		case <-c.closed:
			return
		case <-ping.C:
			pingCtx, cancel := context.WithTimeout(c.ctx, c.server.config.IdleTimeout)
			err := c.socket.Ping(pingCtx)
			cancel()
			if err != nil {
				if c.isClosed() {
					return
				}
				if errors.Is(err, context.DeadlineExceeded) {
					c.closeWith(CloseIdleTimeout, "idle timeout")
				} else {
					c.fail()
				}
				return
			}
		}
	}
}

func (c *Conn) writeFrame(frame Frame) bool {
	raw, err := Encode(frame)
	if err != nil {
		c.closeWith(int(websocket.StatusMessageTooBig), "frame encode failed")
		return false
	}
	// The configured ws.max_frame bounds both directions. The hard 1 MiB encode
	// bound is not enough when a deployment negotiates a smaller frame.
	if max := c.server.config.MaxFrame; max > 0 && len(raw) > max {
		c.server.logger.Warn("ws outbound frame exceeds the configured bound",
			"kind", c.principal.Kind, "device", pseudonym(c.principal.DeviceID),
			"host", pseudonym(c.principal.HostID), "length", len(raw), "max", max)
		c.closeWith(int(websocket.StatusMessageTooBig), "outbound frame exceeds ws.max_frame")
		return false
	}
	writeCtx, cancel := context.WithTimeout(c.ctx, writeTimeout)
	err = c.socket.Write(writeCtx, websocket.MessageBinary, raw)
	cancel()
	if err != nil {
		c.fail()
		return false
	}
	c.bytesOut.Add(uint64(len(raw)))
	return true
}

// deliver enqueues one routed message. Reliable messages carry a fresh message
// id and stay pending until the peer acknowledges them. fence is the principal
// fence epoch captured while the recipient was selected; a delivery is only
// written while that epoch still matches or the channel is still authorized.
func (c *Conn) deliver(fence uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32) {
	c.deliverHinted(fence, channel, body, correlation, reliable, deadline, errorCode, ReplyHint{})
}

// deliverHinted is deliver with the optional retryable-reply hint.
func (c *Conn) deliverHinted(fence uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32, hint ReplyHint) {
	_, _ = c.deliverFrame(fence, channel, body, correlation, reliable, deadline, errorCode, hint, false)
}

// deliverWithAck delivers one reliable message and returns a channel reporting
// whether the peer acknowledged it. An expired waiter reports false so the
// caller fails fast instead of waiting out the full publish timeout.
func (c *Conn) deliverWithAck(fence uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32, wantAck bool) (<-chan bool, bool) {
	return c.deliverFrame(fence, channel, body, correlation, reliable, deadline, errorCode, ReplyHint{}, wantAck)
}

func (c *Conn) deliverFrame(fence uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32, hint ReplyHint, wantAck bool) (<-chan bool, bool) {
	frame := Frame{Type: TypeDeliver, Channel: channel, Body: body, Correlation: correlation, ErrorCode: errorCode, Reason: hint.Reason, RetryAfterMs: hint.RetryAfterMs}
	frame.deliveryFence = fence
	var ack chan bool
	if reliable {
		frame.MessageID = c.server.nextMessageID()
		frame.Flags = flagReliable
		if !deadline.IsZero() {
			frame.Deadline = deadline.UnixMilli()
		}
		c.pendingMu.Lock()
		c.pruneExpiredPendingLocked(time.Now().UnixMilli())
		if len(c.pending) >= maxPending || c.pendBytes.Load()+int64(len(body)) > maxPendingBytes {
			c.pendingMu.Unlock()
			c.closeWith(CloseSlowConsumer, "too many unacknowledged messages")
			return nil, false
		}
		c.pendBytes.Add(int64(len(body)))
		c.pending[frame.MessageID] = &pendingMessage{bytes: int64(len(body)), deadline: frame.Deadline}
		if wantAck {
			ack = make(chan bool, 1)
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

func isBestEffortDelivery(frame Frame) bool {
	return frame.Type == TypeDeliver && frame.Flags&flagReliable == 0
}

func (c *Conn) enqueue(frame Frame) bool {
	size := frameQueuedSize(frame)
	if isBestEffortDelivery(frame) {
		if c.liveSend == nil {
			return false
		}
		if c.liveQueued.Add(size) > bestEffortBytesLimit {
			c.liveQueued.Add(-size)
			return false
		}
		select {
		case c.liveSend <- frame:
			return true
		case <-c.closed:
			c.liveQueued.Add(-size)
			return false
		default:
			c.liveQueued.Add(-size)
			return false
		}
	}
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

func frameQueuedSize(frame Frame) int64 {
	return int64(len(frame.Channel) + len(frame.Correlation) + len(frame.Body) + frameHeaderSize)
}

// frameSize accounting is released by the writer once the frame is dequeued.
func (c *Conn) releaseQueued(frame Frame) {
	c.queued.Add(-frameQueuedSize(frame))
}

func (c *Conn) releaseLiveQueued(frame Frame) {
	c.liveQueued.Add(-frameQueuedSize(frame))
}

const frameHeaderSize = 2 + 2 + 8 + 8 + 8 + 4 + 2 + 2 + 4

func (c *Conn) acknowledge(messageID uint64) {
	c.pendingMu.Lock()
	if pending, ok := c.pending[messageID]; ok {
		c.pendBytes.Add(-pending.bytes)
		delete(c.pending, messageID)
	}
	if waiter, ok := c.ackWaiters[messageID]; ok {
		waiter <- true
		delete(c.ackWaiters, messageID)
	}
	c.pendingMu.Unlock()
}

func (c *Conn) pruneExpiredPending(now time.Time) {
	c.pendingMu.Lock()
	c.pruneExpiredPendingLocked(now.UnixMilli())
	c.pendingMu.Unlock()
}

func (c *Conn) pruneExpiredPendingLocked(nowUnixMs int64) {
	for id, pending := range c.pending {
		if pending.deadline > 0 && nowUnixMs >= pending.deadline {
			c.pendBytes.Add(-pending.bytes)
			delete(c.pending, id)
			if waiter, ok := c.ackWaiters[id]; ok {
				// Signal failure so the waiting publisher fails fast instead of
				// waiting out the full publish timeout.
				waiter <- false
				delete(c.ackWaiters, id)
			}
		}
	}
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
		go func() {
			closeDone := make(chan struct{})
			go func() {
				defer close(closeDone)
				_ = c.socket.Close(websocket.StatusCode(code), reason)
			}()
			timer := time.NewTimer(currentCloseTimeout())
			select {
			case <-closeDone:
				timer.Stop()
				c.cancel()
			case <-timer.C:
				c.cancel()
				_ = c.socket.CloseNow()
			}
		}()
	})
}

// fail tears down after a write error without waiting for a close handshake.
func (c *Conn) fail() {
	c.close.Do(func() {
		close(c.closed)
		_ = c.socket.CloseNow()
		c.cancel()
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
// Reference names the instance; ConnSeq starts at 1 for the first reading and
// advances on every later drain of that connection. Closed marks the final
// reading of a connection that has gone away.
type UsageSample struct {
	Kind      string
	HostID    string
	DeviceID  string
	Reference string
	Epoch     string
	InBytes   uint64
	OutBytes  uint64
	ConnSeq   uint64
	Closed    bool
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
		ConnSeq:   c.usageSeq.Add(1),
	}
}

func (c *Conn) ref() Ref {
	return Ref{
		Epoch: c.epoch, ID: c.id, ClientID: c.clientID(), Kind: c.principal.Kind,
		HostID: c.principal.HostID, DeviceID: c.principal.DeviceID, SessionID: c.principal.SessionID,
	}
}
