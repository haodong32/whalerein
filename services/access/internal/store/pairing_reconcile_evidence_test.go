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
)

// A committed pairing's Host acknowledgement lives in pairing_evidence, not in
// a generic requests row. Retention must promote that evidence-backed outcome
// before deleting its evidence, so a timely acknowledgement is not stranded
// until the Device happens to poll the outcome again.
func TestPairingRetentionPromotesTimelyEvidenceWithoutARequestRow(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	enrollCloudHost(t, s, "workspace", "host-evidence", "1", "enroll-evidence", now)
	_, requestID := commitEvidencePairing(t, s, ctx, "workspace", "host-evidence", "device-evidence", "1", "claim-evidence", 0x0e, now)
	if count, err := s.CountRequests(ctx); err != nil || count != 0 {
		t.Fatalf("pairing commit unexpectedly created a requests row: count=%d err=%v", count, err)
	}
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: requestID, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, "device-evidence", "grant_evidence"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply timely Host acknowledgement = %v, err=%v", applied, err)
	}

	cutoff := now.Add(time.Hour)
	if _, err := s.DeleteExpiredPairingTokens(ctx, cutoff); err != nil {
		t.Fatalf("pairing retention: %v", err)
	}
	if _, err := s.PairingEvidence(ctx, requestID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("timely evidence-backed outcome was not promoted and drained: evidence err=%v", err)
	}
	outcome, err := s.PairingOutcome(ctx, "claim-evidence", "device-evidence")
	if err != nil || !outcome.Active || !outcome.HostConfirmed || outcome.GrantID != "grant_evidence" {
		t.Fatalf("promoted outcome = active:%v confirmed:%v grant:%q err=%v", outcome.Active, outcome.HostConfirmed, outcome.GrantID, err)
	}
}

// A timely Host acknowledgement cannot confirm a grant that was revoked before
// confirmation was recorded. Retention must not keep that evidence forever,
// and cleanup promotion must not record a false confirmation either.
func TestPairingRetentionDrainsTimelyEvidenceForAnInactiveGrant(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	enrollCloudHost(t, s, "workspace", "host-revoked-evidence", "1", "enroll-revoked-evidence", now)
	_, requestID := commitEvidencePairing(t, s, ctx, "workspace", "host-revoked-evidence", "device-revoked-evidence", "1", "claim-revoked-evidence", 0x0f, now)
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: requestID, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, "device-revoked-evidence", "grant_revoked"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply timely Host acknowledgement = %v, err=%v", applied, err)
	}
	if err := s.RevokeGrant(ctx, "host-revoked-evidence", "device-revoked-evidence", now.Add(2*time.Second)); err != nil {
		t.Fatalf("revoke grant: %v", err)
	}

	cutoff := now.Add(time.Hour)
	if _, err := s.DeleteExpiredPairingTokens(ctx, cutoff); err != nil {
		t.Fatalf("pairing retention: %v", err)
	}
	if _, err := s.PairingEvidence(ctx, requestID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("evidence for a revoked grant survived retention: err=%v", err)
	}
	outcome, err := s.PairingOutcome(ctx, "claim-revoked-evidence", "device-revoked-evidence")
	if err != nil || outcome.Active || outcome.HostConfirmed {
		t.Fatalf("revoked outcome = active:%v confirmed:%v err=%v, want inactive and unconfirmed", outcome.Active, outcome.HostConfirmed, err)
	}
}

// A session-bound pairing whose App session ended before confirmation can never
// record the Host proof: the session_pairing_activation trigger refuses the
// flags update and the status endpoint reports terminal. Retention must drain
// that timely evidence instead of keeping it forever while reconciliation
// retries a confirmation that cannot succeed.
func TestPairingRetentionDrainsTimelyEvidenceForATerminalSession(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-terminal-session", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-terminal-session", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-terminal", now)
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{0x31}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := boundCloudOperation(t, s, hash, workspace, host, device, "1", "claim-terminal", session.ID, generationFenceAuthority, now)
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	if committed, err := s.CommitPairing(scoped, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{0x32}, 32), now, notice, &op); err != nil || !committed {
		t.Fatalf("commit session pairing = %v, err=%v", committed, err)
	}
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: notice.RequestId, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, device, "grant_terminal_session"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply timely Host acknowledgement = %v, err=%v", applied, err)
	}
	// The App session ends before any confirmation observation.
	if err := s.RevokeDeviceSession(ctx, session.ID, 2); err != nil {
		t.Fatalf("revoke App session: %v", err)
	}

	cutoff := now.Add(2 * time.Hour)
	if _, err := s.DeleteExpiredPairingTokens(ctx, cutoff); err != nil {
		t.Fatalf("pairing retention: %v", err)
	}
	if _, err := s.PairingEvidence(ctx, notice.RequestId); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("timely evidence for a terminal session survived retention: err=%v", err)
	}
	outcome, err := s.PairingOutcome(scoped, "claim-terminal", device)
	if err != nil || outcome.HostConfirmed {
		t.Fatalf("terminal-session outcome = confirmed:%v err=%v, want unconfirmed", outcome.HostConfirmed, err)
	}
	pairing, err := s.DeviceSessionPairingOutcome(scoped, session, host, "claim-terminal")
	if err != nil || pairing.State != "terminal" {
		t.Fatalf("terminal-session pairing = %+v err=%v, want terminal", pairing, err)
	}
}

// Positive control: while the App session can still satisfy the activation
// trigger, retention promotes the timely acknowledgement and then drains the
// evidence; the pairing becomes ready, not terminal.
func TestPairingRetentionPromotesTimelyEvidenceForAnActiveSession(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-active-session", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-active-session", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-active", now)
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{0x33}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := boundCloudOperation(t, s, hash, workspace, host, device, "1", "claim-active", session.ID, generationFenceAuthority, now)
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	if committed, err := s.CommitPairing(scoped, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{0x34}, 32), now, notice, &op); err != nil || !committed {
		t.Fatalf("commit session pairing = %v, err=%v", committed, err)
	}
	if applied, err := s.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: notice.RequestId, Status: whalereinv1.OnlineStatus_succeeded,
		Result: mustPairingClaimResult(t, device, "grant_active_session"),
		At:     now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply timely Host acknowledgement = %v, err=%v", applied, err)
	}

	cutoff := now.Add(2 * time.Hour)
	if _, err := s.DeleteExpiredPairingTokens(ctx, cutoff); err != nil {
		t.Fatalf("pairing retention: %v", err)
	}
	if _, err := s.PairingEvidence(ctx, notice.RequestId); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("promoted session evidence survived retention: err=%v", err)
	}
	outcome, err := s.PairingOutcome(scoped, "claim-active", device)
	if err != nil || !outcome.Active || !outcome.HostConfirmed || outcome.GrantID != "grant_active_session" {
		t.Fatalf("active-session outcome = active:%v confirmed:%v grant:%q err=%v", outcome.Active, outcome.HostConfirmed, outcome.GrantID, err)
	}
	pairing, err := s.DeviceSessionPairingOutcome(scoped, session, host, "claim-active")
	if err != nil || pairing.State != "ready" || pairing.GrantID != "grant_active_session" {
		t.Fatalf("active-session pairing = %+v err=%v, want ready with grant", pairing, err)
	}
}
