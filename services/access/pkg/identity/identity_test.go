package identity

import (
	"bytes"
	"crypto/ed25519"
	"crypto/hkdf"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"testing"

	"github.com/cloudflare/circl/sign/mldsa/mldsa65"
)

func TestPQV1ProofVector(t *testing.T) {
	var vector struct {
		Seed            byte   `json:"host_fixture_seed_byte"`
		LocalSealDigest string `json:"local_seal_key_sha256"`
		EdKey           string `json:"ed25519_public_key"`
		PQKey           string `json:"ml_dsa65_public_key"`
		EdSignature     string `json:"ed25519_signature"`
		PQSignature     string `json:"ml_dsa65_signature"`
		Fingerprint     string `json:"host_fingerprint"`
		ControlProof    string `json:"control_proof"`
	}
	input, err := os.ReadFile("../../../../proto/v1/pq_v1_vectors.json")
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(input, &vector); err != nil {
		t.Fatal(err)
	}
	decode := func(value string) []byte {
		t.Helper()
		bytes, err := hex.DecodeString(value)
		if err != nil {
			t.Fatal(err)
		}
		return bytes
	}
	ed, pq := decode(vector.EdKey), decode(vector.PQKey)
	seed := bytes.Repeat([]byte{vector.Seed}, 32)
	defer clear(seed)
	derive := func(domain string) []byte {
		t.Helper()
		derived, err := hkdf.Key(sha256.New, seed, []byte("whalerein/identity/v1"), domain, 32)
		if err != nil {
			t.Fatal(err)
		}
		return derived
	}
	edSeed := derive("whalerein/id/ed25519/v1")
	defer clear(edSeed)
	edSigning := ed25519.NewKeyFromSeed(edSeed)
	defer clear(edSigning)
	pqSeed := derive("whalerein/id/mldsa65/v1")
	defer clear(pqSeed)
	pqPublic, _ := mldsa65.NewKeyFromSeed((*[32]byte)(pqSeed))
	seal := derive("whalerein/id/local-seal/v1")
	defer clear(seal)
	digest := sha256.Sum256(seal)
	if !bytes.Equal(edSigning.Public().(ed25519.PublicKey), ed) ||
		!bytes.Equal(pqPublic.Bytes(), pq) || !bytes.Equal(digest[:], decode(vector.LocalSealDigest)) {
		t.Fatal("Go hybrid identity derivation differs from the Rust fixture")
	}

	edSig, pqSig := decode(vector.EdSignature), decode(vector.PQSignature)
	key, proof := PublicKey(ed, pq), Signature(edSig, pqSig)
	edPart, pqPart := Split(key)
	if !bytes.Equal(edPart, ed) || !bytes.Equal(pqPart, pq) {
		t.Fatal("identity key components changed")
	}
	if edPart, pqPart := Split(ed); edPart != nil || pqPart != nil {
		t.Fatal("split accepted an incomplete identity")
	}
	if got := DeviceSessionProof("challenge", "device", []byte{1}, []byte{2}); string(got) != "whalerein/v1/device-session|challenge|device|01|02" {
		t.Fatal("Device Session proof encoding differs")
	}
	if Fingerprint(key) != vector.Fingerprint || !Verify(key, []byte(vector.ControlProof), proof) {
		t.Fatal("hybrid proof or fingerprint disagrees with the Rust v1 vector")
	}
	if PublicKey(nil, pq) != nil || PublicKey(ed, nil) != nil || Fingerprint(ed) != "" {
		t.Fatal("accepted an incomplete identity")
	}
	if Signature(nil, pqSig) != nil || Signature(edSig, nil) != nil || Verify(key, []byte(vector.ControlProof), edSig) {
		t.Fatal("accepted a one-signature proof")
	}
	for _, component := range []int{0, len(edSig)} {
		tampered := append([]byte(nil), proof...)
		tampered[component] ^= 1
		if Verify(key, []byte(vector.ControlProof), tampered) {
			t.Fatal("accepted a modified signature component")
		}
	}
	if Verify(key, []byte("different fixture"), proof) {
		t.Fatal("accepted a modified proof body")
	}
}
