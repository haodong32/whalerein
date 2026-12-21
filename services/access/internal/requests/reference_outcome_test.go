package requests

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A referenced command's admission must preserve the referenced ciphertext's
// lifecycle meaning. Only a temporary condition (not ready, storage disabled,
// unclassified store failure) may be retried; an expired, missing, malformed
// or forbidden reference is a stable outcome the caller must not retry as an
// outage. WIRE defines the object outcomes as 410 expired, 404 not found and
// 409/403 for the others, while only infrastructure failures are retryable.
func TestSubmitReferencedCommandClassifiesPayloadOutcomes(t *testing.T) {
	for _, tc := range []struct {
		name       string
		payloadErr error
		want       error
	}{
		{"expired object", payload.ErrExpired, ErrExpired},
		{"missing object", payload.ErrNotFound, ErrNotFound},
		{"not ready object", payload.ErrNotReady, ErrUnavailable},
		{"invalid reference", payload.ErrInvalid, ErrInvalidRequest},
		{"forbidden scope", payload.ErrForbidden, ErrForbidden},
		{"disabled storage", payload.ErrDisabled, ErrUnavailable},
		{"unclassified failure", errors.New("store down"), ErrUnavailable},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newFixture(t)
			f.payloads.err = tc.payloadErr
			request, _ := referencedCommand(f.now)
			_, _, err := f.service.Submit(context.Background(), input(request))
			if !errors.Is(err, tc.want) {
				t.Fatalf("submit with %v = %v, want %v", tc.payloadErr, err, tc.want)
			}
			if len(f.store.rows) != 0 {
				t.Fatal("unreadable reference was admitted")
			}
		})
	}
}

// A referenced command admitted while WebSocket presence was not yet known and
// forwarded later must settle with the error code matching what happened to
// its ciphertext. A Host rejection carrying retryable `unavailable` for a
// permanently gone object makes the client retry a command that can never be
// forwarded; the typed codes let it re-upload (expired), report absence
// (not_found) or reject bad input (invalid_argument).
func TestForwardDueReferencedPreflightClassifiesPayloadOutcomes(t *testing.T) {
	for _, tc := range []struct {
		name       string
		payloadErr error
		want       whalereinv1.ErrorCode
	}{
		{"expired object", payload.ErrExpired, whalereinv1.ErrorCode_expired},
		{"missing object", payload.ErrNotFound, whalereinv1.ErrorCode_not_found},
		{"not ready object", payload.ErrNotReady, whalereinv1.ErrorCode_unavailable},
		{"invalid reference", payload.ErrInvalid, whalereinv1.ErrorCode_invalid_argument},
		{"forbidden scope", payload.ErrForbidden, whalereinv1.ErrorCode_forbidden},
		{"unclassified failure", errors.New("store down"), whalereinv1.ErrorCode_unavailable},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			data, _ := storetest.NewSQLite(t)
			current := time.Now().UTC().Truncate(time.Millisecond)
			grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
				"h1|d1": {
					HostID: "h1", DeviceID: "d1", Active: true,
					GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
				},
			}}
			// Presence is not established yet when the command is submitted, so
			// admission queues it instead of forwarding it immediately.
			available := false
			relay := &fakeRelay{}
			presence := &fakePresence{online: map[string]bool{"h1": true}, available: &available}
			service := newRealStoreRequestsService(t, data, relay, presence, grants, current)
			service.now = func() time.Time { return current }
			checker := &fakePayloadChecker{}
			service.payloads = checker

			request, _ := referencedCommand(current)
			row, created, err := service.Submit(ctx, input(request))
			if err != nil || !created {
				t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
			}
			if len(relay.published) != 0 {
				t.Fatalf("command forwarded while presence was unavailable: %d", len(relay.published))
			}

			available = true
			checker.err = tc.payloadErr
			if err := service.ForwardDue(ctx); err != nil {
				t.Fatal(err)
			}
			stored, err := data.GetRequest(ctx, row.RequestID)
			if err != nil {
				t.Fatal(err)
			}
			if stored.Status != whalereinv1.OnlineStatus_rejected || stored.ErrorCode != tc.want {
				t.Fatalf("preflight outcome = status:%s code:%s, want rejected/%s",
					store.StatusName(stored.Status), stored.ErrorCode, tc.want)
			}
			if len(relay.published) != 0 {
				t.Fatalf("unreadable referenced command was forwarded: %d", len(relay.published))
			}
		})
	}
}
