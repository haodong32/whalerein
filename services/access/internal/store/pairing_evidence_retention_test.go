package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"google.golang.org/protobuf/proto"
)

// commitEvidencePairing commits one sessionless Cloud pairing and returns its
// operation and evidence request id. Each call uses its own transport
// credential hash so independent Hosts never collide in device_credentials.
func commitEvidencePairing(t *testing.T, s *store.Store, ctx context.Context, workspace, host, device, revision, claimID string, auth byte, at time.Time) (store.PairingOperation, string) {
	t.Helper()
	digest := sha256.Sum256([]byte(claimID))
	hash := append([]byte{store.CloudPairingHashTag}, digest[:]...)
	if err := s.CreatePairingToken(ctx, hash, host, at.Add(time.Hour), at); err != nil {
		t.Fatalf("create token %s: %v", claimID, err)
	}
	op, notice := fixturePairingOperation(t, s, hash, host, device, claimID, at, nil)
	op.CloudWorkspaceID, op.CloudEnrollmentRevision = workspace, revision
	op.CloudAuthorizationExpiry = at.Add(time.Hour)
	committed, err := s.CommitPairing(ctx, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{auth}, 32), at, notice, &op)
	if err != nil || !committed {
		t.Fatalf("commit %s = %v, err=%v", claimID, committed, err)
	}
	return op, notice.RequestId
}

