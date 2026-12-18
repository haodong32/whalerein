package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A Host that stages a durable command result binds the reservation to the
// command row's recorded enrollment generation. A superseded generation cannot
// mint a new result object under the current enrollment; legacy omitted
// generations keep working only for the initial managed enrollment.
func TestDurableCommandResultReservationFencesSupersededEnrollment(t *testing.T) {
	for _, tc := range []struct {
		name     string
		recorded uint64
		current  uint64
		wantErr  error
	}{
		{name: "current enrollment", recorded: 1, current: 1},
		{name: "superseded enrollment", recorded: 1, current: 2, wantErr: ErrForbidden},
		{name: "legacy omitted generation on initial enrollment", recorded: 0, current: 1},
		{name: "legacy omitted generation after re-enrollment", recorded: 0, current: 2, wantErr: ErrForbidden},
		{name: "standalone generation", recorded: 0, current: 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			service, _, metadata, payloads := newTestService(t, true)
			grant := testGrant()
			grant.EnrollmentGeneration = tc.current
			metadata.grant = grant
			req := queryReserveRequest()
			// A durable command result leaves connection_ref empty; the command
			// row supplies the parent scope and login session.
			req.ConnectionRef = ""
			req.EnrollmentGeneration = 0
			metadata.command = store.Request{
				RequestID: req.RequestID, Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
				HostID: req.HostID, DeviceID: req.DeviceID, ChannelID: req.ChannelID,
				DeviceSessionID: "command-login", ExpiresAt: time.UnixMilli(req.ExpiresAtUnixMs),
				Stamp: &store.GrantStamp{
					GrantGeneration:            grant.GrantGeneration,
					RevocationGeneration:       grant.RevocationGeneration,
					DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
					EnrollmentGeneration:       tc.recorded,
				},
			}
			_, err := service.Reserve(context.Background(), req)
			if tc.wantErr != nil {
				if !errors.Is(err, tc.wantErr) {
					t.Fatalf("reserve error = %v, want %v", err, tc.wantErr)
				}
				if len(payloads.reserved) != 0 {
					t.Fatal("fenced durable command result reserved ciphertext")
				}
				return
			}
			if err != nil {
				t.Fatalf("reserve current durable command result: %v", err)
			}
			if len(payloads.reserved) != 1 {
				t.Fatalf("reservations = %d, want 1", len(payloads.reserved))
			}
			if input := payloads.reserved[0]; input.EnrollmentGeneration == nil ||
				uint64(*input.EnrollmentGeneration) != tc.current {
				t.Fatalf("reservation enrollment generation = %v, want %d", input.EnrollmentGeneration, tc.current)
			}
		})
	}
}
