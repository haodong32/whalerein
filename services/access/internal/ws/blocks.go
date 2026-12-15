package ws

import (
	"context"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"
)

// Principal prefixes used by quota block enforcement.
const (
	DevicePrincipalPrefix  = "device:"
	SessionPrincipalPrefix = "session:"
)

// blockSet is the in-process blocked-principal gate. The durable block list is
// reconciled into it; the durable list stays the source of truth, so a restart
// simply re-pushes the current rows.
type blockSet struct {
	mu      sync.RWMutex
	entries map[string]blockEntry
}

type blockEntry struct {
	kind     string
	id       string
	until    time.Time
	revision uint64
}

func (b *blockSet) blocked(kind, id string, now time.Time) bool {
	if b == nil || id == "" {
		return false
	}
	b.mu.RLock()
	entry, ok := b.entries[kind+":"+id]
	b.mu.RUnlock()
	return ok && entry.until.After(now)
}

// apply merges one bounded set/clear batch and returns every principal that is
// now blocked, so the caller can close its live connections.
func (b *blockSet) apply(clear bool, principals []string, now time.Time) ([]blockEntry, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.entries == nil {
		b.entries = map[string]blockEntry{}
	}
	if clear && len(principals) == 0 {
		b.entries = map[string]blockEntry{}
		return nil, nil
	}
	blockedNow := make([]blockEntry, 0, len(principals))
	for _, line := range principals {
		entry, err := parseBlockLine(line, clear)
		if err != nil {
			return nil, err
		}
		key := entry.kind + ":" + entry.id
		if clear {
			if previous, ok := b.entries[key]; ok && entry.revision >= previous.revision {
				delete(b.entries, key)
			}
			continue
		}
		if previous, ok := b.entries[key]; ok && entry.revision < previous.revision {
			// The durable revision is a monotonic high-water mark: an older
			// push must never shorten or clear a newer block.
			continue
		}
		if entry.until.After(now) {
			b.entries[key] = entry
			blockedNow = append(blockedNow, entry)
			continue
		}
		delete(b.entries, key)
	}
	return blockedNow, nil
}

func parseBlockLine(line string, clear bool) (blockEntry, error) {
	fields := strings.Fields(line)
	if len(fields) != 5 || fields[0] != "principal" {
		return blockEntry{}, fmt.Errorf("ws: invalid block principal line")
	}
	kind, id := fields[1], fields[2]
	if (kind != "device" && kind != "session") || id == "" || strings.ContainsAny(id, " \t\r\n") {
		return blockEntry{}, fmt.Errorf("ws: invalid block principal")
	}
	until, err := strconv.ParseInt(fields[3], 10, 64)
	if err != nil || (!clear && until <= 0) || (clear && until < 0) {
		return blockEntry{}, fmt.Errorf("ws: invalid block deadline")
	}
	revision, err := strconv.ParseUint(fields[4], 10, 64)
	if err != nil {
		return blockEntry{}, fmt.Errorf("ws: invalid block revision")
	}
	return blockEntry{kind: kind, id: id, until: time.UnixMilli(until).UTC(), revision: revision}, nil
}

// KickPrincipal disconnects every transport connection with the exact device
// or session identity. A repeated or late kick is a safe no-op.
func (s *Server) KickPrincipal(_ context.Context, principal string) error {
	if s == nil {
		return ErrUnavailable
	}
	if principal == "" {
		return errors.New("ws: kick principal is required")
	}
	switch {
	case strings.HasPrefix(principal, DevicePrincipalPrefix) && len(principal) > len(DevicePrincipalPrefix):
		s.KickDevice(strings.TrimPrefix(principal, DevicePrincipalPrefix))
		return nil
	case strings.HasPrefix(principal, SessionPrincipalPrefix) && len(principal) > len(SessionPrincipalPrefix):
		s.KickSession(strings.TrimPrefix(principal, SessionPrincipalPrefix))
		return nil
	}
	return errors.New("ws: quota kicks target only a named device or session principal")
}

// PushBlockSet applies the blocked-principal set in-process and closes the
// connections it now blocks. clear without principals clears the whole set;
// clear with principals removes only those entries.
func (s *Server) PushBlockSet(_ context.Context, clear bool, principals []string) error {
	if s == nil {
		return ErrUnavailable
	}
	blocked, err := s.blocks.apply(clear, principals, s.nowTime())
	if err != nil {
		return err
	}
	for _, entry := range blocked {
		switch entry.kind {
		case "device":
			s.KickDevice(entry.id)
		case "session":
			s.KickSession(entry.id)
		}
	}
	return nil
}

// BrokerEpoch returns the transport epoch of this server process.
func (s *Server) BrokerEpoch() string {
	return s.Epoch()
}
