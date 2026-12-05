package pairing

import (
	"context"
	"errors"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// HostDirectory returns the metadata exposed by an exact unused invitation.
func (s *Service) HostDirectory(ctx context.Context, hostID, invitation string) (*whalereinv1.HostDirectory, error) {
	entry, err := s.store.HostDirectory(ctx, hostID, HashInvitationToken(invitation), s.now())
	if errors.Is(err, store.ErrNotFound) {
		return nil, ErrHostNotFound
	}
	if err != nil {
		return nil, err
	}
	return &whalereinv1.HostDirectory{
		HostId: entry.HostID, DisplayName: entry.DisplayName, OsFamily: entry.OSFamily,
	}, nil
}
