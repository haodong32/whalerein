// Package sync runs Access's node-initiated sync channel to the account
// service.
//
// One long-poll delivers revisioned commands and repairs lost state with
// snapshots; a separate short-lived push request carries node-originated events
// and synchronous requests without draining the command outbox. Commands are
// persisted before apply and acknowledged only after the durable apply. The
// package never carries conversation content, request bodies or ciphertext.
package sync

import (
	"context"
	"errors"
	"fmt"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// Command is one revisioned desired-state item delivered by Cloud.
type Command struct {
	ItemID     string
	Kind       string
	ResourceID string
	Revision   uint64
	Payload    *whalereinv1.NodeSyncPayload
}

// Receipt is the optional typed result attached to an acknowledgement.
type Receipt struct {
	Payload *whalereinv1.NodeSyncPayload
}

// Handler applies one command kind. Implementations must be idempotent on
// (Kind, ResourceID, Revision); the registry also refuses a revision that is
// not newer than the durable applied state.
type Handler interface {
	Apply(context.Context, Command) (Receipt, error)
}

// HandlerFunc adapts one function to Handler.
type HandlerFunc func(context.Context, Command) (Receipt, error)

// Apply implements Handler.
func (f HandlerFunc) Apply(ctx context.Context, command Command) (Receipt, error) {
	return f(ctx, command)
}

// ErrUnknownCommandKind reports a command whose kind has no registered
// handler. The command is acknowledged as refused; Cloud retries or ignores it
// according to the resource's own failure posture.
var ErrUnknownCommandKind = errors.New("sync: no handler registered for command kind")

// RegisterCommand installs the handler for one command kind. Registering the
// same kind twice is refused instead of silently replacing a handler.
func (c *Client) RegisterCommand(kind string, handler Handler) error {
	if c == nil {
		return errors.New("sync: nil client")
	}
	if kind == "" {
		return errors.New("sync: command kind is required")
	}
	if handler == nil {
		return errors.New("sync: command handler is required")
	}
	c.handlersMu.Lock()
	defer c.handlersMu.Unlock()
	if c.handlers == nil {
		c.handlers = map[string]Handler{}
	}
	if _, exists := c.handlers[kind]; exists {
		return fmt.Errorf("sync: handler for kind %q is already registered", kind)
	}
	c.handlers[kind] = handler
	return nil
}

func (c *Client) handlerFor(kind string) (Handler, bool) {
	c.handlersMu.RLock()
	defer c.handlersMu.RUnlock()
	handler, ok := c.handlers[kind]
	return handler, ok
}
