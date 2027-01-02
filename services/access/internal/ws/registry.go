package ws

import (
	"context"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

const devicePresencePrefix = "presence/device/"

// Host request publish bounds. A publish to a Host that is genuinely offline
// must fail immediately instead of making the client wait out its own timeout,
// while a short reconnect blip and the warm-up after an Access restart still
// tolerate the Host reconnecting.
const (
	// hostReconnectGraceWindow is how long one Host request publish waits for a
	// Host that this node observed online and that has just disconnected.
	hostReconnectGraceWindow = 2 * time.Second
	// registryStartupGrace covers the window after an Access start in which
	// every Host is still expected to reconnect, so an unknown Host is not yet
	// proof that it is offline.
	registryStartupGrace = 5 * time.Second
)

// Registry owns live connections, channel subscriptions and presence.
//
// It is the whole routing table: Access publishes into it in-process, so there
// is no channel tree and no external relay to keep in sync.
type Registry struct {
	mu           sync.RWMutex
	conns        map[*Conn]struct{}
	channels     map[string]map[*Conn]struct{}
	connChannels map[*Conn]map[string]struct{}
	hosts        map[string]int
	devices      map[string]int
	// startedAt is when this registry was created, i.e. when this Access
	// process started. Hosts are tolerated while they reconnect during
	// registryStartupGrace.
	startedAt time.Time
	// hostDisconnectedAt records, per Host, when its last admitted Host
	// connection was removed. A Host request publish uses it to tell a short
	// reconnect blip from a Host that is genuinely offline.
	hostDisconnectedAt map[string]time.Time
	// now is the clock of the offline fast-fail decision. It is time.Now in
	// production and a deterministic clock in tests.
	now func() time.Time
	// subChanged is closed and replaced whenever a channel gains a subscriber,
	// waking any publishHostRequestAcknowledged caller without busy-polling.
	subChanged chan struct{}
	// inbound receives client-origin messages directly in-process without any
	// wildcard subscription table.
	inbound func(ServerMessage)
	// presenceObserver receives every connectivity transition so the transport
	// stays the one liveness source for auth, limits and control heartbeats.
	presenceObserver func(Principal, Ref, bool)
	// presenceGrant gates a bound Host's direct presence push on a live Device
	// grant. A nil checker fails closed: no grant means no push.
	presenceGrant func(hostID, deviceID string) bool
	// fences advances whenever a durable grant scope is dropped. A subscription
	// that was authorized from a cached allow fails when the fence moved, so a
	// revocation cannot race a cached subscribe.
	fences map[string]uint64
	// connectionObserver receives every admitted connection and every close, so
	// per-connection state (the query lane's connection binding) is recorded
	// even when the principal already had another live connection.
	connectionObserver func(Principal, Ref, bool)
	// closedUsage keeps the final counters of connections that closed since
	// the last drain, so a short-lived connection is still accounted.
	closedUsage []UsageSample
	// seqMu guards seqs only; it is never held while a presence frame is
	// built or enqueued.
	seqMu sync.Mutex
	seqs  map[string]*presenceSeq
	// revocationEpoch advances whenever a revocation or enforcement action
	// runs. A handshake captures it before authentication and a connection is
	// only registered while the epoch is unchanged, so a revocation that
	// commits between authentication and registration cannot admit the
	// connection into a scope the revocation already fenced.
	revocationEpochCounter atomic.Uint64
}

// presenceSeq orders the presence transitions of one principal. Its mutex is
// held for one liveness re-read and the non-blocking enqueue that follows, so a
// stale frame can never be delivered after a newer one.
type presenceSeq struct {
	mu     sync.Mutex
	refs   int  // transitions holding or waiting for mu; guarded by Registry.seqMu
	online bool // last published state; guarded by mu
}

func newRegistry() *Registry {
	return &Registry{
		conns:              map[*Conn]struct{}{},
		channels:           map[string]map[*Conn]struct{}{},
		connChannels:       map[*Conn]map[string]struct{}{},
		hosts:              map[string]int{},
		devices:            map[string]int{},
		startedAt:          time.Now(),
		hostDisconnectedAt: map[string]time.Time{},
		fences:             map[string]uint64{},
		seqs:               map[string]*presenceSeq{},
		subChanged:         make(chan struct{}),
		now:                time.Now,
	}
}

func (r *Registry) addChannelLocked(conn *Conn, ch string) {
	if r.channels[ch] == nil {
		r.channels[ch] = map[*Conn]struct{}{}
	}
	r.channels[ch][conn] = struct{}{}
	if r.connChannels[conn] == nil {
		r.connChannels[conn] = map[string]struct{}{}
	}
	r.connChannels[conn][ch] = struct{}{}
}

// revocationEpoch returns the current revocation epoch. A handshake captures
// it before authentication and passes it to tryAdd.
func (r *Registry) revocationEpoch() uint64 {
	return r.revocationEpochCounter.Load()
}

// bumpRevocationEpoch records one revocation or enforcement action so that
// handshakes authorized before it cannot register after it.
func (r *Registry) bumpRevocationEpoch() {
	r.revocationEpochCounter.Add(1)
}

func (r *Registry) notifySubscribersLocked() {
	if r.subChanged != nil {
		close(r.subChanged)
	}
	r.subChanged = make(chan struct{})
}

// tryAdd registers one admitted connection when the revocation epoch captured
// by its handshake is still current. It reports whether the connection was
// admitted and whether it caused a presence transition: the principal's global
// online edge, or (for a Device bound to a Host) the first live connection for
// that (Host, Device) scope. The second bound-Host edge is needed even while
// the Device is already online through another Host.
func (r *Registry) tryAdd(conn *Conn) (admitted, transition bool) {
	r.mu.Lock()
	if conn.handshakeEpoch != r.revocationEpochCounter.Load() {
		r.mu.Unlock()
		return false, false
	}
	wasOnline := r.onlineLocked(conn.principal)
	bound := conn.principal.Kind == KindDevice && conn.principal.HostID != "" && conn.principal.DeviceID != ""
	hostWasOnline := bound && r.liveHostLocked(conn.principal.HostID, conn.principal.DeviceID)
	r.conns[conn] = struct{}{}
	conn.fence = r.fences[principalKey(conn.principal)]
	switch conn.principal.Kind {
	case KindHost:
		hostID := conn.principal.HostID
		// A live Host connection clears the recorded disconnect so a publish
		// does not treat the Host as offline during the reconnect grace window.
		if hostID != "" && r.hosts[hostID] == 0 {
			delete(r.hostDisconnectedAt, hostID)
		}
		r.hosts[hostID]++
		if hostID != "" {
			// A Host is bound to one fixed HostID at handshake time; auto-subscribe
			// its fixed inbound channels so it can receive traffic immediately
			// without an extra SUBSCRIBE/ACK round trip.
			for _, ch := range hostFixedChannels(hostID) {
				r.addChannelLocked(conn, ch)
			}
			r.notifySubscribersLocked()
		}
	case KindDevice:
		r.devices[conn.principal.DeviceID]++
		if conn.principal.HostID != "" && conn.principal.DeviceID != "" {
			// A Device bound to one Host via ?host_id=<id> at handshake time
			// auto-subscribes all of its fixed inbound channels immediately,
			// avoiding 7 SUBSCRIBE frames and an extra confirmation RTT.
			for _, ch := range deviceFixedChannels(conn.principal.HostID, conn.principal.DeviceID) {
				r.addChannelLocked(conn, ch)
			}
			r.notifySubscribersLocked()
		}
	}
	observer := r.presenceObserver
	connectionObserver := r.connectionObserver
	becameOnline := !wasOnline
	r.mu.Unlock()
	if connectionObserver != nil {
		connectionObserver(conn.principal, conn.ref(), true)
	}
	if observer != nil && becameOnline {
		observer(conn.principal, conn.ref(), true)
	}
	// A bound-Host edge has no global transition when the Device is already
	// online elsewhere, but the caller must still run publishPresence so the
	// Host that gained this connection learns the Device is present.
	return true, becameOnline || (bound && !hostWasOnline)
}

// add registers one admitted connection and reports whether it caused a
// presence transition. A connection whose handshake raced a revocation is not
// registered and reports false; conn.run uses tryAdd to distinguish the two.
func (r *Registry) add(conn *Conn) bool {
	admitted, transition := r.tryAdd(conn)
	return admitted && transition
}

func hostFixedChannels(hostID string) []string {
	return []string{
		"host/" + hostID + "/request",
		"host/" + hostID + "/svc/self-status/request",
		"presence/" + hostID,
	}
}

func deviceFixedChannels(hostID, deviceID string) []string {
	return []string{
		DeviceEventChannel(hostID, deviceID),
		DeviceNoticeChannel(hostID, deviceID),
		DeviceReplyChannel(hostID, deviceID),
		DeviceReceiptChannel(hostID, deviceID),
		DeviceStateChannel(hostID, deviceID),
		DeviceHeartbeatAckChannel(hostID, deviceID),
		"host/" + hostID + "/device/" + deviceID + "/live",
		// The bound Host's presence feed lets a Device tell "my WebSocket to
		// Access is up" (relay) from "the Hub itself is online" without a
		// separate SUBSCRIBE round trip. Access still delivers the current
		// state once at registration (sendHostPresenceSnapshot), so the
		// subscription alone is never mistaken for a liveness claim.
		HostPresenceChannel(hostID),
	}
}

// sendHostPresenceSnapshot delivers the current Host presence state to one
// just-registered bound Device connection. Access auto-subscribes the fixed
// device channels at the handshake, but a subscription carries no state by
// itself: without this snapshot the client would have to treat "subscribed"
// as "Host online" until the next transition, which is exactly the two-hop
// confusion this channel exists to remove.
//
// The snapshot is ordered through the Host's presence sequencer, the same one
// connect/disconnect transitions use, so a concurrent Host transition can
// never be overtaken by a stale snapshot. A duplicate state byte is harmless.
func (r *Registry) sendHostPresenceSnapshot(conn *Conn) {
	hostID := conn.principal.HostID
	if hostID == "" {
		return
	}
	principal := Principal{Kind: KindHost, HostID: hostID}
	seq, key := r.acquirePresenceSeq(presenceKey(principal))
	defer r.releasePresenceSeq(seq, key)

	r.mu.RLock()
	online := r.liveLocked(principal)
	fence := r.fences[principalKey(conn.principal)]
	r.mu.RUnlock()

	body := []byte{0}
	if online {
		body = []byte{1}
	}
	conn.deliver(
		fence,
		HostPresenceChannel(hostID),
		body,
		"",
		true,
		time.Now().Add(30*time.Second),
		0,
	)
}

// onlineLocked reports whether the principal already had a presence-effective
// live connection. A socket registered with an already-expired permit is kept
// only for the REAUTH grace window and does not count as online until a refresh
// extends its deadline.
func (r *Registry) onlineLocked(principal Principal) bool {
	return r.liveLocked(principal)
}

// liveConnsLocked returns the tracked connections whose socket is still open.
// A closed socket can linger in r.conns until its read loop finishes teardown,
// so liveness queries must filter here instead of trusting the count maps. The
// caller must hold r.mu.
func (r *Registry) liveConnsLocked() []*Conn {
	out := make([]*Conn, 0, len(r.conns))
	for conn := range r.conns {
		if !conn.isClosed() {
			out = append(out, conn)
		}
	}
	return out
}

// liveConnsOfKindLocked narrows liveConnsLocked to one principal kind.
func (r *Registry) liveConnsOfKindLocked(kind string) []*Conn {
	live := r.liveConnsLocked()
	out := live[:0]
	for _, conn := range live {
		if conn.principal.Kind == kind {
			out = append(out, conn)
		}
	}
	return out
}

func (r *Registry) remove(conn *Conn) bool {
	r.mu.Lock()
	delete(r.conns, conn)
	for channel := range r.connChannels[conn] {
		if subscribers := r.channels[channel]; subscribers != nil {
			delete(subscribers, conn)
			if len(subscribers) == 0 {
				delete(r.channels, channel)
			}
		}
	}
	delete(r.connChannels, conn)
	switch conn.principal.Kind {
	case KindHost:
		hostID := conn.principal.HostID
		if count := r.hosts[hostID]; count > 0 {
			count--
			if count == 0 {
				delete(r.hosts, hostID)
				// Record when the last admitted Host connection went away so a
				// Host request publish can tolerate a short reconnect blip and
				// fail immediately once the grace window has expired.
				if hostID != "" {
					r.hostDisconnectedAt[hostID] = nowFrom(r.now)
				}
			} else {
				r.hosts[hostID] = count
			}
		}
	case KindDevice:
		if r.devices[conn.principal.DeviceID] > 0 {
			r.devices[conn.principal.DeviceID]--
		}
		if r.devices[conn.principal.DeviceID] == 0 {
			delete(r.devices, conn.principal.DeviceID)
		}
	}
	if conn.usageOnce.CompareAndSwap(false, true) {
		const maxClosedUsageSamples = 8192
		if len(r.closedUsage) >= maxClosedUsageSamples {
			r.closedUsage = r.closedUsage[1:]
		}
		final := conn.usage()
		final.Closed = true
		r.closedUsage = append(r.closedUsage, final)
	}
	observer := r.presenceObserver
	connectionObserver := r.connectionObserver
	offline := !r.onlineLocked(conn.principal)
	// A bound Device loses its Host-scoped presence when its last connection
	// to that Host disappears, even while another Host keeps the Device
	// globally online. The caller then runs publishPresence to deliver the
	// offline edge to that Host without publishing a global transition.
	hostOffline := conn.principal.Kind == KindDevice &&
		conn.principal.HostID != "" && conn.principal.DeviceID != "" &&
		!r.liveHostLocked(conn.principal.HostID, conn.principal.DeviceID)
	ref := conn.ref()
	r.mu.Unlock()
	if connectionObserver != nil {
		connectionObserver(conn.principal, ref, false)
	}
	if observer != nil && offline {
		observer(conn.principal, ref, false)
	}
	return offline || hostOffline
}

// subscribe adds one connection to a channel. It reports false when the
// per-connection subscription bound would be exceeded, and reports fenced when
// a durable revocation advanced the principal's fence after the caller's
// authorization decision. The fence check runs under the registry lock that
// DropHostScope holds, so a cached allow cannot install a subscription across
// the revocation.
func (r *Registry) subscribe(conn *Conn, channel string) (ok bool, fenced bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if conn.fence != r.fences[principalKey(conn.principal)] {
		return false, true
	}
	if len(r.connChannels[conn]) >= maxSubscriptions {
		return false, false
	}
	r.addChannelLocked(conn, channel)
	r.notifySubscribersLocked()
	return true, false
}

// fenceEpoch snapshots the current fence for one principal. A durable
// authorization check captures it before the check and commits only when the
// fence did not move, so a revocation during the check cannot be hidden by a
// later cached allow.
func (r *Registry) fenceEpoch(principal Principal) uint64 {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.fences[principalKey(principal)]
}

// commitFence marks the connection as authorized at one fence epoch. It reports
// false when a revocation advanced the fence while the durable check ran.
func (r *Registry) commitFence(conn *Conn, expected uint64) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	key := principalKey(conn.principal)
	if r.fences[key] != expected {
		return false
	}
	conn.fence = expected
	return true
}

