package testfixture

import (
	"crypto/ed25519"
	"crypto/rand"
	"testing"

	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

func TestFixtureCreatesMatchingHybridProof(t *testing.T) {
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	message := []byte("synthetic proof")
	key, proof := PublicKey(public), Sign(private, message)
	if !identity.Verify(key, message, proof) {
		t.Fatal("fixture proof did not verify")
	}
	if identity.Verify(key, []byte("different synthetic proof"), proof) {
		t.Fatal("fixture proof verified a different message")
	}
}
