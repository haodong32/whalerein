//go:build integration

package store_test

import (
	"bytes"
	"context"
	"errors"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

func committedPairingFixture(t *testing.T) (*store.Store, store.PairingOperation, *whalereinv1.HostRequest, time.Time) {
	t.Helper()
	s, _ := storetest.New(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.EnsureHost(ctx, "legacy-host"); err != nil {
		t.Fatal(err)
	}
	hash := bytes.Repeat([]byte{7}, 32)
	if err := s.CreatePairingToken(ctx, hash, "legacy-host", now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := fixturePairingOperation(t, s, hash, "legacy-host", "legacy-device", "legacy-claim", now, nil)
	var response whalereinv1.PairingClaimResponse
	if err := proto.Unmarshal(op.FinishResponse, &response); err != nil {
		t.Fatal(err)
	}
	response.ProtocolVersion = 1
	op.FinishResponse, _ = proto.Marshal(&response)
	fingerprint := identity.Fingerprint(identity.PublicKey(response.DevicePublicKey, response.DevicePqPublicKey))
	if used, err := s.CommitPairing(ctx, hash, op.HostID, op.DeviceID, fingerprint, bytes.Repeat([]byte{8}, 32), now, notice, &op); err != nil || !used {
		t.Fatal("fixture commit failed")
	}
	return s, op, notice, now
}

// A late validated Host acknowledgement remains recoverable after operation and invitation cleanup without a client retry.
func TestLatePairingHostAcknowledgementSurvivesCleanup(t *testing.T) {
	s, op, notice, now := committedPairingFixture(t)
	ctx := context.Background()
	body, _ := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: op.DeviceID})
	applied, err := s.ApplyHostResult(ctx, store.HostResultUpdate{RequestID: notice.RequestId, HostID: op.HostID, DeviceID: op.DeviceID, Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, At: now})
	if err != nil || !applied {
		t.Fatal("late acknowledgement not accepted")
	}
	if _, err = s.DeleteExpiredPairingTokens(ctx, now.Add(2*time.Hour)); err != nil {
		t.Fatal(err)
	}
	if _, err = s.ClearExpiredBodies(ctx, now.Add(2*time.Hour)); err != nil {
		t.Fatal(err)
	}
	outcome, err := s.PairingOutcome(ctx, op.ClaimID, op.DeviceID)
	if err != nil || !outcome.Active || !outcome.HostConfirmed {
		t.Fatal("late Host confirmation did not survive cleanup")
	}
}

// Late pairing acknowledgements require matching identity and cannot establish an active grant after revocation.
func TestLatePairingAcknowledgementRequiresBindingAndActiveGrant(t *testing.T) {
	for _, variant := range []string{"wrong-host", "wrong-device", "wrong-request", "failed-status", "wrong-body-device", "malformed", "expired", "revoked-first", "confirmed-then-revoked"} {
		t.Run(variant, func(t *testing.T) {
			s, op, notice, now := committedPairingFixture(t)
			ctx := context.Background()
			if variant == "revoked-first" {
				if err := s.RevokeGrant(ctx, op.HostID, op.DeviceID, now); err != nil {
					t.Fatal(err)
				}
			}
			body, _ := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: op.DeviceID})
			update := store.HostResultUpdate{RequestID: notice.RequestId, HostID: op.HostID, DeviceID: op.DeviceID, Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, At: now}
			switch variant {
			case "wrong-host":
				update.HostID = "other"
			case "wrong-device":
				update.DeviceID = "other"
			case "wrong-request":
				update.RequestID = "other"
			case "failed-status":
				update.Status = whalereinv1.OnlineStatus_failed
			case "wrong-body-device":
				update.ResultBody, _ = proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: "other"})
			case "malformed":
				update.ResultBody = []byte{0xff}
			case "expired":
				update.At = time.UnixMilli(notice.ExpiresAtUnixMs).Add(time.Millisecond)
			}
			if _, err := s.ApplyHostResult(ctx, update); err != nil {
				t.Fatal(err)
			}
			if variant == "confirmed-then-revoked" {
				if err := s.RevokeGrant(ctx, op.HostID, op.DeviceID, now); err != nil {
					t.Fatal(err)
				}
			}
			outcome, err := s.PairingOutcome(ctx, op.ClaimID, op.DeviceID)
			if err != nil {
				t.Fatal(err)
			}
			if variant == "confirmed-then-revoked" {
				if !outcome.HostConfirmed || outcome.Active {
					t.Fatal("revoked outcome state incorrect")
				}
			} else if outcome.HostConfirmed {
				t.Fatal("unproven acknowledgement recorded")
			}
		})
	}
}