// setPresenceGrant installs the bound-Host presence grant gate.
func (r *Registry) setPresenceGrant(check func(hostID, deviceID string) bool) {
	r.mu.Lock()
	r.presenceGrant = check
	r.mu.Unlock()
}

func (r *Registry) unsubscribe(conn *Conn, channel string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if subscribers := r.channels[channel]; subscribers != nil {
		delete(subscribers, conn)
		if len(subscribers) == 0 {
			delete(r.channels, channel)
		}
	}
	if owned := r.connChannels[conn]; owned != nil {
		delete(owned, channel)
	}
}

// subscribed reports whether one live connection currently owns a channel
// subscription. Final delivery uses it after a fence move to distinguish a
// queued frame whose scope was dropped from one on an unaffected Host scope.
func (r *Registry) subscribed(conn *Conn, channel string) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	_, ok := r.connChannels[conn][channel]
	return ok
}

// publish fans one body out to the channel's client subscribers and to every
// matching Access-side subscription. Reliable messages are acknowledged and
// retried per connection.
func (r *Registry) publish(channel string, body []byte, correlation string, reliable bool, deadline time.Time) {
	r.publishWithCode(channel, body, correlation, reliable, deadline, 0)
}

func (r *Registry) publishWithCode(channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32) {
	r.publishFromWithCode(Publisher{}, 0, channel, body, correlation, reliable, deadline, errorCode)
}

