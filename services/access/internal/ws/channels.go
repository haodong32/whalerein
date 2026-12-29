package ws

import (
	"context"
	"errors"
	"strings"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/identifier"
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
	AuthenticateHost(ctx context.Context, hostID, credential string) (HostIdentity, error)
}

// Channel kinds.
const (
	ChannelHost           = "host"
	ChannelDevice         = "device"
	ChannelHostPresence   = "host_presence"
	ChannelDevicePresence = "device_presence"

	channelHost           = ChannelHost
	channelDevice         = ChannelDevice
	channelHostPresence   = ChannelHostPresence
	channelDevicePresence = ChannelDevicePresence
	maxChannelLength      = 512
)

// ParsedChannel is one validated canonical WebSocket channel.
type ParsedChannel struct {
	Kind     string
	HostID   string
	DeviceID string
	Verb     string
}

type parsedChannel struct {
	kind   string
	host   string
	device string
	verb   string
}

// Direction is the operation a principal wants to perform on one channel.
type Direction string

const (
	DirectionSubscribe Direction = "subscribe"
	DirectionPublish   Direction = "publish"
)

// Canonical channel verbs.
const (
	VerbRequest           = "request"
	VerbResult            = "result"
	VerbEvent             = "event"
	VerbLive              = "live"
	VerbSelfStatusRequest = "self-status/request"
	VerbSelfStatusReply   = "self-status/reply"
	// VerbAlerts is the Host-origin, Access-consumed session alert lane. It is
	// reliable (control class) and Access never republishes it to a Device.
	VerbAlerts = "alerts"

	VerbQuery        = "query"
	VerbReply        = "reply"
	VerbNotice       = "notice"
	VerbCommand      = "command"
	VerbRead         = "read"
	VerbHeartbeat    = "heartbeat"
	VerbReceipt      = "receipt"
	VerbState        = "state"
	VerbHeartbeatAck = "heartbeat-ack"

	verbQuery        = VerbQuery
	verbCommand      = VerbCommand
	verbRead         = VerbRead
	verbHeartbeat    = VerbHeartbeat
	verbReceipt      = VerbReceipt
	verbState        = VerbState
	verbHeartbeatAck = VerbHeartbeatAck
)

// ValidID reports whether one Device identifier is safe to place in a
// canonical channel name: printable ASCII bounded to 200 bytes without the
// channel delimiters "/", "#", "+", "*" or the canonical "|" separator. Host
// ids are stricter (no ":") and use identifier.ValidHostID directly.
func ValidID(id string) bool {
	return identifier.ValidDeviceID(id)
}

// Canonical channel builders.
func HostRequestChannel(hostID string) string      { return "host/" + hostID + "/request" }
func HostResultChannel(hostID string) string       { return "host/" + hostID + "/result" }
func HostEventChannel(hostID string) string        { return "host/" + hostID + "/event" }
func HostPresenceChannel(hostID string) string     { return "presence/" + hostID }
func DevicePresenceChannel(deviceID string) string { return "presence/device/" + deviceID }
func SelfStatusRequestChannel(hostID string) string {
	return "host/" + hostID + "/svc/self-status/request"
}
func SelfStatusReplyChannel(hostID string) string { return "host/" + hostID + "/svc/self-status/reply" }

// SessionAlertChannel is the Host -> Access desensitized session alert lane.
func SessionAlertChannel(hostID string) string { return "host/" + hostID + "/svc/alerts" }

func DeviceQueryChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/query"
}
func DeviceReplyChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/reply"
}
func DeviceEventChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/event"
}
func DeviceNoticeChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/notice"
}
func DeviceCommandChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/command"
}
func DeviceReadChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/read"
}
func DeviceHeartbeatChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/heartbeat"
}
func DeviceReceiptChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/receipt"
}
func DeviceStateChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/state"
}
func DeviceHeartbeatAckChannel(hostID, deviceID string) string {
	return "host/" + hostID + "/device/" + deviceID + "/heartbeat-ack"
}

// ParseChannel parses one canonical WebSocket channel. Wildcards and unknown
// shapes are rejected.
func ParseChannel(channel string) (ParsedChannel, error) {
	parsed, err := parseChannel(channel)
	if err != nil {
		return ParsedChannel{}, err
	}
	return ParsedChannel{
		Kind:     parsed.kind,
		HostID:   parsed.host,
		DeviceID: parsed.device,
		Verb:     parsed.verb,
	}, nil
}

