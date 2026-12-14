package ws

import (
	"context"
	"strings"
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
	// ErrorCode carries an application-level reply status for server-authored
	// frames. Zero means success.
	ErrorCode uint32
}

// SetConnectionObserver installs a per-connection sink: it fires for every
// admitted connection and every close, not only for online transitions.
func (s *Server) SetConnectionObserver(observer func(Principal, Ref, bool)) {
	s.registry.mu.Lock()
	s.registry.connectionObserver = observer
	s.registry.mu.Unlock()
}

// Publish routes one message from Access into the transport. It is the only
// outbound entry point; there is no broker client and no topic tree.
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

// PublishAcknowledged publishes one reliable message and reports whether the
// target subscriber acknowledged it before ctx ended. Callers use it where the
// relay contract treats "published" as "acknowledged by the peer".
func (s *Server) PublishAcknowledged(ctx context.Context, channel string, body []byte, correlation string, deadline time.Time, errorCode uint32) bool {
	if s == nil {
		return false
	}
	return s.registry.publishAcknowledged(ctx, channel, body, correlation, deadline, errorCode)
}

// AttachServer registers Access as a routing peer for the given channel
// patterns. A pattern may use `*` for exactly one path segment, mirroring the
// WebSocket wildcard the broker used to subscribe with. The returned function
// detaches every registration.
func (s *Server) AttachServer(patterns []string, handler func(ServerMessage)) func() {
	if s == nil || handler == nil {
		return func() {}
	}
	return s.registry.attachServer(patterns, handler)
}

// SetHostDeviceGrants installs the Host-to-Device grant checker used by the
// per-device presence authorization. Without it those subscriptions are denied.
func (s *Server) SetHostDeviceGrants(grants HostDeviceGrants) {
	s.hostGrants = grants
}

// SetPresenceObserver installs the single connectivity-transition sink. The
// broker's presence registry is fed from here instead of broker notifications.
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

// Counts returns the live host and device connection counts.
func (s *Server) Counts() (hosts, devices int) { return s.registry.Counts() }

// HostOnline reports whether at least one connection of the Host is live.
func (s *Server) HostOnline(hostID string) bool { return s.registry.HostOnline(hostID) }

// matchPattern matches one channel against a segment pattern where `*` matches
// exactly one non-empty segment.
func matchPattern(pattern, channel string) bool {
	if pattern == channel {
		return true
	}
	want := strings.Split(pattern, "/")
	got := strings.Split(channel, "/")
	if len(want) != len(got) {
		return false
	}
	for index := range want {
		if want[index] == "*" {
			if got[index] == "" {
				return false
			}
			continue
		}
		if want[index] != got[index] {
			return false
		}
	}
	return true
}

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