// nowFrom resolves the optional injectable registry clock. A nil clock is the
// wall clock, which keeps struct-literal registries in tests working.
func nowFrom(clock func() time.Time) time.Time {
	if clock != nil {
		return clock()
	}
	return time.Now()
}

// hostRequestOfflineWait decides how long one Host request publish may keep
// waiting for a live Host subscriber after it observed that the channel has
// none. It reports failFast when the Host is genuinely offline on this node, so
// the caller returns without starting a timer, and bounded=false only for a
// channel that is not a canonical Host channel, where the caller keeps the
// legacy wait-until-context behavior. A Host whose only tracked connections are
// closed sockets that have not been removed yet is a reconnect blip, so it is
// tolerated for the reconnect window while its replacement connects. A Host
// that still has an open connection which is not a receiver on this lane (for
// example it unsubscribed from its own request channel) cannot recover by
// reconnecting, so it keeps the immediate offline decision.
func (r *Registry) hostRequestOfflineWait(channel string) (wait time.Duration, bounded, failFast bool) {
	parsed, err := ParseChannel(channel)
	if err != nil || parsed.Kind != ChannelHost || parsed.HostID == "" {
		return 0, false, false
	}
	r.mu.RLock()
	clock := r.now
	startedAt := r.startedAt
	tracked, live := r.hostConnectionLivenessLocked(parsed.HostID)
	disconnectedAt, wasConnected := r.hostDisconnectedAt[parsed.HostID]
	r.mu.RUnlock()
	now := nowFrom(clock)
	if now.Sub(startedAt) < registryStartupGrace {
		// Access just started: every Host is still expected to reconnect, so an
		// unknown Host is not proof that it is offline.
		return hostReconnectGraceWindow, true, false
	}
	if live {
		// An open connection of this Host exists but is not a receiver on this
		// lane. No reconnect is pending, so waiting cannot deliver the request:
		// fail fast instead of stalling the caller for the reconnect window.
		return 0, true, true
	}
	if tracked {
		// Only closed sockets remain tracked: their removal has not run yet. That
		// is a reconnect blip, not proof that the Host is absent, so wait for its
		// replacement inside the same window instead of failing the publish for a
		// Host that is about to reconnect.
		return hostReconnectGraceWindow, true, false
	}
	if !wasConnected {
		// No connection of this Host was removed since startup, so it is not on
		// this node: fail without starting any timer.
		return 0, true, true
	}
	elapsed := now.Sub(disconnectedAt)
	if elapsed < 0 {
		// A clock correction must not extend the bound past the grace window.
		elapsed = 0
	}
	if elapsed >= hostReconnectGraceWindow {
		return 0, true, true
	}
	return hostReconnectGraceWindow - elapsed, true, false
}

