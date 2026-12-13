package broker

import (
	"context"
)

// Session is the one transport session Access routes through. The in-process
// WebSocket registry implements it; there is no external broker client.
type Session interface {
	Publish(ctx context.Context, message Message) error
	Subscribe(ctx context.Context, topics []string, qos byte) error
	Done() <-chan struct{}
	Close() error
}

// Connector opens the transport session.
type Connector interface {
	Connect(ctx context.Context) (Session, error)
}

// SnapshotClient is one connection at a presence-snapshot boundary. Presence
// keeps this shape so attribution, receipts and observation code stay typed.
type SnapshotClient struct {
	SessionID      string
	ClientID       string
	Kind           string
	HostID         string
	DeviceID       string
	ConnID         uint64
	Revision       uint64
	PolicySequence uint64
	State          string
	Sequence       uint64
	Connected      int64
	Epoch          string
}

// Notification is one ordered connection lifecycle event. The WebSocket
// transport emits it from its connection observer, so presence keeps one
// ordered liveness path.
type Notification struct {
	SessionID   string
	Sequence    uint64
	Event       string
	ClientID    string
	Kind        string
	HostID      string
	DeviceID    string
	ConnID      uint64
	Epoch       string
	AtUnixMilli int64
	Reason      int
}

// Transport usernames name one device or one App session. Kicks and block
// enforcement address the same identities the WebSocket principal carries.
const (
	DeviceUsernamePrefix  = "device:"
	SessionUsernamePrefix = "session:"
)
