package pairing

import (
	"context"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestPairingRejectsPathUnsafeRoutingIdentifiers(t *testing.T) {
	ctx := context.Background()
	for _, hostID := range []string{".", "..", `a\b`} {
		f := newFixture(t)
		f.store.hosts[hostID] = store.Host{HostID: hostID}
		if _, err := f.service.CreateInvitation(ctx, hostID); !errors.Is(err, ErrInvalidClaim) {
			t.Fatalf("path-unsafe Host id %q accepted by CreateInvitation: %v", hostID, err)
		}
	}
	for _, deviceID := range []string{".", "..", `a\b`} {
		f := newFixture(t)
		_, token := f.invite(t)
		if _, err := f.service.Claim(ctx, helloRequest(token, "claim-unsafe", deviceID)); !errors.Is(err, ErrInvalidClaim) {
			t.Fatalf("path-unsafe Device id %q accepted by Claim: %v", deviceID, err)
		}
	}
}

func TestPairingStillAcceptsEncodedPunctuationAndDottedRoutingIdentifiers(t *testing.T) {
	ctx := context.Background()
	for _, hostID := range []string{"studio.mac", "team?mac", "team%20mac", "team&mac", "team;mac"} {
		f := newFixture(t)
		f.store.hosts[hostID] = store.Host{HostID: hostID}
		if _, err := f.service.CreateInvitation(ctx, hostID); err != nil {
			t.Fatalf("valid Host id %q rejected by CreateInvitation: %v", hostID, err)
		}
	}
	for _, deviceID := range []string{"studio.mac", "dev?1", "dev%201", "dev&1", "dev;1"} {
		f := newFixture(t)
		_, token := f.invite(t)
		if _, err := f.service.Claim(ctx, helloRequest(token, "claim-valid", deviceID)); err != nil {
			t.Fatalf("valid Device id %q rejected by Claim: %v", deviceID, err)
		}
	}
}
