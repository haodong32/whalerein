package ws

import (
	"strings"
	"time"
)

// ServerMessage is one message routed to an Access-side subscription.
type ServerMessage struct {
	Channel     string
	Body        []byte
	Correlation string
	Deadline    time.Time
}

// Publish routes one message from Access into the transport. It is the only
// outbound entry point; there is no broker client and no topic tree.
func (s *Server) Publish(channel string, body []byte, correlation string, reliable bool, deadline time.Time) {
	if s == nil {
		return
	}
	s.registry.publish(channel, body, correlation, reliable, deadline)
}

// AttachServer registers Access as a routing peer for the given channel
// patterns. A pattern may use `*` for exactly one path segment, mirroring the
// MQTT wildcard the broker used to subscribe with. The returned function
// detaches every registration.
func (s *Server) AttachServer(patterns []string, handler func(ServerMessage)) func() {
	if s == nil || handler == nil {
		return func() {}
	}
	return s.registry.attachServer(patterns, handler)
}

// SetPresenceObserver installs the single connectivity-transition sink. The
// broker's presence registry is fed from here instead of broker notifications.
func (s *Server) SetPresenceObserver(observer func(Principal, bool)) {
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
