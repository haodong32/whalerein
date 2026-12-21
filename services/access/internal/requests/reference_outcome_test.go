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
// its ciphertext. A deterministic inaccessible-reference fact -- expired,
// missing, malformed or forbidden -- is terminal rejected with the typed code
// so the client re-uploads (expired), reports absence (not_found) or rejects
// bad input (invalid_argument). A transient store/payload outage is not proof
// that the reference is unreadable: it must defer through the bounded publish
// retries and record the unconfirmed `unknown` only when that budget is
// exhausted, instead of terminalizing the first attempt as rejected.
func TestForwardDueReferencedPreflightClassifiesPayloadOutcomes(t *testing.T) {
	for _, tc := range []struct {
		name       string
		payloadErr error
		want       whalereinv1.ErrorCode
		transient  bool
	}{
		{"expired object", payload.ErrExpired, whalereinv1.ErrorCode_expired, false},
		{"missing object", payload.ErrNotFound, whalereinv1.ErrorCode_not_found, false},
		{"invalid reference", payload.ErrInvalid, whalereinv1.ErrorCode_invalid_argument, false},
		{"forbidden scope", payload.ErrForbidden, whalereinv1.ErrorCode_forbidden, false},
		{"not ready object", payload.ErrNotReady, 0, true},
		{"unclassified failure", errors.New("store down"), 0, true},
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
			if tc.transient {
				// The first claim is deferred, not finalized: the row keeps
				// its received status and stays pending another attempt.
				if stored.Status != whalereinv1.OnlineStatus_received ||
					stored.ForwardState != store.ForwardPending || stored.ForwardAttempts != 1 {
					t.Fatalf("transient preflight outcome = status:%s state:%q attempts:%d, want received/pending attempt 1",
						store.StatusName(stored.Status), stored.ForwardState, stored.ForwardAttempts)
				}
				// Keep the client waiting through the bounded retries.
				if renewed, err := data.RenewClientLease(ctx, "d1", row.RequestID, time.Hour); err != nil || !renewed {
					t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
				}
				for attempt := 2; attempt <= service.cfg.MaxAttempts; attempt++ {
					current = current.Add(service.cfg.RetryInterval + time.Second)
					if err := service.ForwardDue(ctx); err != nil {
						t.Fatal(err)
					}
					stored, err = data.GetRequest(ctx, row.RequestID)
					if err != nil {
						t.Fatal(err)
					}
					if stored.ForwardAttempts != attempt {
						t.Fatalf("attempt = %d, want %d", stored.ForwardAttempts, attempt)
					}
				}
				// The exhausted budget records the unconfirmed outcome
				// instead of a terminal rejected fact the outage never proved.
				if stored.Status != whalereinv1.OnlineStatus_unknown ||
					stored.ErrorCode != whalereinv1.ErrorCode_unavailable {
					t.Fatalf("exhausted transient preflight = status:%s code:%s, want unknown/unavailable",
						store.StatusName(stored.Status), stored.ErrorCode)
				}
				if len(relay.published) != 0 {
					t.Fatalf("transiently unreadable referenced command was forwarded: %d", len(relay.published))
				}
				return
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
