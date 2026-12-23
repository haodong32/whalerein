package main

import (
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// TestWSAuthErrorMapsDenials pins the transport adapter's denial mapping: a
// retryable authority denial becomes ws.ErrUnavailable, while a terminal
// denial keeps its typed end and a generic error passes through unchanged.
func TestWSAuthErrorMapsDenials(t *testing.T) {
	retryable := &auth.AuthorityDenial{StatusCode: 503, Cause: errors.New("store")}
	if err := wsAuthError(retryable); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("503 denial = %v", err)
	}
	terminal := &auth.AuthorityDenial{StatusCode: 403}
	if err := wsAuthError(terminal); !errors.As(err, &terminal) {
		t.Fatalf("403 denial = %v", err)
	}
	if err := wsAuthError(auth.ErrUnavailable); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("unavailable = %v", err)
	}
	generic := errors.New("other")
	if err := wsAuthError(generic); !errors.Is(err, generic) {
		t.Fatalf("generic error = %v", err)
	}
}
