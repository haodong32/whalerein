package identity

import (
	"bytes"
	"crypto/ecdh"
	"crypto/hkdf"
	"crypto/mlkem"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"os"
	"testing"

	"golang.org/x/crypto/chacha20poly1305"
)

func TestPQV1TranscriptVector(t *testing.T) {
	raw, err := os.ReadFile("../../../../proto/v1/pq_v1_vectors.json")
	if err != nil {
		t.Fatal(err)
	}
	var vector struct {
		Prologue        string `json:"prologue"`
		Msg1            string `json:"msg1"`
		Msg2            string `json:"msg2"`
		Msg3            string `json:"msg3"`
		Hash            string `json:"handshake_hash"`
		RequestAAD      string `json:"request_aad"`
		Nonce           string `json:"nonce"`
		Request         string `json:"request_ciphertext"`
		Response        string `json:"response_ciphertext"`
		EventAAD        string `json:"event_aad"`
		EventNonce      string `json:"event_nonce"`
		EventCiphertext string `json:"event_ciphertext"`

		Seed byte `json:"initiator_fixture_seed_byte"`
	}
	if err := json.Unmarshal(raw, &vector); err != nil {
		t.Fatal(err)
	}
	decode := func(input string) []byte {
		t.Helper()
		result, err := hex.DecodeString(input)
		if err != nil {
			t.Fatal(err)
		}
		return result
	}

	ephemeral, err := hkdf.Extract(sha256.New, bytes.Repeat([]byte{vector.Seed}, 32), []byte("whalerein/v1/ephemeral"))
	if err != nil {
		t.Fatal(err)
	}
	defer clear(ephemeral)
	expand := func(prk []byte, label string, length int) []byte {
		t.Helper()
		key, err := hkdf.Expand(sha256.New, prk, label, length)
		if err != nil {
			t.Fatal(err)
		}
		return key
	}
	seed := expand(ephemeral, "whalerein/v1/ephemeral/x25519", 32)
	defer clear(seed)
	secret, err := ecdh.X25519().NewPrivateKey(seed)
	if err != nil {
		t.Fatal(err)
	}
	kemSeed := expand(ephemeral, "whalerein/v1/ephemeral/mlkem768", 64)
	defer clear(kemSeed)
	kem, err := mlkem.NewDecapsulationKey768(kemSeed)
	if err != nil {
		t.Fatal(err)
	}
	first, second, third := decode(vector.Msg1), decode(vector.Msg2), decode(vector.Msg3)
	const dhPublicSize = 32
	firstPrefix := dhPublicSize + mlkem.EncapsulationKeySize768
	secondPrefix := dhPublicSize + mlkem.CiphertextSize768
	if len(first) < firstPrefix || len(second) < secondPrefix || len(third) == 0 ||
		!bytes.Equal(first[:dhPublicSize], secret.PublicKey().Bytes()) ||
		!bytes.Equal(first[dhPublicSize:firstPrefix], kem.EncapsulationKey().Bytes()) {
		t.Fatal("fixture key exchange fields differ from the Go derivation")
	}

	hash := sha256.Sum256([]byte("WhaleRein_SIGMA_I_X25519_MLKEM768_Ed25519_MLDSA65_ChaChaPoly_SHA256"))
	mix := func(field []byte) {
		next := sha256.New()
		next.Write(hash[:])
		next.Write(binary.BigEndian.AppendUint32(nil, uint32(len(field))))
		next.Write(field)
		next.Sum(hash[:0])
	}
	for _, field := range [][]byte{
		[]byte(vector.Prologue), first[:dhPublicSize], first[dhPublicSize:firstPrefix], first[firstPrefix:],
		second[:dhPublicSize], second[dhPublicSize:secondPrefix],
	} {
		mix(field)
	}

	responder, err := ecdh.X25519().NewPublicKey(second[:dhPublicSize])
	if err != nil {
		t.Fatal(err)
	}
	dh, err := secret.ECDH(responder)
	if err != nil {
		t.Fatal(err)
	}
	defer clear(dh)
	pq, err := kem.Decapsulate(second[dhPublicSize:secondPrefix])
	if err != nil {
		t.Fatal(err)
	}
	defer clear(pq)
	combined := append(dh, pq...)
	defer clear(combined)
	prk, err := hkdf.Extract(sha256.New, combined, hash[:])
	if err != nil {
		t.Fatal(err)
	}
	defer clear(prk)

	open := func(key, nonce, cipher, aad []byte) []byte {
		t.Helper()
		aead, err := chacha20poly1305.New(key)
		if err != nil {
			t.Fatal(err)
		}
		plaintext, err := aead.Open(nil, nonce, cipher, aad)
		if err != nil {
			t.Fatal("fixture decryption failed")
		}
		return plaintext
	}
	for _, step := range []struct {
		keyLabel, proofLabel, payload string
		cipher                        []byte
	}{
		{"whalerein/v1/hs/r2i", "whalerein/v1/sig/responder", "AC-04.ready", second[secondPrefix:]},
		{"whalerein/v1/hs/i2r", "whalerein/v1/sig/initiator", "AC-04.finish", third},
	} {
		key := expand(prk, step.keyLabel, 32)
		pt := open(key, make([]byte, 12), step.cipher, hash[:])
		clear(key)
		start := PublicKeySize + SignatureSize
		if len(pt) < start {
			t.Fatal("invalid authenticated payload")
		}
		pk, proof, payload := pt[:PublicKeySize], pt[PublicKeySize:start], pt[start:]
		signed := append([]byte(step.proofLabel), hash[:]...)
		signed = append(signed, pk...)
		signed = binary.BigEndian.AppendUint32(signed, uint32(len(payload)))
		signed = append(signed, payload...)
		if !Verify(pk, signed, proof) || !bytes.Equal(payload, []byte(step.payload)) {
			t.Fatal("Go verifier rejected the hybrid transcript signature")
		}
		mix(step.cipher)
	}
	if !bytes.Equal(hash[:], decode(vector.Hash)) {
		t.Fatal("final transcript hash differs")
	}

	traffic := expand(prk, "whalerein/v1/split"+string(hash[:]), 64)
	defer clear(traffic)
	nonce := decode(vector.Nonce)
	if !bytes.Equal(nonce, make([]byte, 12)) {
		t.Fatal("first record must use the zero counter")
	}
	for direction, cipher := range []string{vector.Request, vector.Response} {
		if !bytes.Equal(open(traffic[direction*32:(direction+1)*32], nonce, decode(cipher), []byte(vector.RequestAAD)), []byte("AC-09")) {
			t.Fatal("traffic key expansion or record framing differs")
		}
	}

	eventNonce := decode(vector.EventNonce)
	if len(eventNonce) != 12 || binary.BigEndian.Uint64(eventNonce[4:]) != 1 ||
		!bytes.Equal(open(traffic[32:], eventNonce, decode(vector.EventCiphertext), []byte(vector.EventAAD)), []byte("AC-09")) {
		t.Fatal("event framing differs from the shared Host-to-Device counter")
	}
}