// HostPresence reports whether one Host currently has a live connection and
// whether an offline observation is authoritative. During registryStartupGrace,
// while a closed socket is still tearing down, or inside
// hostReconnectGraceWindow after a Host's last connection closed, absence is
// uncertain and returns (false, false) so callers treat the Host as
// transiently unavailable instead of permanently offline.
func (r *Registry) HostPresence(hostID string) (online, known bool) {
	r.mu.RLock()
	if r.liveLocked(Principal{Kind: KindHost, HostID: hostID}) {
		r.mu.RUnlock()
		return true, true
	}
	clock := r.now
	startedAt := r.startedAt
	tracked, live := r.hostConnectionLivenessLocked(hostID)
	disconnectedAt, wasConnected := r.hostDisconnectedAt[hostID]
	r.mu.RUnlock()
	now := nowFrom(clock)
	if now.Sub(startedAt) < registryStartupGrace {
		return false, false
	}
	if tracked && !live {
		return false, false
	}
	if wasConnected {
		elapsed := now.Sub(disconnectedAt)
		if elapsed < 0 {
			elapsed = 0
		}
		if elapsed < hostReconnectGraceWindow {
			return false, false
		}
	}
	return false, true
}

// hostConnectionLivenessLocked reports whether this Host has any tracked
// connection and whether at least one of those sockets is still open. A closed
// socket may linger in the routing table until its read loop finishes teardown,
// so a tracked count alone does not prove that a receiver exists. The caller
// must hold r.mu.
func (r *Registry) hostConnectionLivenessLocked(hostID string) (tracked, live bool) {
	for conn := range r.conns {
		if conn.principal.Kind != KindHost || conn.principal.HostID != hostID {
			continue
		}
		tracked = true
		if !conn.isClosed() {
			return true, true
		}
	}
	return tracked, false
}

// publishHostRequestAcknowledged publishes one reliable message on a Host
// request channel and reports whether the newest live Host connection
// acknowledged it before ctx ended. A reliable publish with no live receiver is
// lost; when no live subscriber exists and the Host is known to be offline, the
// caller fails immediately instead of waiting out the client's publish timeout.
// A Host that disconnected after this node saw it online is still tolerated for
// hostReconnectGraceWindow, and an unknown Host is tolerated for the same
// window while Access is inside registryStartupGrace because Hosts are still
// reconnecting after a restart. A closed socket that has not yet been removed
// from the routing table is not a receiver: treating it as one made a
// reconnecting Host fail fast instead of waiting for its replacement. A Host
// may briefly hold two sockets during a reconnect, both auto-subscribed to
// host/<id>/request; delivery targets the single newest-generation live
// connection and returns on its first ACK. Non-Host fan-out must use the
// ordinary publish helpers.
func (r *Registry) publishHostRequestAcknowledged(ctx context.Context, channel string, body []byte, correlation string, deadline time.Time, errorCode uint32) bool {
	// reconnectDeadline bounds the whole call after the publish first observes
	// that no live Host subscriber exists. It is resolved once so repeated
	// wakeups cannot extend the offline wait.
	var (
		reconnectDeadline time.Time
		reconnectDecided  bool
		reconnectBounded  bool
	)
	for {
		var subscribers []*Conn
		var subscriberFences map[*Conn]uint64
		var waitCh chan struct{}
		for {
			r.mu.RLock()
			subscribers = subscribers[:0]
			subscriberFences = make(map[*Conn]uint64, len(r.channels[channel]))
			for conn := range r.channels[channel] {
				if conn.isClosed() {
					continue
				}
				subscribers = append(subscribers, conn)
				subscriberFences[conn] = r.fences[principalKey(conn.principal)]
			}
			waitCh = r.subChanged
			r.mu.RUnlock()
			if len(subscribers) > 0 {
				break
			}
			if !reconnectDecided {
				wait, bounded, failFast := r.hostRequestOfflineWait(channel)
				if failFast {
					// The Host is genuinely offline: return without a timer.
					return false
				}
				reconnectDecided, reconnectBounded = true, bounded
				if bounded {
					reconnectDeadline = time.Now().Add(wait)
				}
			}
			var timer *time.Timer
			var timerC <-chan time.Time
			if reconnectBounded {
				remaining := time.Until(reconnectDeadline)
				if remaining <= 0 {
					return false
				}
				timer = time.NewTimer(remaining)
				timerC = timer.C
			}
			// Wait for a live subscriber to connect/subscribe instead of
			// busy-polling, and never mistake a closed tracked socket for one.
			select {
			case <-ctx.Done():
				if timer != nil {
					timer.Stop()
				}
				return false
			case <-waitCh:
				if timer != nil {
					timer.Stop()
				}
			case <-timerC:
				return false
			}
		}
		subscribers = newestHostSubset(subscribers)
		if len(subscribers) == 0 {
			// Only non-Host subscribers are present; this lane targets Hosts
			// only, so wait for a live Host connection instead of delivering
			// to the wrong principal.
			select {
			case <-ctx.Done():
				return false
			case <-waitCh:
			}
			continue
		}
		waits := make([]publishAckWait, 0, len(subscribers))
		for _, conn := range subscribers {
			ack, ok := conn.deliverWithAck(subscriberFences[conn], channel, body, correlation, true, deadline, errorCode, true)
			if !ok || ack == nil {
				continue
			}
			waits = append(waits, publishAckWait{ack: ack, closed: conn.closed})
		}
		if len(waits) == 0 {
			// Every candidate closed before a frame could be enqueued. Nothing
			// was sent, so wait for a live replacement (or the context
			// deadline) and evaluate the routing table again.
			select {
			case <-ctx.Done():
				return false
			case <-waitCh:
			}
			continue
		}
		acknowledged, retry := waitPublishAck(ctx, waits)
		if retry {
			continue
		}
		return acknowledged
	}
}

// publishAckWait is one delivered reliable frame's outcome channels.
type publishAckWait struct {
	ack    <-chan bool
	closed <-chan struct{}
}

