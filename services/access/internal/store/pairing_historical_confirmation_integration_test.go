//go:build integration

package store_test

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// A new Host acknowledgement cannot confirm an AUTHORIZE-only outbox record.
func TestNewPairingConfirmationRejectsWrongPersistedPhase(t *testing.T) {
	s, _ := storetest.New(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.EnsureHost(ctx, "host"); err != nil {
		t.Fatal(err)
	}
	hash, authHash := bytes.Repeat([]byte{4}, 32), bytes.Repeat([]byte{5}, 32)
	if err := s.CreatePairingToken(ctx, hash, "host", now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	op, notice := fixturePairingOperation(t, s, hash, "host", "device", "claim", now, nil)
	var response whalereinv1.PairingClaimResponse
	if err := proto.Unmarshal(op.FinishResponse, &response); err != nil {
		t.Fatal(err)
	}
	response.ProtocolVersion = 1
	op.FinishResponse, _ = proto.Marshal(&response)
	fingerprint := identity.Fingerprint(identity.PublicKey(response.DevicePublicKey, response.DevicePqPublicKey))
	if accepted, err := s.CommitPairing(ctx, hash, "host", "device", fingerprint, authHash, now, notice, &op); err != nil || !accepted {
		t.Fatal("valid setup did not commit")
	}
	var claim whalereinv1.PairingClaim
	if err := proto.Unmarshal(notice.Body, &claim); err != nil {
		t.Fatal(err)
	}
	claim.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_AUTHORIZE
	body, _ := proto.Marshal(&claim)
	if _, err := s.Pool().Exec(ctx, `UPDATE requests SET request_body=$2 WHERE request_id=$1`, notice.RequestId, body); err != nil {
		t.Fatal(err)
	}
	ack, _ := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: "device"})
	_, _ = s.ApplyHostResult(ctx, store.HostResultUpdate{RequestID: notice.RequestId, HostID: "host", DeviceID: "device", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: ack, At: now})
	outcome, err := s.PairingOutcome(ctx, "claim", "device")
	if err != nil || !outcome.Active || outcome.HostConfirmed {
		t.Fatal("AUTHORIZE-only outbox was accepted as Host COMMIT confirmation")
	}
	if _, err := s.ActiveDeviceByAuthHash(ctx, authHash); err != nil {
		t.Fatal("failed confirmation removed the original credential")
	}
}

// A timely Host ACK may rely on durable COMMIT binding after body cleanup, but
// never on an absent proof or a contradictory retained body.
func TestLatePairingAcknowledgementRequiresVerifiedCleanedCommit(t *testing.T) {
	for _, tc := range []struct {
		name, body                                    string
		keepProof, wantConfirmed, late, wrongProtocol bool
	}{
		{"verified commit body cleaned", "empty", true, true, false, false},
		{"unverified commit body cleaned", "empty", false, false, false, false},
		{"verified flag but contradictory body", "wrong", true, false, false, false},
		{"verified body cleaned but ACK late", "empty", true, false, true, false},
		{"verified body cleaned but protocol changed", "empty", true, false, false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s, op, notice, now := committedPairingFixture(t)
			ctx := context.Background()
			body := []byte{}
			if tc.body == "wrong" {
				var claim whalereinv1.PairingClaim
				if err := proto.Unmarshal(notice.Body, &claim); err != nil {
					t.Fatal(err)
				}
				claim.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_AUTHORIZE
				body, _ = proto.Marshal(&claim)
			}
			if _, err := s.Pool().Exec(ctx, `UPDATE requests SET request_body=$2,bodies_cleared=$3 WHERE request_id=$1`, notice.RequestId, body, tc.body == "empty"); err != nil {
				t.Fatal(err)
			}
			if !tc.keepProof {
				if _, err := s.Pool().Exec(ctx, `UPDATE pairing_outcomes SET commit_binding_verified=false WHERE claim_id=$1`, op.ClaimID); err != nil {
					t.Fatal(err)
				}
			}
			if tc.wrongProtocol {
				if _, err := s.Pool().Exec(ctx, `UPDATE requests SET protocol_version=2 WHERE request_id=$1`, notice.RequestId); err != nil {
					t.Fatal(err)
				}
			}
			ack, _ := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: op.DeviceID})
			ackAt := now
			if tc.late {
				ackAt = time.UnixMilli(notice.ExpiresAtUnixMs)
			}
			applied, err := s.ApplyHostResult(ctx, store.HostResultUpdate{RequestID: notice.RequestId, HostID: op.HostID, DeviceID: op.DeviceID, Status: whalereinv1.OnlineStatus_succeeded, ResultBody: ack, At: ackAt})
			if tc.late {
				if err != nil && !errors.Is(err, store.ErrConflict) {
					t.Fatal("late acknowledgement failed unexpectedly")
				}
				stored, getErr := s.GetRequest(ctx, notice.RequestId)
				if getErr != nil || len(stored.ResultBody) != 0 {
					t.Fatal("late acknowledgement restored an expired result body")
				}
			} else if tc.wantConfirmed {
				if err != nil || !applied {
					t.Fatal("timely acknowledgement with durable proof was not applied")
				}
			} else if applied || !errors.Is(err, store.ErrConflict) {
				t.Fatal("unproven acknowledgement was not rejected")
			}
			out, err := s.PairingOutcome(ctx, op.ClaimID, op.DeviceID)
			if err != nil || !out.Active || out.HostConfirmed != tc.wantConfirmed {
				t.Fatal("acknowledgement changed confirmation incorrectly")
			}
			if _, err := s.ActiveDeviceByAuthHash(ctx, bytes.Repeat([]byte{8}, 32)); err != nil {
				t.Fatal("acknowledgement changed the active credential")
			}
		})
	}
}

