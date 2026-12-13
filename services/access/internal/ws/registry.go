package ws

import (
	"sync"
	"time"
)

// Registry owns live connections, channel subscriptions and presence.
//
// It is the whole routing table: Access publishes into it in-process, so there
// is no broker topic tree and no external broker to keep in sync.
type Registry struct {
	mu       sync.RWMutex
	conns    map[*Conn]struct{}
	channels map[string]map[*Conn]struct{}
	hosts    map[string]int
	devices  map[string]int
}

func newRegistry() *Registry {
	return &Registry{
		conns:    map[*Conn]struct{}{},
		channels: map[string]map[*Conn]struct{}{},
		hosts:    map[string]int{},
		devices:  map[string]int{},
	}
}

func (r *Registry) add(conn *Conn) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.conns[conn] = struct{}{}
	switch conn.principal.Kind {
	case KindHost:
		r.hosts[conn.principal.HostID]++
	case KindDevice:
		r.devices[conn.principal.DeviceID]++
	}
}

func (r *Registry) remove(conn *Conn) {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.conns, conn)
	for channel, subscribers := range r.channels {
		delete(subscribers, conn)
		if len(subscribers) == 0 {
			delete(r.channels, channel)
		}
	}
	switch conn.principal.Kind {
	case KindHost:
		if r.hosts[conn.principal.HostID] > 0 {
			r.hosts[conn.principal.HostID]--
		}
		if r.hosts[conn.principal.HostID] == 0 {
			delete(r.hosts, conn.principal.HostID)
		}
	case KindDevice:
		if r.devices[conn.principal.DeviceID] > 0 {
			r.devices[conn.principal.DeviceID]--
		}
		if r.devices[conn.principal.DeviceID] == 0 {
			delete(r.devices, conn.principal.DeviceID)
		}
	}
}

// subscribe adds one connection to a channel. It reports false when the
// per-connection subscription bound would be exceeded.
func (r *Registry) subscribe(conn *Conn, channel string) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	count := 0
	for _, subscribers := range r.channels {
		if _, ok := subscribers[conn]; ok {
			count++
		}
	}
	if count >= maxSubscriptions {
		return false
	}
	if r.channels[channel] == nil {
		r.channels[channel] = map[*Conn]struct{}{}
	}
	r.channels[channel][conn] = struct{}{}
	return true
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
}

// publish fans one body out to the channel's subscribers. Reliable messages
// are acknowledged and retried per connection.
func (r *Registry) publish(channel string, body []byte, reliable bool, deadline time.Time) {
	r.mu.RLock()
	subscribers := make([]*Conn, 0, len(r.channels[channel]))
	for conn := range r.channels[channel] {
		subscribers = append(subscribers, conn)
	}
	r.mu.RUnlock()
	for _, conn := range subscribers {
		if !conn.isClosed() {
			conn.deliver(channel, body, reliable, deadline)
		}
	}
}

// publishPresence emits the online transition of one principal. The body is a
// single byte so the presence channel stays content-free.
func (r *Registry) publishPresence(principal Principal, online bool) {
	channels := presenceChannels(principal)
	body := []byte{0}
	if online {
		body = []byte{1}
	}
	for _, channel := range channels {
		r.publish(channel, body, true, time.Now().Add(30*time.Second))
	}
}

// Counts returns the live host and device connection counts for readiness and
// tests.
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

// HostOnline reports whether at least one connection of that Host is live.
func (r *Registry) HostOnline(hostID string) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.hosts[hostID] > 0
}

// Kick closes every connection of one session, device or Host with the given
// application close code. It runs only after the durable fence committed.
func (r *Registry) Kick(code int, reason string, match func(Principal) bool) int {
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

// KickHost closes every connection of one Host.
func (r *Registry) KickHost(hostID string) int {
	return r.Kick(CloseRevoked, "host revoked", func(p Principal) bool {
		return p.HostID != "" && p.HostID == hostID
	})
}
