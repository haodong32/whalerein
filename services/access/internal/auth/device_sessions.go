package auth

import (
	"context"
	"errors"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type DeviceSessionStore interface {
	AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error
	DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error)
	ActiveDeviceSession(context.Context, string, time.Time) (store.DeviceSession, error)
	DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error)
	ListDeviceSessionHostsPage(context.Context, store.DeviceSession, int, int) ([]store.Host, error)
}

func (s *Service) activeSession(ctx context.Context, identity Identity) (store.DeviceSession, error) {
	if s.sessions == nil {
		return store.DeviceSession{}, ErrUnauthorized
	}
	permission, err := s.sessions.ActiveDeviceSession(ctx, identity.SessionID, s.now())
	if errors.Is(err, store.ErrNotFound) || (err == nil && (permission.DeviceID != identity.DeviceID ||
		permission.AuthorityRevision != s.cfg.SessionAuthorityRevision)) {
		return store.DeviceSession{}, ErrUnauthorized
	}
	return permission, err
}

func (s *Service) sessionHosts(ctx context.Context, identity Identity) (store.DeviceSession, map[string]bool, error) {
	permission, err := s.activeSession(ctx, identity)
	if err != nil {
		return store.DeviceSession{}, nil, err
	}
	hosts, err := s.sessions.DeviceSessionHosts(ctx, permission)
	return permission, hosts, err
}

func (s *Service) sessionAllowsHost(ctx context.Context, identity Identity, hostID string) (bool, error) {
	permission, err := s.activeSession(ctx, identity)
	if err != nil {
		return false, err
	}
	type hostPointChecker interface {
		DeviceSessionAllowsHost(context.Context, store.DeviceSession, string) (bool, error)
	}
	if checker, ok := s.sessions.(hostPointChecker); ok {
		return checker.DeviceSessionAllowsHost(ctx, permission, hostID)
	}
	hosts, err := s.sessions.DeviceSessionHosts(ctx, permission)
	if err != nil {
		return false, err
	}
	return hosts[hostID], nil
}
