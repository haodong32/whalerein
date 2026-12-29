package ws

import (
	"context"
	"time"
)

// Publisher identifies the authenticated client connection that produced an
// inbound message. It is transport-internal: the wire frame carries no
// publisher, so consumers must use this value and never a channel segment.
type Publisher struct {
	Kind       string
	HostID     string
	DeviceID   string
	SessionID  string
	Connection Ref
}

// ServerMessage is one message routed to an Access-side subscription.
type ServerMessage struct {
	Channel     string
	Body        []byte
	Correlation string
	Deadline    time.Time
	Publisher   Publisher
	// ConnectionID identifies the admitted WebSocket connection that published
	// this message. Zero means the message did not originate from a client
	// connection.
	ConnectionID uint64
	// ErrorCode carries an application-level reply status for server-authored
	// frames. Zero means success.
	ErrorCode uint32
}

// ReplyHint is the optional detail of a retryable server reply: the shared
// ErrorCode that explains the status and the backoff hint in milliseconds.
// The zero value means none.
type ReplyHint struct {
	Reason       uint32
	RetryAfterMs uint32
}

// SetConnectionObserver installs a per-connection sink: it fires for every
// admitted connection and every close, not only for online transitions.
func (s *Server) SetConnectionObserver(observer func(Principal, Ref, bool)) {
	s.registry.mu.Lock()
	s.registry.connectionObserver = observer
	s.registry.mu.Unlock()
}

// Publish routes one message from Access into the transport. It is the only
// outbound entry point; there is no relay client and no wildcard tree.
func (s *Server) Publish(channel string, body []byte, correlation string, reliable bool, deadline time.Time) {
	s.PublishWithCode(channel, body, correlation, reliable, deadline, 0)
}

// PublishWithCode routes one server-authored reply with an application error
// code. Zero means success; non-zero codes are terminal unless documented.
func (s *Server) PublishWithCode(channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32) {
	if s == nil {
		return
	}
	s.registry.publishWithCode(channel, body, correlation, reliable, deadline, errorCode)
}

// publishWithHint is PublishWithCode plus a retryable-reply hint.
func (s *Server) publishWithHint(channel string, body []byte, correlation string, reliable bool, deadline time.Time, errorCode uint32, hint ReplyHint) {
	if s == nil {
		return
	}
	s.registry.publishFromWithHint(Publisher{}, 0, channel, body, correlation, reliable, deadline, errorCode, hint)
}

// PublishHostRequestAcknowledged publishes one reliable message on a Host
// request channel and reports whether the newest Host connection acknowledged
// it before ctx ended. It is only for the Host request lane; use the ordinary
// publish helpers for non-Host fan-out.
func (s *Server) PublishHostRequestAcknowledged(ctx context.Context, channel string, body []byte, correlation string, deadline time.Time, errorCode uint32) bool {
	if s == nil {
		return false
	}
	return s.registry.publishHostRequestAcknowledged(ctx, channel, body, correlation, deadline, errorCode)
}

// SetInboundHandler installs the in-process handler for client-origin messages.
func (s *Server) SetInboundHandler(handler func(ServerMessage)) {
	if s == nil {
		return
	}
	s.registry.setInboundHandler(handler)
}

// SetHostDeviceGrants installs the Host-to-Device grant checker used by the
// per-device presence authorization and by bound-Host presence pushes. Without
// it those operations fail closed.
func (s *Server) SetHostDeviceGrants(grants HostDeviceGrants) {
	if s == nil {
		return
	}
	s.hostGrants = grants
	if grants == nil {
		s.registry.setPresenceGrant(nil)
		return
	}
	s.registry.setPresenceGrant(func(hostID, deviceID string) bool {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		return grants.HostHasDeviceGrant(ctx, hostID, deviceID) == nil
	})
}

// SetPresenceObserver installs the single connectivity-transition sink.
func (s *Server) SetPresenceObserver(observer func(Principal, Ref, bool)) {
	if s == nil {
		return
	}
	s.registry.mu.Lock()
	s.registry.presenceObserver = observer
	s.registry.mu.Unlock()
}

