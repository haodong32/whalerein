// Package testfixture creates synthetic hybrid proofs for protocol tests.
package testfixture

import (
	"crypto/ed25519"
	"crypto/sha256"

	"github.com/cloudflare/circl/sign/mldsa/mldsa65"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

func PQKey(label []byte) []byte {
	seed := sha256.Sum256(label)
	public, _ := mldsa65.NewKeyFromSeed(&seed)
	return public.Bytes()
}

func PQSignature(label, message []byte) []byte {
	seed := sha256.Sum256(label)
	_, private := mldsa65.NewKeyFromSeed(&seed)
	proof := make([]byte, mldsa65.SignatureSize)
	if err := mldsa65.SignTo(private, message, nil, false, proof); err != nil {
		panic("synthetic ML-DSA signing failed")
	}
	return proof
}

func PublicKey(ed ed25519.PublicKey) []byte {
	return identity.PublicKey(ed, PQKey(ed))
}

func Sign(ed ed25519.PrivateKey, message []byte) []byte {
	return identity.Signature(ed25519.Sign(ed, message), PQSignature(ed.Public().(ed25519.PublicKey), message))
}