// channelGrantScope reports the grant scope that gates one canonical channel.
// Host request/presence channels are gated by their Host; Host-to-Device data
// lanes are gated by both Host and Device; a Device presence lane is gated by
// the Device's grant with its subscriber. Revocation cleanup and fixed-channel
// subscriptions classify channels through this one function so a new builder
// cannot silently escape scope teardown.
func channelGrantScope(channel string) (hostID, deviceID string) {
	parsed, err := parseChannel(channel)
	if err != nil {
		return "", ""
	}
	switch parsed.kind {
	case channelHost, channelHostPresence:
		return parsed.host, ""
	case channelDevice:
		return parsed.host, parsed.device
	case channelDevicePresence:
		return "", parsed.device
	default:
		return "", ""
	}
}

// isDeviceOrigin reports the lanes a Device publishes and Access consumes.
func isDeviceOrigin(verb string) bool {
	return verb == verbQuery || verb == verbCommand || verb == verbRead || verb == verbHeartbeat
}

// isServerOrigin reports the lanes Access authors for a Device. A client can
// subscribe to its own server-origin lanes but never publish on them.
func isServerOrigin(verb string) bool {
	return verb == verbReceipt || verb == verbState || verb == verbHeartbeatAck ||
		verb == VerbReply || verb == VerbNotice
}

// isHostOrigin reports the lanes a Host authors for Access.
func isHostOrigin(verb string) bool {
	return verb == VerbResult || verb == VerbEvent || verb == VerbSelfStatusReply ||
		verb == VerbAlerts
}

// isHostDeviceData reports the Host-to-Device data lanes. A Host may publish
// them only while it holds an active Device grant.
func isHostDeviceData(verb string) bool {
	return verb == VerbEvent || verb == VerbLive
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
		if !identifier.ValidHostID(parts[1]) {
			return parsedChannel{}, ErrForbidden
		}
		return parsedChannel{kind: channelHostPresence, host: parts[1]}, nil
	case len(parts) == 3 && parts[0] == "presence" && parts[1] == "device" && parts[2] != "":
		if !identifier.ValidDeviceID(parts[2]) {
			return parsedChannel{}, ErrForbidden
		}
		return parsedChannel{kind: channelDevicePresence, device: parts[2]}, nil
	case len(parts) >= 3 && parts[0] == "host" && parts[1] != "":
		host := parts[1]
		if !identifier.ValidHostID(host) {
			return parsedChannel{}, ErrForbidden
		}
		rest := parts[2:]
		if len(rest) == 1 {
			switch rest[0] {
			case "request", "result", "event", "live":
				return parsedChannel{kind: channelHost, host: host, verb: rest[0]}, nil
			}
			return parsedChannel{}, ErrForbidden
		}
		if len(rest) == 2 && rest[0] == "svc" && rest[1] == "alerts" {
			return parsedChannel{kind: channelHost, host: host, verb: VerbAlerts}, nil
		}
		if len(rest) == 3 && rest[0] == "svc" && rest[1] == "self-status" &&
			(rest[2] == "request" || rest[2] == "reply") {
			return parsedChannel{kind: channelHost, host: host, verb: "self-status/" + rest[2]}, nil
		}
		if len(rest) == 3 && rest[0] == "device" && rest[1] != "" {
			if !identifier.ValidDeviceID(rest[1]) {
				return parsedChannel{}, ErrForbidden
			}
			switch rest[2] {
			case "event", "notice", "live", "query", "reply",
				verbCommand, verbRead, verbHeartbeat,
				verbReceipt, verbState, verbHeartbeatAck:
				return parsedChannel{kind: channelDevice, host: host, device: rest[1], verb: rest[2]}, nil
			}
		}
	}
	return parsedChannel{}, ErrForbidden
}

// HostDeviceGrants reports whether a Host currently holds an active grant for
// one Device. It gates Host subscriptions to per-device presence lanes so a
// Host can never observe another tenant's Device.
type HostDeviceGrants interface {
	HostHasDeviceGrant(ctx context.Context, hostID, deviceID string) error
}