// KickSession, KickDevice and KickHost are exposed so revocation can close the
// matching connections after the durable fence committed.
func (s *Server) KickSession(sessionID string) int { return s.registry.KickSession(sessionID) }
func (s *Server) KickDevice(deviceID string) int   { return s.registry.KickDevice(deviceID) }
func (s *Server) KickHost(hostID string) int       { return s.registry.KickHost(hostID) }

// KickQuotaSession and KickQuotaDevice close connections affected by a
// workspace quota block with the retryable quota close code. They keep the
// pairing and grants intact, unlike the revocation kicks above.
func (s *Server) KickQuotaSession(sessionID string) int {
	if s == nil {
		return 0
	}
	return s.registry.KickQuotaSession(sessionID)
}

func (s *Server) KickQuotaDevice(deviceID string) int {
	if s == nil {
		return 0
	}
	return s.registry.KickQuotaDevice(deviceID)
}

// Counts returns the live host and device connection counts.
func (s *Server) Counts() (hosts, devices int) { return s.registry.Counts() }

// HostOnline reports whether at least one connection of the Host is live.
func (s *Server) HostOnline(hostID string) bool { return s.registry.HostOnline(hostID) }

// Epoch returns this server process's connection epoch.
func (s *Server) Epoch() string {
	if s == nil {
		return ""
	}
	return s.epoch
}

// DrainUsage returns cumulative byte counters for every live connection plus
// the final counters of connections closed since the previous drain.
func (s *Server) DrainUsage() []UsageSample {
	if s == nil {
		return nil
	}
	out := s.registry.liveUsage()
	return append(out, s.registry.drainClosedUsage()...)
}

// DropHostScope removes the subscriptions of matching principals to one Host's
// channels after a durable grant revocation. The socket stays open for other
// Hosts; only the revoked scope stops receiving.
func (s *Server) DropHostScope(match func(Principal) bool, hostID string) int {
	if s == nil {
		return 0
	}
	return s.registry.DropHostScope(match, hostID)
}

// DropDeviceScope removes every subscription and cached publish authorization
// gated by one Device after a device-wide revocation. Matching Host
// connections stay open for their other Devices.
func (s *Server) DropDeviceScope(match func(Principal) bool, deviceID string) int {
	if s == nil {
		return 0
	}
	return s.registry.DropDeviceScope(match, deviceID)
}

// LiveRefs returns the live connection instances matching one predicate.
func (s *Server) LiveRefs(match func(Principal) bool) []Ref {
	if s == nil {
		return nil
	}
	return s.registry.refs(match)
}

// KickRefs closes every matching connection and returns the instances that
// were live when the kick started. It runs only after a durable fence.
func (s *Server) KickRefs(match func(Principal) bool, code int, reason string) []Ref {
	if s == nil {
		return nil
	}
	return s.registry.kickRefs(code, reason, match)
}

// KickRef closes one exact connection instance. A reference from an earlier
// epoch never matches, so a delayed retry cannot close a reused id.
func (s *Server) KickRef(ref Ref) bool {
	if s == nil {
		return false
	}
	return s.registry.kickRef(ref)
}

// SetBlocker installs the quota block gate. It runs during startup.
func (s *Server) SetBlocker(blocker func(kind, id string) bool) {
	if s == nil {
		return
	}
	s.blocker = blocker
}

// Blocked reports whether one principal is currently refused admission.
func (s *Server) Blocked(principal Principal) bool {
	if s == nil {
		return false
	}
	now := s.nowTime()
	check := func(kind, id string) bool {
		if s.blocks.blocked(kind, id, now) {
			return true
		}
		return s.blocker != nil && s.blocker(kind, id)
	}
	switch principal.Kind {
	case KindDevice:
		return check("device", principal.DeviceID) || check("session", principal.SessionID)
	case KindHost:
		return check("host", principal.HostID)
	}
	return false
}

func (s *Server) nowTime() time.Time {
	if s != nil && s.now != nil {
		return s.now()
	}
	return time.Now().UTC()
}
