// Package identity defines the v1 public key and proof encodings shared by
// Access and the external account control plane.
package identity

import (
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/hex"
	"fmt"

	"github.com/cloudflare/circl/sign/mldsa/mldsa65"
)

const (
	PublicKeySize   = ed25519.PublicKeySize + mldsa65.PublicKeySize
	SignatureSize   = ed25519.SignatureSize + mldsa65.SignatureSize
	PQPublicKeySize = mldsa65.PublicKeySize
)

// PublicKey joins component keys in their canonical wire order.
func PublicKey(classical, pq []byte) []byte {
	if len(classical) != ed25519.PublicKeySize || len(pq) != mldsa65.PublicKeySize {
		return nil
	}
	key := make([]byte, 0, PublicKeySize)
	key = append(key, classical...)
	return append(key, pq...)
}

// Signature joins separately transmitted signatures after checking their lengths.
func Signature(classical, pq []byte) []byte {
	if len(classical) != ed25519.SignatureSize || len(pq) != mldsa65.SignatureSize {
		return nil
	}
	signature := make([]byte, 0, SignatureSize)
	signature = append(signature, classical...)
	return append(signature, pq...)
}

// Fingerprint binds both components of one length-validated identity.
func Fingerprint(key []byte) string {
	if len(key) != PublicKeySize {
		return ""
	}
	digest := sha256.New()
	_, _ = digest.Write([]byte("whalerein/fingerprint/v1"))
	_, _ = digest.Write(key)
	return hex.EncodeToString(digest.Sum(nil))
}

// Verify requires both signatures over the same canonical bytes.
func Verify(key, message, signature []byte) bool {
	if len(key) != PublicKeySize || len(signature) != SignatureSize {
		return false
	}
	if !ed25519.Verify(key[:ed25519.PublicKeySize], message, signature[:ed25519.SignatureSize]) {
		return false
	}
	var pq mldsa65.PublicKey
	pq.Unpack((*[mldsa65.PublicKeySize]byte)(key[ed25519.PublicKeySize:]))
	return mldsa65.Verify(&pq, message, nil, signature[ed25519.SignatureSize:])
}

// Split returns the two public key components of a packed identity.
func Split(key []byte) (classical, pq []byte) {
	if len(key) != PublicKeySize {
		return nil, nil
	}
	return key[:ed25519.PublicKeySize], key[ed25519.PublicKeySize:]
}

// DeviceSessionProof binds a fresh challenge to its Device and credential.
func DeviceSessionProof(challengeID, deviceID string, nonce, credentialDigest []byte) []byte {
	return []byte(fmt.Sprintf("whalerein/v1/device-session|%s|%s|%x|%x",
		challengeID, deviceID, nonce, credentialDigest))
}