// waitPublishAck waits for the first target outcome. An ACK already buffered
// before the socket closed wins: the peer may write ACK and close immediately,
// leaving both channels ready and making a plain select nondeterministic. A
// close with no observed ACK asks the caller to retry against the routing
// table (a replacement Host may connect), while a false ACK or context end is
// final.
func waitPublishAck(ctx context.Context, waits []publishAckWait) (acknowledged, retry bool) {
	for _, wait := range waits {
		select {
		case ack := <-wait.ack:
			return ack, false
		case <-wait.closed:
			select {
			case ack := <-wait.ack:
				return ack, false
			default:
			}
			return false, true
		case <-ctx.Done():
			return false, false
		}
	}
	return false, false
}

// newestHostSubset keeps only the highest-generation live Host connection.
// Non-Host principals are never targets for the Host request lane; the caller
// waits for a live Host instead of fanning out to them.
func newestHostSubset(subscribers []*Conn) []*Conn {
	var newest *Conn
	for _, conn := range subscribers {
		if conn.principal.Kind != KindHost || conn.isClosed() {
			continue
		}
		if newest == nil || conn.id > newest.id {
			newest = conn
		}
	}
	if newest == nil {
		return nil
	}
	return []*Conn{newest}
}

// publishFrom is publish with the authenticated publisher of an inbound
// client message. Server-origin publications pass a zero Publisher.
func (r *Registry) publishFrom(publisher Publisher, connectionID uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time) {
	r.publishFromWithCode(publisher, connectionID, channel, body, correlation, reliable, deadline, 0)
}

func (r *Registry) publishFromWithCode(publisher Publisher, connectionID uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32) {
	r.publishFromWithHint(publisher, connectionID, channel, body, correlation, reliable, deadline, errorCode, ReplyHint{})
}

func (r *Registry) publishFromWithHint(publisher Publisher, connectionID uint64, channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32, hint ReplyHint) {
	type subscriber struct {
		conn  *Conn
		fence uint64
	}
	r.mu.RLock()
	subscribers := make([]subscriber, 0, len(r.channels[channel]))
	for conn := range r.channels[channel] {
		subscribers = append(subscribers, subscriber{conn: conn, fence: r.fences[principalKey(conn.principal)]})
	}
	inbound := r.inbound
	r.mu.RUnlock()
	for _, subscriber := range subscribers {
		if !subscriber.conn.isClosed() {
			subscriber.conn.deliverHinted(subscriber.fence, channel, body, correlation, reliable, deadline, errorCode, hint)
		}
	}
	if inbound != nil && publisher.Kind != "" {
		inbound(ServerMessage{
			Channel: channel, Body: body, Correlation: correlation, ConnectionID: connectionID,
			Deadline: deadline, Publisher: publisher, ErrorCode: errorCode,
		})
	}
}

func (r *Registry) setInboundHandler(handler func(ServerMessage)) {
	r.mu.Lock()
	r.inbound = handler
	r.mu.Unlock()
}

// presenceKey identifies the principal whose connections drive one presence
// state. It matches onlineLocked: a Host by HostID, a Device by DeviceID.
func presenceKey(principal Principal) string {
	switch principal.Kind {
	case KindHost:
		return string(KindHost) + "\x00" + principal.HostID
	case KindDevice:
		return string(KindDevice) + "\x00" + principal.DeviceID
	}
	return string(principal.Kind)
}

// liveLocked reports whether the principal has a presence-effective connection
// whose socket is still open. A presence-deferred socket is registered for
// REAUTH grace but intentionally excluded until a refresh makes it effective.
// The caller must hold r.mu.
func (r *Registry) liveLocked(principal Principal) bool {
	for _, conn := range r.liveConnsOfKindLocked(principal.Kind) {
		if conn.presenceDeferred.Load() {
			continue
		}
		switch principal.Kind {
		case KindHost:
			if conn.principal.HostID == principal.HostID {
				return true
			}
		case KindDevice:
			if conn.principal.DeviceID == principal.DeviceID {
				return true
			}
		}
	}
	return false
}

// liveHostLocked reports whether one Device currently has a presence-effective
// live connection bound to one Host. Presence-deferred sockets are excluded.
// The caller must hold r.mu.
func (r *Registry) liveHostLocked(hostID, deviceID string) bool {
	if hostID == "" || deviceID == "" {
		return false
	}
	for _, conn := range r.liveConnsOfKindLocked(KindDevice) {
		if conn.presenceDeferred.Load() {
			continue
		}
		if conn.principal.HostID == hostID && conn.principal.DeviceID == deviceID {
			return true
		}
	}
	return false
}

// hostPresenceKey identifies one bound (Host, Device) presence scope. It is
// distinct from presenceKey, which identifies the Device's global presence
// feed: a multi-Host Device can be offline for one Host while still online for
// another.
func hostPresenceKey(hostID, deviceID string) string {
	return "device-host\x00" + hostID + "\x00" + deviceID
}

// acquirePresenceSeq returns the locked sequencer of one presence key.
func (r *Registry) acquirePresenceSeq(key string) (*presenceSeq, string) {
	r.seqMu.Lock()
	seq := r.seqs[key]
	if seq == nil {
		seq = &presenceSeq{}
		r.seqs[key] = seq
	}
	seq.refs++
	r.seqMu.Unlock()
	seq.mu.Lock()
	return seq, key
}

func (r *Registry) releasePresenceSeq(seq *presenceSeq, key string) {
	online := seq.online
	seq.mu.Unlock()
	r.seqMu.Lock()
	seq.refs--
	if seq.refs == 0 && !online {
		delete(r.seqs, key)
	}
	r.seqMu.Unlock()
}

// publishPresence emits one connectivity transition of a principal. The body is
// a single byte so the presence channel stays content-free.
//
// The global presence feed of a principal follows the first-connection-online /
// last-disconnect-offline rule. In addition, when a Device was bound to a Host
// via ?host_id=<id> at handshake time, every such Host observes a per-(Host,
// Device) transition: online when the Device's first connection to that Host
// appears and offline when its last connection to that Host disappears, even
// while another Host keeps the Device globally online. That transition is
// delivered directly to the bound Host's live connections without requiring the
// Host to send per-device SUBSCRIBE frames.
//
// Ordering: each transition re-reads the live-connection state and enqueues its
// frames under its own sequencer, so a reconnect between a removal and its
// delivery cannot produce an online frame followed by a stale offline one. A
// principal is offline only when no live connection remains; removing one of
// several publishes nothing. The registry lock is never held while publishing.
func (r *Registry) publishPresence(principal Principal, online bool) {
	// The grant check reads the durable store, so it runs before the sequencers
	// are taken. A transition that turns out to publish nothing wastes one check.
	bound := principal.Kind == KindDevice && principal.HostID != "" && principal.DeviceID != ""
	var grantOK bool
	if bound {
		r.mu.RLock()
		grantCheck := r.presenceGrant
		r.mu.RUnlock()
		grantOK = grantCheck != nil && grantCheck(principal.HostID, principal.DeviceID)
	}

	_, delivered := r.publishPrincipalPresence(principal, online)
	if bound && grantOK {
		r.publishBoundDevicePresence(principal, online, delivered)
	}
}

