package pairing

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

// crashConfirmStore loses one durable Host-confirmation write, modelling an
// Access restart between the committed pairing outcome and its confirmation.
type crashConfirmStore struct {
	*fakeStore
	failures int
}

func (s *crashConfirmStore) ConfirmPairingHost(ctx context.Context, claimID, hostID, deviceID, requestID, grantID string, at time.Time) (bool, error) {
	if s.failures > 0 {
		s.failures--
		return false, errors.New("injected confirmation failure")
	}
	return s.fakeStore.ConfirmPairingHost(ctx, claimID, hostID, deviceID, requestID, grantID, at)
}

// restartedService builds a fresh Service over the given durable store, as a
// new Access process would after a restart.
func restartedService(t *testing.T, f *fixture, store Store) *Service {
	t.Helper()
	service, err := New(Dependencies{
		Store: store, Policy: f.policy, Transport: f.transport, Presence: f.presence,
		Config: f.service.cfg,
		Now:    func() time.Time { return f.now },
		Random: bytes.NewReader(bytes.Repeat([]byte{9}, 1024)),
	})
	if err != nil {
		t.Fatalf("restart service: %v", err)
	}
	return service
}

// A FINISH that committed durably but lost the Host confirmation write must,
// after an Access restart, converge on the same committed pairing from the
// retained operation/outcome/evidence: same grant, one policy application, no
// duplicate durable commit and no second token use.
func TestFinishReplayAfterRestartConvergesWhenHostConfirmationWasLost(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	_, token := f.invite(t)
	if _, err := f.service.Claim(ctx, helloRequest(token, "crash", "d1")); err != nil {
		t.Fatalf("hello: %v", err)
	}
	finish := finishRequest(token, "crash", "d1")

	// First process: CommitPairing succeeds durably, then the confirmation
	// write fails (crash/lost response). The standalone approval path answers
	// approved-pending-commit instead of leaking an infrastructure error.
	crashing := &crashConfirmStore{fakeStore: f.store, failures: 1}
	first := restartedService(t, f, crashing)
	firstReply, err := first.Claim(ctx, finish)
	if err != nil {
		t.Fatalf("first finish after lost confirmation = %v", err)
	}
	if firstReply.GetStatus() != whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_APPROVED_PENDING_COMMIT {
		t.Fatalf("first finish status = %v, want approved-pending-commit", firstReply.GetStatus())
	}
	if _, ok := f.store.devices["d1"]; !ok {
		t.Fatal("durable committed device missing after the lost confirmation")
	}

	// Restart: the same FINISH replay must finish the durable pairing.
	restarted := restartedService(t, f, f.store)
	again, err := restarted.Claim(ctx, finish)
	if err != nil {
		t.Fatalf("replay after restart = %v", err)
	}
	if again.GetStatus() != whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_COMMITTED {
		t.Fatalf("replay status = %v, want committed", again.GetStatus())
	}
	if again.GetGrantId() != "grant_fixture" {
		t.Fatalf("replay grant = %q, want the durable grant_fixture", again.GetGrantId())
	}
	if again.GetDeviceToken() != finish.GetDeviceToken() {
		t.Fatal("replay did not return the submitted device credential")
	}
	if len(f.policy.calls) != 1 || f.policy.calls[0] != "h1|d1" {
		t.Fatalf("policy applications = %v, want exactly one h1|d1", f.policy.calls)
	}
	// Exactly two COMMIT publications: the first attempt and the replay. A
	// third would mean the replay created a second durable commit.
	commits := 0
	for _, req := range f.transport.requests {
		var claim whalereinv1.PairingClaim
		if req.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE ||
			proto.Unmarshal(req.GetBody(), &claim) != nil ||
			claim.GetPhase() != whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT {
			continue
		}
		commits++
	}
	if commits != 2 {
		t.Fatalf("COMMIT publications = %d, want 2 (first attempt + replay)", commits)
	}
	// The durable commit consumed the one-time invitation exactly once.
	if len(f.store.used) != 1 {
		t.Fatalf("consumed pairing tokens = %d, want 1", len(f.store.used))
	}
}