// authorizeChannel is the single place that decides whether one principal may
// use one channel. It derives everything from the verified principal and the
// live grant state; a client-supplied channel string is never trusted.
func authorizeChannel(ctx context.Context, device DeviceAuthenticator, principal Principal, channel string, direction Direction, grants ...HostDeviceGrants) error {
	parsed, err := parseChannel(channel)
	if err != nil {
		return err
	}
	switch principal.Kind {
	case KindHost:
		if principal.HostID == "" {
			return ErrForbidden
		}
		if parsed.kind == channelDevicePresence {
			// A Host may follow one Device's presence only while it holds an
			// active grant for that Device; presence is subscribe-only for it.
			if direction != DirectionSubscribe || parsed.device == "" || len(grants) == 0 || grants[0] == nil {
				return ErrForbidden
			}
			return hostDeviceGrant(ctx, grants[0], principal.HostID, parsed.device)
		}
		if direction == DirectionPublish {
			switch parsed.kind {
			case channelHost:
				// Access owns request and self-status/request; a Host authors
				// only result, event and the self-status reply on its own lanes.
				if parsed.host != principal.HostID || !isHostOrigin(parsed.verb) {
					return ErrForbidden
				}
				return nil
			case channelDevice:
				// A Host may write only the Host-to-Device data lanes, and only
				// for a Device it is granted. Server-origin reply/notice lanes and
				// device-origin query/command/read/heartbeat lanes are not Host
				// publishers.
				if parsed.host != principal.HostID || !isHostDeviceData(parsed.verb) {
					return ErrForbidden
				}
				if len(grants) == 0 || grants[0] == nil {
					return ErrForbidden
				}
				return hostDeviceGrant(ctx, grants[0], principal.HostID, parsed.device)
			default:
				return ErrForbidden
			}
		}
		// A Host subscribes only to its own Host scope and its own presence.
		// The alert lane is Host-published and consumed by Access itself, so a
		// Host (like every other principal) may never subscribe to it.
		if parsed.verb == VerbAlerts {
			return ErrForbidden
		}
		if parsed.host == principal.HostID &&
			(parsed.kind == channelHost || parsed.kind == channelHostPresence) {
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
		if parsed.kind == channelHostPresence {
			return deviceAuthorizesHost(ctx, device, principal, parsed.host)
		}
		if parsed.kind != channelDevice || parsed.device != principal.DeviceID {
			return ErrForbidden
		}
		if direction == DirectionPublish {
			// A Device publishes only its own device-origin lanes. It can never
			// publish the event/notice/reply lanes Access or the Host author, nor
			// its own receipt/state/heartbeat-ack.
			if isServerOrigin(parsed.verb) || !isDeviceOrigin(parsed.verb) {
				return ErrForbidden
			}
			return deviceAuthorizesHost(ctx, device, principal, parsed.host)
		}
		// A Device subscribes only to its own inbound lanes. Subscribing to the
		// lanes it publishes would echo control frames back to itself.
		if isDeviceOrigin(parsed.verb) {
			return ErrForbidden
		}
		return deviceAuthorizesHost(ctx, device, principal, parsed.host)
	default:
		return ErrForbidden
	}
}

func hostDeviceGrant(ctx context.Context, grants HostDeviceGrants, hostID, deviceID string) error {
	if grants == nil || deviceID == "" {
		return ErrForbidden
	}
	if err := grants.HostHasDeviceGrant(ctx, hostID, deviceID); err != nil {
		if errors.Is(err, ErrUnavailable) {
			return ErrUnavailable
		}
		return ErrForbidden
	}
	return nil
}

func deviceAuthorizesHost(ctx context.Context, device DeviceAuthenticator, principal Principal, hostID string) error {
	if device == nil || hostID == "" {
		return ErrForbidden
	}
	if err := device.AuthorizeHost(ctx, DeviceIdentity{
		DeviceID: principal.DeviceID, SessionID: principal.SessionID,
	}, hostID); err != nil {
		if errors.Is(err, ErrUnavailable) {
			return ErrUnavailable
		}
		return ErrForbidden
	}
	return nil
}

// isLiveChannel reports the one best-effort family. Every other channel is
// reliable: it carries a message id and is acknowledged.
func isLiveChannel(channel string) bool { return strings.HasSuffix(channel, "/live") }

// presenceChannelFor returns the presence channels a connect/disconnect
// transition publishes to.
func presenceChannels(principal Principal) []string {
	switch principal.Kind {
	case KindHost:
		return []string{HostPresenceChannel(principal.HostID)}
	case KindDevice:
		return []string{DevicePresenceChannel(principal.DeviceID)}
	default:
		return nil
	}
}
