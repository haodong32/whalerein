package ws

import (
	"context"
	"errors"
	"strings"
	"time"
)

// Principal is the authenticated identity bound to one connection.
type Principal struct {
	Kind      string
	HostID    string
	DeviceID  string
	SessionID string
	// ExpiresAt is the permit deadline this connection is bound to. It is
	// refreshed only by REAUTH with a newer permit.
	ExpiresAt time.Time
}

// Principal kinds.
const (
	KindDevice = "device"
	KindHost   = "host"
)

// Errors returned while authenticating or authorizing a connection.
var (
	ErrUnauthorized = errors.New("ws: unauthorized")
	ErrForbidden    = errors.New("ws: channel is not authorized")
	// ErrUnavailable reports an authority store that could not answer. It is
	// transient: the connection stays open and retries instead of being
	// reported as revoked.
	ErrUnavailable = errors.New("ws: authority is unavailable")
)

// DeviceIdentity is the authenticated device/session identity. The transport
// defines it locally so it never depends on the auth package.
type DeviceIdentity struct {
	DeviceID  string
	SessionID string
	// ExpiresAt is the permit deadline the transport must enforce. A zero
	// value means the principal has no expiring permit (Host credentials).
	ExpiresAt time.Time
}

// HostIdentity is the authenticated Host identity.
type HostIdentity struct {
	HostID string
}

// DeviceAuthenticator verifies a signed App-session permit and the local Host
// authorization of that session.
type DeviceAuthenticator interface {
	AuthenticateDeviceToken(ctx context.Context, token string) (DeviceIdentity, error)
	AuthorizeHost(ctx context.Context, identity DeviceIdentity, hostID string) error
}

// HostAuthenticator verifies the per-enrollment Host credential.
type HostAuthenticator interface {
	AuthenticateBroker(ctx context.Context, clientID, username, password string) (HostIdentity, error)
}

// Channel kinds.
const (
	channelHost           = "host"
	channelDevice         = "device"
	channelHostPresence   = "host_presence"
	channelDevicePresence = "device_presence"
	maxChannelLength      = 512
)

type parsedChannel struct {
	kind   string
	host   string
	device string
}

// parseChannel recognizes exactly the documented channels. Wildcards and
// unknown shapes are refused; a client can never smuggle a subscription
// pattern through a name.
func parseChannel(channel string) (parsedChannel, error) {
	if channel == "" || len(channel) > maxChannelLength || strings.ContainsAny(channel, "#+*") {
		return parsedChannel{}, ErrForbidden
	}
	parts := strings.Split(channel, "/")
	switch {
	case len(parts) == 2 && parts[0] == "presence" && parts[1] != "" && parts[1] != "device":
		return parsedChannel{kind: channelHostPresence, host: parts[1]}, nil
	case len(parts) == 3 && parts[0] == "presence" && parts[1] == "device" && parts[2] != "":
		return parsedChannel{kind: channelDevicePresence, device: parts[2]}, nil
	case len(parts) >= 3 && parts[0] == "host" && parts[1] != "":
		host := parts[1]
		rest := parts[2:]
		if len(rest) == 1 {
			switch rest[0] {
			case "request", "result", "event", "live":
				return parsedChannel{kind: channelHost, host: host}, nil
			}
			return parsedChannel{}, ErrForbidden
		}
		if len(rest) == 3 && rest[0] == "svc" && rest[1] == "self-status" &&
			(rest[2] == "request" || rest[2] == "reply") {
			return parsedChannel{kind: channelHost, host: host}, nil
		}
		if len(rest) == 3 && rest[0] == "device" && rest[1] != "" {
			switch rest[2] {
			case "event", "notice", "live", "query", "reply", "ack", "ready":
				return parsedChannel{kind: channelDevice, host: host, device: rest[1]}, nil
			}
		}
	}
	return parsedChannel{}, ErrForbidden
}

// authorizeChannel is the single place that decides whether one principal may
// use one channel. It derives everything from the verified principal and the
// live grant state; a client-supplied channel string is never trusted.
func authorizeChannel(ctx context.Context, device DeviceAuthenticator, principal Principal, channel string) error {
	parsed, err := parseChannel(channel)
	if err != nil {
		return err
	}
	switch principal.Kind {
	case KindHost:
		if principal.HostID == "" {
			return ErrForbidden
		}
		// A Host owns every channel scoped to its own identity, including the
		// device-specific lanes it publishes events on.
		if parsed.host == principal.HostID &&
			(parsed.kind == channelHost || parsed.kind == channelDevice || parsed.kind == channelHostPresence) {
			return nil
		}
		return ErrForbidden
	case KindDevice:
		if principal.DeviceID == "" {
			return ErrForbidden
		}
		if parsed.kind == channelDevicePresence {
			if parsed.device == principal.DeviceID {
				return nil
			}
			return ErrForbidden
		}
		if parsed.kind == channelDevice && parsed.device != principal.DeviceID {
			return ErrForbidden
		}
		if parsed.kind != channelDevice && parsed.kind != channelHostPresence {
			return ErrForbidden
		}
		if device == nil {
			return ErrForbidden
		}
		if err := device.AuthorizeHost(ctx, DeviceIdentity{
			DeviceID: principal.DeviceID, SessionID: principal.SessionID,
		}, parsed.host); err != nil {
			if errors.Is(err, ErrUnavailable) {
				return ErrUnavailable
			}
			return ErrForbidden
		}
		return nil
	default:
		return ErrForbidden
	}
}

// isLiveChannel reports the one best-effort family. Every other channel is
// reliable: it carries a message id and is acknowledged.
func isLiveChannel(channel string) bool { return strings.HasSuffix(channel, "/live") }

// presenceChannelFor returns the presence channels a connect/disconnect
// transition publishes to.
func presenceChannels(principal Principal) []string {
	switch principal.Kind {
	case KindHost:
		return []string{"presence/" + principal.HostID}
	case KindDevice:
		return []string{"presence/device/" + principal.DeviceID}
	default:
		return nil
	}
}
