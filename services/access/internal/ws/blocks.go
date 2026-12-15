package ws

import (
	"maps"
	"sync"
	"time"
)

// blockSet is the in-process blocked-principal gate. The durable workspace
// block table stays the source of truth and replaces this map on reconcile.
type blockSet struct {
	mu       sync.RWMutex
	devices  map[string]time.Time
	sessions map[string]time.Time
}

func (b *blockSet) blocked(kind, id string, now time.Time) bool {
	if b == nil || id == "" {
		return false
	}
	b.mu.RLock()
	var until time.Time
	switch kind {
	case "device":
		until = b.devices[id]
	case "session":
		until = b.sessions[id]
	}
	b.mu.RUnlock()
	return until.After(now)
}

// ReplaceBlocks atomically swaps the in-process blocked device and session
// deadlines. Expired entries are ignored on read and dropped on the next pass.
func (s *Server) ReplaceBlocks(devices, sessions map[string]time.Time) {
	if s == nil {
		return
	}
	nextDevices := make(map[string]time.Time, len(devices))
	maps.Copy(nextDevices, devices)
	nextSessions := make(map[string]time.Time, len(sessions))
	maps.Copy(nextSessions, sessions)
	s.blocks.mu.Lock()
	s.blocks.devices = nextDevices
	s.blocks.sessions = nextSessions
	s.blocks.mu.Unlock()
}