// publishPrincipalPresence emits the global first-online/last-offline edge of
// one principal. It reports the transition result and returns the connections
// that actually received it on the presence channel, so the bound-Host fan-out
// can avoid duplicate frames without guessing from a later subscriber snapshot.
// The body is a single byte so the presence channel stays content-free.
func (r *Registry) publishPrincipalPresence(principal Principal, online bool) (bool, map[*Conn]bool) {
	seq, key := r.acquirePresenceSeq(presenceKey(principal))
	defer r.releasePresenceSeq(seq, key)

	r.mu.RLock()
	live := r.liveLocked(principal)
	r.mu.RUnlock()
	if live != online || seq.online == online {
		// Either the state moved since the caller decided (the newer transition
		// publishes it), or this state is already published.
		return false, nil
	}
	seq.online = online

	body := []byte{0}
	if online {
		body = []byte{1}
	}
	deadline := time.Now().Add(30 * time.Second)
	// Presence is best effort: a reliable frame is dropped, not retried, when a
	// slow peer's queue is full. A reconnecting subscriber learns the current
	// state from its next handshake rather than from a snapshot replay.
	var delivered map[*Conn]bool
	for _, channel := range presenceChannels(principal) {
		delivered = r.publishPresenceChannel(channel, body, deadline)
	}
	return true, delivered
}

// publishPresenceChannel delivers one presence body to the channel's current
// subscribers and reports the connections that were enqueued. The subscriber
// set and the delivery decision are taken together, so a push planned around
// this snapshot cannot duplicate a frame delivered here or miss a subscriber
// that arrives after it.
func (r *Registry) publishPresenceChannel(channel string, body []byte, deadline time.Time) map[*Conn]bool {
	type subscriber struct {
		conn  *Conn
		fence uint64
	}
	r.mu.RLock()
	subscribers := make([]subscriber, 0, len(r.channels[channel]))
	for conn := range r.channels[channel] {
		subscribers = append(subscribers, subscriber{conn: conn, fence: r.fences[principalKey(conn.principal)]})
	}
	r.mu.RUnlock()
	delivered := make(map[*Conn]bool, len(subscribers))
	for _, subscriber := range subscribers {
		if subscriber.conn.isClosed() {
			continue
		}
		subscriber.conn.deliver(subscriber.fence, channel, body, "", true, deadline, 0)
		delivered[subscriber.conn] = true
	}
	return delivered
}

// publishBoundDevicePresence emits the per-(Host, Device) edge for a Device
// connection bound to one Host. It is independent of the global Device state so
// a partial disconnect is delivered to the Host whose connection ended while
// another Host keeps the Device online.
//
// A bound Host that explicitly subscribed to presence/device/{id} already
// received the frame when the global feed published the same transition (it is
// in delivered). When the global feed published nothing, or the Host subscribed
// after that publish, the subscription would otherwise hide the per-Host edge,
// so that Host connection receives it directly.
func (r *Registry) publishBoundDevicePresence(principal Principal, online bool, delivered map[*Conn]bool) {
	seq, key := r.acquirePresenceSeq(hostPresenceKey(principal.HostID, principal.DeviceID))
	defer r.releasePresenceSeq(seq, key)

	r.mu.RLock()
	live := r.liveHostLocked(principal.HostID, principal.DeviceID)
	r.mu.RUnlock()
	if live != online || seq.online == online {
		return
	}
	seq.online = online

	body := []byte{0}
	if online {
		body = []byte{1}
	}
	deadline := time.Now().Add(30 * time.Second)
	channel := DevicePresenceChannel(principal.DeviceID)
	r.mu.RLock()
	var targets []*Conn
	fences := make(map[*Conn]uint64)
	for conn := range r.conns {
		if conn.principal.Kind != KindHost || conn.principal.HostID != principal.HostID {
			continue
		}
		if delivered[conn] {
			continue
		}
		targets = append(targets, conn)
		fences[conn] = r.fences[principalKey(conn.principal)]
	}
	r.mu.RUnlock()
	for _, conn := range targets {
		conn.deliver(fences[conn], channel, body, "", true, deadline, 0)
	}
}

// Counts returns the admitted host and device connection counts for readiness
// and tests. It is accounting, not a liveness check: a socket that already
// closed still counts until its registry entry is removed.
func (r *Registry) Counts() (hosts, devices int) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	for _, count := range r.hosts {
		hosts += count
	}
	for _, count := range r.devices {
		devices += count
	}
	return hosts, devices
}

// PrincipalConnections reports the admitted connection count for one principal.
// Like Counts it includes a closed socket until removal and must not be used as
// a liveness check; the lookup queries apply liveConnsOfKindLocked instead.
func (r *Registry) PrincipalConnections(principal Principal) int {
	r.mu.RLock()
	defer r.mu.RUnlock()
	switch principal.Kind {
	case KindHost:
		return r.hosts[principal.HostID]
	case KindDevice:
		return r.devices[principal.DeviceID]
	}
	return 0
}

