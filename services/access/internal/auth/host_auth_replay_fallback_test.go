package auth

import (
	"context"
	"crypto/ed25519"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

// The process-local replay fallback must key by the signature digest exactly
// like the durable guard (store/host_signature_replay.go keys by
// signature_hash), not by the values the signature was made over. Two distinct
// valid proofs can share host, device and signed-at millisecond: a Host
// revoking two different grants in one batch signs different grant ids at the
// same instant. The second must not be mistaken for a replay of the first,
// while an exact replay of the same signature stays rejected.
func TestReplayFallbackKeysBySignatureDigest(t *testing.T) {
	ctx := context.Background()
	service, data, _, _ := newService(t)
	public, private, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	data.hosts["host"] = store.Host{HostID: "host"}
	if err := service.RememberHostAuthorizationKey(ctx, "host", testfixture.PublicKey(public)); err != nil {
		t.Fatal(err)
	}
	if _, durable := service.store.(HostSignatureReplayStore); durable {
		t.Fatal("this test must exercise the in-memory fallback guard")
	}
	signedAt := service.now().UnixMilli()
	makeProof := func(grantID string) HostProof {
		proof := HostProof{
			Purpose:         HostAuthRevoke,
			HostID:          "host",
			DeviceID:        "device",
			GrantID:         grantID,
			GrantGeneration: 1,
			SignedAtUnixMs:  signedAt,
		}
		proof.Signature = testfixture.Sign(private, hostGrantRevocationMessage(proof))
		return proof
	}
	first := makeProof("grant-1")
	second := makeProof("grant-2")

	if err := service.AuthenticateHostRequest(ctx, first); err != nil {
		t.Fatalf("first distinct proof: %v", err)
	}
	if err := service.AuthenticateHostRequest(ctx, second); err != nil {
		t.Fatalf("second distinct proof sharing the millisecond was rejected as a replay: %v", err)
	}
	if err := service.AuthenticateHostRequest(ctx, first); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("exact replay = %v, want ErrUnauthorized", err)
	}
}