// Pairing COMMIT evidence has a finite retention lifecycle: once the evidence
// deadline passed, rows whose outcome already records both proof flags, and
// rows with no timely Host acknowledgement left to recover, are removed by the
// normal pairing retention pass. A row with a timely acknowledgement whose
// outcome is not yet verified is promoted from that evidence first (by
// PairingOutcome or by retention reconciliation), so it can then be drained.
func TestPairingEvidenceRetentionRemovesCompletedRowsAndKeepsRecoveryCandidates(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace = "workspace"

	// 1. Fully confirmed pairing: both proof flags are durable.
	enrollCloudHost(t, s, workspace, "host-confirmed", "1", "enroll-confirmed", now)
	opConfirmed, reqConfirmed := commitEvidencePairing(t, s, ctx, workspace, "host-confirmed", "device-confirmed", "1", "claim-confirmed", 0x0a, now)
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: reqConfirmed, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, "device-confirmed", "grant_confirmed"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply confirmed ACK = %v, err=%v", applied, err)
	}
	if confirmed, err := s.ConfirmPairingHost(ctx, opConfirmed.ClaimID, "host-confirmed", "device-confirmed", reqConfirmed, "grant_confirmed", now.Add(2*time.Second)); err != nil || !confirmed {
		t.Fatalf("confirm = %v, err=%v", confirmed, err)
	}

	// 2. Committed pairing the Host never acknowledged: no recovery possible
	// once the evidence deadline passed.
	enrollCloudHost(t, s, workspace, "host-received", "1", "enroll-received", now)
	_, reqReceived := commitEvidencePairing(t, s, ctx, workspace, "host-received", "device-received", "1", "claim-received", 0x0b, now)

	// 3. Timely Host acknowledgement recorded before the evidence deadline but
	// confirmation not yet persisted (crash / lost response after ACK).
	enrollCloudHost(t, s, workspace, "host-recoverable", "1", "enroll-recoverable", now)
	_, reqRecoverable := commitEvidencePairing(t, s, ctx, workspace, "host-recoverable", "device-recoverable", "1", "claim-recoverable", 0x0c, now)
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: reqRecoverable, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, "device-recoverable", "grant_fixture"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply timely acknowledgement = %v, err=%v", applied, err)
	}

	// 4. Evidence whose deadline has not passed yet stays untouched.
	enrollCloudHost(t, s, workspace, "host-fresh", "1", "enroll-fresh", now.Add(2*time.Hour))
	_, reqFresh := commitEvidencePairing(t, s, ctx, workspace, "host-fresh", "device-fresh", "1", "claim-fresh", 0x0d, now.Add(2*time.Hour))

	// 5. A timely acknowledgement can also be recovered directly by observing
	// the outcome while its evidence is still retained.
	enrollCloudHost(t, s, workspace, "host-lazy", "1", "enroll-lazy", now)
	_, reqLazy := commitEvidencePairing(t, s, ctx, workspace, "host-lazy", "device-lazy", "1", "claim-lazy", 0x0e, now)
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: reqLazy, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, "device-lazy", "grant_lazy"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply lazy acknowledgement = %v, err=%v", applied, err)
	}
	lazy, err := s.PairingOutcome(ctx, "claim-lazy", "device-lazy")
	if err != nil || !lazy.Active || !lazy.HostConfirmed || lazy.GrantID != "grant_lazy" {
		t.Fatalf("lazy recovery = active:%v confirmed:%v grant:%q err=%v",
			lazy.Active, lazy.HostConfirmed, lazy.GrantID, err)
	}

	cutoff := now.Add(time.Hour)
	if _, err := s.DeleteExpiredPairingTokens(ctx, cutoff); err != nil {
		t.Fatalf("pairing retention: %v", err)
	}

	// Confirmed and unrecoverable rows are gone; their durable outcomes remain.
	for _, tc := range []struct {
		host, device, claim, request string
		confirmed                    bool
	}{
		{"host-confirmed", "device-confirmed", "claim-confirmed", reqConfirmed, true},
		{"host-received", "device-received", "claim-received", reqReceived, false},
	} {
		if _, err := s.PairingEvidence(ctx, tc.request); !errors.Is(err, store.ErrNotFound) {
			t.Fatalf("%s evidence after retention: err=%v, want ErrNotFound", tc.claim, err)
		}
		outcome, err := s.PairingOutcome(ctx, tc.claim, tc.device)
		if err != nil {
			t.Fatalf("%s outcome after retention: %v", tc.claim, err)
		}
		if !outcome.Active || outcome.HostConfirmed != tc.confirmed {
			t.Fatalf("%s outcome after retention = active=%v confirmed=%v, want active=%v confirmed=%v",
				tc.claim, outcome.Active, outcome.HostConfirmed, true, tc.confirmed)
		}
	}

	// A timely acknowledgement whose grant is still active is promoted by
	// retention itself before its evidence is drained, so the Device does not
	// need to poll again to recover the proof.
	if _, err := s.PairingEvidence(ctx, reqRecoverable); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("retention-promoted evidence was not drained: err=%v", err)
	}
	outcome, err := s.PairingOutcome(ctx, "claim-recoverable", "device-recoverable")
	if err != nil || !outcome.Active || !outcome.HostConfirmed || outcome.GrantID != "grant_fixture" {
		t.Fatalf("retention-promoted outcome = active:%v confirmed:%v grant:%q err=%v",
			outcome.Active, outcome.HostConfirmed, outcome.GrantID, err)
	}
	// The directly recovered row's now-redundant evidence is drained too.
	if _, err := s.PairingEvidence(ctx, reqLazy); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("lazily recovered evidence after retention: err=%v, want ErrNotFound", err)
	}

	// Unexpired evidence is untouched, including its bodies.
	fresh, err := s.PairingEvidence(ctx, reqFresh)
	if err != nil {
		t.Fatalf("fresh evidence was deleted: %v", err)
	}
	if fresh.HostID != "host-fresh" || len(fresh.Notice) == 0 || len(fresh.Result) != 0 {
		t.Fatalf("fresh evidence = host %q notice %d bytes result %d bytes, want host-fresh notice retained",
			fresh.HostID, len(fresh.Notice), len(fresh.Result))
	}
}

func mustPairingClaimResult(t *testing.T, deviceID, grantID string) []byte {
	t.Helper()
	body, err := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: deviceID, GrantId: grantID})
	if err != nil {
		t.Fatal(err)
	}
	return body
}