// A synchronous Host acknowledgement received after its COMMIT deadline cannot establish confirmation.
func TestPairingSynchronousExpiredAcknowledgementCannotConfirm(t *testing.T) {
	s, op, notice, now := committedPairingFixture(t)
	ctx := context.Background()
	if _, err := s.Pool().Exec(ctx, `UPDATE requests SET expires_at=$2 WHERE request_id=$1`, notice.RequestId, now.Add(-time.Millisecond)); err != nil {
		t.Fatal(err)
	}
	if confirmed, err := s.ConfirmPairingHost(ctx, op.ClaimID, op.HostID, op.DeviceID, notice.RequestId, "", now); err == nil || confirmed {
		t.Fatal("expired synchronous acknowledgement confirmed")
	}
	outcome, err := s.PairingOutcome(ctx, op.ClaimID, op.DeviceID)
	if err != nil || outcome.HostConfirmed {
		t.Fatal("expired acknowledgement recorded")
	}
}

// Direct and late Host acknowledgements share the exact exclusive COMMIT deadline.
func TestPairingAcknowledgementDeadlineBoundaries(t *testing.T) {
	for _, path := range []string{"direct", "late"} {
		for _, delta := range []time.Duration{-time.Millisecond, 0, time.Millisecond} {
			t.Run(path+delta.String(), func(t *testing.T) {
				s, op, notice, now := committedPairingFixture(t)
				ctx := context.Background()
				deadline := now.Add(30 * time.Second)
				if _, err := s.Pool().Exec(ctx, `UPDATE requests SET expires_at=$2 WHERE request_id=$1`, notice.RequestId, deadline); err != nil {
					t.Fatal(err)
				}
				at := deadline.Add(delta)
				if path == "direct" {
					confirmed, err := s.ConfirmPairingHost(ctx, op.ClaimID, op.HostID, op.DeviceID, notice.RequestId, "", at)
					if delta < 0 {
						if err != nil || !confirmed {
							t.Fatal("valid direct acknowledgement rejected")
						}
					} else if err == nil || confirmed {
						t.Fatal("expired direct acknowledgement accepted")
					}
				} else {
					body, _ := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: op.DeviceID})
					if _, err := s.ApplyHostResult(ctx, store.HostResultUpdate{RequestID: notice.RequestId, HostID: op.HostID, DeviceID: op.DeviceID, Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, At: at}); err != nil {
						t.Fatal(err)
					}
				}
				outcome, err := s.PairingOutcome(ctx, op.ClaimID, op.DeviceID)
				if err != nil {
					t.Fatal(err)
				}
				if outcome.HostConfirmed != (delta < 0) {
					t.Fatal("deadline produced incorrect confirmation")
				}
			})
		}
	}
}

// Concurrent late ACK, both cleanup paths and revocation cannot revive a grant or invent an identity.
func TestConcurrentPairingCleanupAcknowledgementAndRevocation(t *testing.T) {
	for attempt := 0; attempt < 8; attempt++ {
		s, op, notice, now := committedPairingFixture(t)
		ctx := context.Background()
		body, _ := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: op.DeviceID})
		start := make(chan struct{})
		type result struct {
			name string
			err  error
		}
		errs := make(chan result, 4)
		var group sync.WaitGroup
		tasks := []struct {
			name string
			run  func() error
		}{
			{"ack", func() error {
				_, err := s.ApplyHostResult(ctx, store.HostResultUpdate{RequestID: notice.RequestId, HostID: op.HostID, DeviceID: op.DeviceID, Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, At: now})
				return err
			}},
			{"bodies", func() error { _, err := s.ClearExpiredBodies(ctx, now.Add(2*time.Hour)); return err }},
			{"tokens", func() error { _, err := s.DeleteExpiredPairingTokens(ctx, now.Add(2*time.Hour)); return err }},
			{"revoke", func() error { return s.RevokeGrant(ctx, op.HostID, op.DeviceID, now) }},
		}
		for _, task := range tasks {
			group.Add(1)
			go func(item struct {
				name string
				run  func() error
			}) {
				defer group.Done()
				<-start
				errs <- result{item.name, item.run()}
			}(task)
		}
		close(start)
		group.Wait()
		close(errs)
		ackRejected := false
		for result := range errs {
			if result.err != nil {
				// Cleanup may remove the only COMMIT body before this ACK is
				// applied. The explicit conflict must not become confirmation.
				if result.name == "ack" && errors.Is(result.err, store.ErrConflict) {
					ackRejected = true
					continue
				}
				switch result.name {
				case "ack":
					t.Fatal("concurrent acknowledgement failed")
				case "bodies":
					t.Fatal("concurrent body cleanup failed")
				case "tokens":
					t.Fatal("concurrent token cleanup failed")
				case "revoke":
					t.Fatal("concurrent revocation failed")
				}
			}
		}
		outcome, err := s.PairingOutcome(ctx, op.ClaimID, op.DeviceID)
		if err != nil || outcome.Active || !bytes.Equal(outcome.FinishHash, op.FinishHash) {
			t.Fatal("concurrent cleanup or revoke corrupted outcome")
		}
		if ackRejected {
			var confirmed, verified bool
			if err := s.Pool().QueryRow(ctx, `SELECT host_confirmed,host_confirmation_verified FROM pairing_outcomes WHERE claim_id=$1`, op.ClaimID).Scan(&confirmed, &verified); err != nil || confirmed || verified {
				t.Fatal("rejected acknowledgement became a confirmation")
			}
		}
	}
}

