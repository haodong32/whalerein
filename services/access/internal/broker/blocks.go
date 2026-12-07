package broker

// Quota block operations over the private broker control topic. Access pushes a
// blocked-principal set so the plugin can refuse CONNECT synchronously, and
// kicks principals that are already connected.

import (
	"context"
	"errors"
	"strings"
)

// Principal username prefixes the broker assigns to quota-relevant principals.
// A Host username is never a quota kick target: a relay block cuts Devices and
// managed sessions only.
const (
	DeviceUsernamePrefix  = "device:"
	SessionUsernamePrefix = "session:"
)

// KickUsername disconnects every broker connection with the exact username.
// The plugin reports an absent connection as absent, not as an error, so a
// repeated or late kick is safe.
func (s *Service) KickUsername(ctx context.Context, username string) error {
	if username == "" {
		return errors.New("broker: kick username is required")
	}
	if (!strings.HasPrefix(username, DeviceUsernamePrefix) || len(username) == len(DeviceUsernamePrefix)) &&
		(!strings.HasPrefix(username, SessionUsernamePrefix) || len(username) == len(SessionUsernamePrefix)) {
		return errors.New("broker: quota kicks target only a named device or session username")
	}
	_, err := s.control.Request(ctx, "kick", []string{"username " + username})
	return err
}

// PushBlockSet applies the blocked-principal set. clear without principals
// clears the whole set; clear with principals removes only those entries, and
// the plugin fences an older revision. Each principal is one already formatted
// `principal <kind> <id> <until-unix-ms> <revision>` line.
func (s *Service) PushBlockSet(ctx context.Context, clear bool, principals []string) error {
	op := "block set"
	if clear {
		op = "block clear"
	}
	_, err := s.control.Request(ctx, op, principals)
	return err
}

// BrokerEpoch returns the broker-process epoch the presence view belongs to.
// A change means the plugin restarted with an empty blocked-principal set.
func (s *Service) BrokerEpoch() string {
	return s.presence.BrokerEpoch()
}
