package pairing

import (
	"context"
	"errors"
	"testing"
)

type legacyOnlyStore struct{}

func (legacyOnlyStore) PublishDuringDeviceSession(context.Context, string, func() error) error {
	return nil
}

type evidenceOnlyStore struct{ called int }

func (s *evidenceOnlyStore) PublishDuringPairingEvidence(_ context.Context, _ string, publish func() error) error {
	s.called++
	return publish()
}

// A store that only implements the command fence must fail closed for a
// managed pairing claim: pairing commits live in pairing_evidence, so routing
// them through the command fence would publish without a session check.
func TestPublishManagedPairingRequiresTheEvidenceFence(t *testing.T) {
	err := publishManagedPairing(context.Background(), legacyOnlyStore{}, "request", func() error { return nil })
	if !errors.Is(err, ErrInternal) {
		t.Fatalf("legacy fence error = %v, want ErrInternal", err)
	}
}

func TestPublishManagedPairingUsesTheEvidenceFence(t *testing.T) {
	store := &evidenceOnlyStore{}
	published := 0
	if err := publishManagedPairing(context.Background(), store, "request", func() error {
		published++
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if store.called != 1 || published != 1 {
		t.Fatalf("evidence fence called=%d published=%d", store.called, published)
	}
}
