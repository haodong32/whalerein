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

// maxBlockSetPayload bounds one block operation below the plugin's control
// request buffer (262144 bytes, AUTH_RESPONSE_MAX). The banner, request id and
// op line add a small constant, which the reserve below covers.
const maxBlockSetPayload = 240 << 10

// PushBlockSet applies the blocked-principal set. clear without principals
// clears the whole set; clear with principals removes only those entries, and
// the plugin fences an older revision. Each principal is one already formatted
// `principal <kind> <id> <until-unix-ms> <revision>` line. Large sets are sent
// in several bounded operations: the plugin rejects an oversized request
// without replying, which would otherwise leave the whole set unapplied.
func (s *Service) PushBlockSet(ctx context.Context, clear bool, principals []string) error {
	op := "block set"
	if clear {
		op = "block clear"
	}
	for _, batch := range chunkPrincipals(principals, maxBlockSetPayload-128) {
		if _, err := s.control.Request(ctx, op, batch); err != nil {
			return err
		}
	}
	return nil
}

// chunkPrincipals splits principal lines into payloads at or below limit bytes,
// counting the newline that follows each line. A single line larger than the
// limit is still sent alone so the caller receives the plugin's validation
// error instead of the line being silently dropped.
func chunkPrincipals(principals []string, limit int) [][]string {
	if len(principals) == 0 {
		return [][]string{nil}
	}
	batches := make([][]string, 0, len(principals)/16+1)
	batch := make([]string, 0, 16)
	size := 0
	for _, principal := range principals {
		line := len(principal) + 1
		if len(batch) > 0 && size+line > limit {
			batches = append(batches, batch)
			batch = make([]string, 0, 16)
			size = 0
		}
		batch = append(batch, principal)
		size += line
	}
	if len(batch) > 0 {
		batches = append(batches, batch)
	}
	return batches
}

// BrokerEpoch returns the broker-process epoch the presence view belongs to.
// A change means the plugin restarted with an empty blocked-principal set.
func (s *Service) BrokerEpoch() string {
	return s.presence.BrokerEpoch()
}