// DropHostScope removes every subscription to one Host's channels for the
// matching principals, including a Host's per-Device presence subscription for
// a revoked Device grant. A revoked grant must stop deliveries immediately even
// though the socket stays open for other Hosts.
func (r *Registry) DropHostScope(match func(Principal) bool, hostID string) int {
	r.bumpRevocationEpoch()
	r.mu.Lock()
	defer r.mu.Unlock()
	// A connection that only warmed the publish-authorization cache is not a
	// subscriber, but its cached allow must still die with the durable fence.
	// The Host that owns the dropped scope also loses its cached decisions:
	// otherwise a Host could publish on a revoked Device's data lane from its
	// five-second cache, and every connection bound to that Host could reuse a
	// cached decision about the dropped scope.
	for conn := range r.conns {
		scoped := hostID != "" && conn.principal.HostID == hostID
		if !match(conn.principal) && !scoped {
			continue
		}
		if match(conn.principal) || (scoped && conn.principal.Kind == KindHost) {
			// Advancing the principal fence invalidates any in-flight cached
			// allow; subscribe compares the fence under this same lock. The Host
			// that owns the dropped scope must be fenced too, because its
			// durable grant check can outlive the cache invalidation.
			r.fences[principalKey(conn.principal)]++
		}
		conn.invalidateAuth()
	}
	dropped := 0
	for channel, subscribers := range r.channels {
		scopeHost, _ := channelGrantScope(channel)
		hostScope := hostID != "" && scopeHost == hostID
		// Presence subscriptions are keyed by Device, not by Host, so the Host
		// scope prefix does not see them. Synthesize the Device principal from
		// the channel name and ask the same revocation predicate.
		presenceDevice := strings.TrimPrefix(channel, devicePresencePrefix)
		presenceScope := presenceDevice != "" && presenceDevice != channel
		if !hostScope && !presenceScope {
			continue
		}
		for conn := range subscribers {
			drop := hostScope && match(conn.principal)
			if !drop && presenceScope && conn.principal.Kind == KindHost && conn.principal.HostID == hostID {
				drop = match(Principal{Kind: KindDevice, DeviceID: presenceDevice})
			}
			if !drop {
				continue
			}
			delete(subscribers, conn)
			if owned := r.connChannels[conn]; owned != nil {
				delete(owned, channel)
			}
			conn.invalidateAuth()
			dropped++
		}
		if len(subscribers) == 0 {
			delete(r.channels, channel)
		}
	}
	return dropped
}

// DropDeviceScope removes every subscription gated by one Device after a
// device-wide revocation: a Host's subscription to that Device's presence lane,
// any Device subscriptions matched by the revocation predicate, and the cached
// publish authorization of both. Host connections stay open for other Devices,
// but their fence advances so queued frames for the revoked Device cannot pass
// the delivery fallback. Quota/session kicks must not call this; only a durable
// device-wide revocation does.
func (r *Registry) DropDeviceScope(match func(Principal) bool, deviceID string) int {
	if deviceID == "" {
		return 0
	}
	r.bumpRevocationEpoch()
	r.mu.Lock()
	defer r.mu.Unlock()
	fenced := make(map[*Conn]bool)
	for conn := range r.conns {
		if !match(conn.principal) {
			continue
		}
		r.fences[principalKey(conn.principal)]++
		conn.invalidateAuth()
		fenced[conn] = true
	}
	dropped := 0
	for channel, subscribers := range r.channels {
		_, scopeDevice := channelGrantScope(channel)
		if scopeDevice == "" || scopeDevice != deviceID {
			continue
		}
		for conn := range subscribers {
			drop := conn.principal.Kind == KindHost || match(conn.principal)
			if !drop {
				continue
			}
			delete(subscribers, conn)
			if owned := r.connChannels[conn]; owned != nil {
				delete(owned, channel)
			}
			conn.invalidateAuth()
			if !fenced[conn] {
				r.fences[principalKey(conn.principal)]++
				fenced[conn] = true
			}
			dropped++
		}
		if len(subscribers) == 0 {
			delete(r.channels, channel)
		}
	}
	return dropped
}

// ServingCounts returns the unique admitted host and device principal counts.
// Like Counts it includes principals whose only socket already closed until the
// registry entry is removed, so it is accounting rather than a liveness check.
func (r *Registry) ServingCounts() (hosts, devices int) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return len(r.hosts), len(r.devices)
}

// ConnectedDeviceIDs returns the set of device IDs with at least one live
// connection.
func (r *Registry) ConnectedDeviceIDs() map[string]bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	live := r.liveConnsOfKindLocked(KindDevice)
	out := make(map[string]bool, len(live))
	for _, conn := range live {
		if conn.presenceDeferred.Load() {
			continue
		}
		if conn.principal.DeviceID != "" {
			out[conn.principal.DeviceID] = true
		}
	}
	return out
}

// HostConnection returns the live connection ref for a Host. When a duplicate
// exists during a reconnect overlap, the highest connection generation wins so
// readiness and budget advertisements cannot regress.
func (r *Registry) HostConnection(hostID string) (Ref, bool) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	var newest *Conn
	for _, conn := range r.liveConnsOfKindLocked(KindHost) {
		if conn.principal.HostID != hostID {
			continue
		}
		if newest == nil || conn.id > newest.id {
			newest = conn
		}
	}
	if newest == nil {
		return Ref{}, false
	}
	return newest.ref(), true
}

// HostConnections returns every live connection of one Host ordered oldest to
// newest, so the final entry is the current highest-generation target. A
// revocation freezes this full set: a reconnect overlap can leave several
// admitted sockets for one enrollment, and every one of them belongs to the
// removed Host.
//
// Bumping the revocation epoch before snapshotting fences any in-flight Host
// handshake that authenticated before the removal committed, so it cannot
// sneak into tryAdd between freezeHostConnection and DropHostScope.
func (r *Registry) HostConnections(hostID string) []store.ScopeConnection {
	r.bumpRevocationEpoch()
	r.mu.RLock()
	defer r.mu.RUnlock()
	live := r.liveConnsOfKindLocked(KindHost)
	conns := make([]*Conn, 0, len(live))
	for _, conn := range live {
		if conn.principal.HostID == hostID {
			conns = append(conns, conn)
		}
	}
	sort.Slice(conns, func(i, j int) bool { return conns[i].id < conns[j].id })
	out := make([]store.ScopeConnection, 0, len(conns))
	for _, conn := range conns {
		ref := conn.ref()
		out = append(out, store.ScopeConnection{
			Ref:      store.ConnectionRef{Epoch: ref.Epoch, ID: ref.ID},
			ClientID: "host:" + hostID,
		})
	}
	return out
}

// HostScopeConnection returns the newest admitted Host connection identity so
// compatibility callers can target that exact instance.
func (r *Registry) HostScopeConnection(hostID string) (store.ScopeConnection, bool) {
	ref, ok := r.HostConnection(hostID)
	if !ok {
		return store.ScopeConnection{}, false
	}
	return store.ScopeConnection{
		Ref:      store.ConnectionRef{Epoch: ref.Epoch, ID: ref.ID},
		ClientID: "host:" + hostID,
	}, true
}

