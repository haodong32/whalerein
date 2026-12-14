package broker

import (
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Reserved WebSocket User Property names. The pinned broker stamps
// PropertyConnection on every external ingress PUBLISH and checks
// PropertyTarget on directed deliveries. Access only reads the ingress stamp
// and sets the target on query replies.
const (
	PropertyConnection = "whalerein-connection"
	PropertyTarget     = "whalerein-target"
)

// UserProperty is one WebSocket User Property pair.
type UserProperty struct {
	Key   string
	Value string
}

// MessageProperties is the WebSocket property subset the relay contract uses.
// Every field is optional; a zero value omits the property.
type MessageProperties struct {
	CorrelationData []byte
	ResponseTopic   string
	MessageExpiry   *uint32
	UserProperties  []UserProperty
	// RequireAck asks the transport to wait for the peer delivery
	// acknowledgement before reporting a successful publish. The relay uses it
	// where "published" must mean "the Host admitted the command".
	RequireAck bool
}

// Get returns the first User Property value for key.
func (p MessageProperties) Get(key string) string {
	for _, property := range p.UserProperties {
		if property.Key == key {
			return property.Value
		}
	}
	return ""
}

// Has reports whether any User Property with key is present.
func (p MessageProperties) Has(key string) bool {
	for _, property := range p.UserProperties {
		if property.Key == key {
			return true
		}
	}
	return false
}

// WithUserProperty returns a copy with one User Property appended.
func (p MessageProperties) WithUserProperty(key, value string) MessageProperties {
	properties := make([]UserProperty, 0, len(p.UserProperties)+1)
	properties = append(properties, p.UserProperties...)
	properties = append(properties, UserProperty{Key: key, Value: value})
	p.UserProperties = properties
	return p
}

// Message is one complete WebSocket PUBLISH. The same shape is used for ingress
// dispatch and outbound publication so properties never get dropped between
// the connector and the dispatcher.
type Message struct {
	Topic      string
	Payload    []byte
	QoS        byte
	Retain     bool
	Properties MessageProperties
	// Publisher is the authenticated client connection that produced an
	// ingress message. Access-originated messages leave it zero. Handlers must
	// authorize on this identity instead of a channel segment.
	Publisher Publisher
	// ErrorCode is the application-level reply status for server-authored
	// messages. Zero means success.
	ErrorCode uint32
}

// Publisher is the authenticated identity carried with an ingress message.
type Publisher struct {
	Kind       string
	HostID     string
	DeviceID   string
	SessionID  string
	Connection ConnectionRef
}

// ConnectionRef is the Broker-issued identity of one accepted connection. It
// is an alias of the shared store type so the durable revocation scope and the
// presence registry cannot drift.
type ConnectionRef = store.ConnectionRef

// ScopeConnection is one admitted connection frozen into a revocation scope.
type ScopeConnection = store.ScopeConnection

// ParseConnectionRef parses the reserved connection reference property and the
// snapshot `ref` field.
func ParseConnectionRef(value string) (ConnectionRef, bool) {
	return store.ParseConnectionRef(value)
}