// DeviceConnections returns all live connections for a Device.
func (r *Registry) DeviceConnections(deviceID string) []store.ScopeConnection {
	r.mu.RLock()
	defer r.mu.RUnlock()
	live := r.liveConnsOfKindLocked(KindDevice)
	out := make([]store.ScopeConnection, 0, len(live))
	for _, conn := range live {
		if conn.principal.DeviceID == deviceID {
			ref := conn.ref()
			out = append(out, store.ScopeConnection{
				Ref:      store.ConnectionRef{Epoch: ref.Epoch, ID: ref.ID},
				ClientID: "device:" + deviceID,
			})
		}
	}
	return out
}

// DeviceConnectionSession returns the authenticated session id bound to one
// exact live Device connection reference.
func (r *Registry) DeviceConnectionSession(deviceID string, ref store.ConnectionRef) (string, bool) {
	if deviceID == "" || ref.Epoch == "" || ref.ID == 0 {
		return "", false
	}
	r.mu.RLock()
	defer r.mu.RUnlock()
	for _, conn := range r.liveConnsOfKindLocked(KindDevice) {
		if conn.principal.DeviceID == deviceID &&
			conn.epoch == ref.Epoch &&
			conn.id == ref.ID {
			return conn.principal.SessionID, true
		}
	}
	return "", false
}

// HostOnline reports whether at least one connection of that Host is live.
func (r *Registry) HostOnline(hostID string) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	for _, conn := range r.liveConnsOfKindLocked(KindHost) {
		if conn.principal.HostID == hostID {
			return true
		}
	}
	return false
}

// Kick closes every connection of one session, device or Host with the given
// application close code. It runs only after the durable fence committed.
func (r *Registry) Kick(code int, reason string, match func(Principal) bool) int {
	r.bumpRevocationEpoch()
	r.mu.RLock()
	targets := make([]*Conn, 0)
	for conn := range r.conns {
		if match(conn.principal) {
			targets = append(targets, conn)
		}
	}
	r.mu.RUnlock()
	for _, conn := range targets {
		conn.closeWith(code, reason)
	}
	return len(targets)
}

// KickSession closes every connection bound to one App session.
func (r *Registry) KickSession(sessionID string) int {
	return r.Kick(CloseRevoked, "session revoked", func(p Principal) bool {
		return p.SessionID != "" && p.SessionID == sessionID
	})
}

// KickDevice closes every connection of one Device.
func (r *Registry) KickDevice(deviceID string) int {
	return r.Kick(CloseRevoked, "device revoked", func(p Principal) bool {
		return p.DeviceID != "" && p.DeviceID == deviceID
	})
}

// KickQuotaSession closes every connection bound to one App session because a
// workspace quota block ended its execution. The retryable quota close keeps
// the pairing and grants; it is deliberately distinct from revocation.
func (r *Registry) KickQuotaSession(sessionID string) int {
	return r.Kick(CloseQuotaExceeded, "quota_exhausted", func(p Principal) bool {
		return p.SessionID != "" && p.SessionID == sessionID
	})
}

// KickQuotaDevice closes every connection of one Device because a workspace
// quota block ended its execution. The retryable quota close keeps the pairing
// and grants; it is deliberately distinct from revocation.
func (r *Registry) KickQuotaDevice(deviceID string) int {
	return r.Kick(CloseQuotaExceeded, "quota_exhausted", func(p Principal) bool {
		return p.DeviceID != "" && p.DeviceID == deviceID
	})
}

// KickHost closes every Host connection of one Host without closing Device
// connections that carry the same HostID from a 0-RTT dial. Device Host scopes
// are enforced separately via DropHostScope.
func (r *Registry) KickHost(hostID string) int {
	return r.Kick(CloseRevoked, "host revoked", func(p Principal) bool {
		return p.Kind == KindHost && p.HostID != "" && p.HostID == hostID
	})
}

// drainUsage returns the final sample of every connection closed since the
// previous drain. The buffer is bounded by the number of closes in one tick.
func (r *Registry) drainClosedUsage() []UsageSample {
	if r == nil {
		return nil
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if len(r.closedUsage) == 0 {
		return nil
	}
	out := make([]UsageSample, len(r.closedUsage))
	copy(out, r.closedUsage)
	r.closedUsage = r.closedUsage[:0]
	return out
}

// liveUsage snapshots every open connection's cumulative counters.
func (r *Registry) liveUsage() []UsageSample {
	if r == nil {
		return nil
	}
	// Snapshot the counters under the read lock so a concurrent close either
	// records its final sequence after this reading or removes the connection
	// before it is snapshotted; the meter therefore never sees the final
	// Closed reading followed by an older live one.
	r.mu.RLock()
	out := make([]UsageSample, 0, len(r.conns))
	for conn := range r.conns {
		out = append(out, conn.usage())
	}
	r.mu.RUnlock()
	return out
}

// refs returns the live connection instances matching one principal predicate.
func (r *Registry) refs(match func(Principal) bool) []Ref {
	if r == nil {
		return nil
	}
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := make([]Ref, 0)
	for conn := range r.conns {
		if match(conn.principal) {
			out = append(out, conn.ref())
		}
	}
	return out
}

// kickRefs closes every matching connection and reports the instances that
// were live when enforcement started.
func (r *Registry) kickRefs(code int, reason string, match func(Principal) bool) []Ref {
	r.bumpRevocationEpoch()
	r.mu.RLock()
	targets := make([]*Conn, 0)
	for conn := range r.conns {
		if match(conn.principal) {
			targets = append(targets, conn)
		}
	}
	r.mu.RUnlock()
	out := make([]Ref, 0, len(targets))
	for _, conn := range targets {
		out = append(out, conn.ref())
		conn.closeWith(code, reason)
	}
	return out
}

// kickRef closes exactly one connection instance named by an epoch and id.
func (r *Registry) kickRef(ref Ref) bool {
	if ref.Epoch == "" || ref.ID == 0 {
		return false
	}
	r.bumpRevocationEpoch()
	r.mu.RLock()
	var target *Conn
	for conn := range r.conns {
		if conn.epoch == ref.Epoch && conn.id == ref.ID {
			target = conn
			break
		}
	}
	r.mu.RUnlock()
	if target == nil {
		return false
	}
	target.closeWith(CloseRevoked, "session revoked")
	return true
}
