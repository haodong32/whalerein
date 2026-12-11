package store_test

import (
	"bytes"
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
	"google.golang.org/protobuf/proto"
)

// fixturePairingOperation creates the fenced HELLO and a matching opaque FINISH.
func fixturePairingOperation(t *testing.T, s *store.Store, hash []byte, hostID, deviceID, claimID string, at time.Time, notice *whalereinv1.HostRequest) (store.PairingOperation, *whalereinv1.HostRequest) {
	t.Helper()
	ctx := context.Background()
	deviceGeneration, err := s.DeviceGeneration(ctx, deviceID)
	if err != nil {
		t.Fatal(err)
	}
	hostGeneration, err := s.HostGeneration(ctx, hostID, deviceID)
	if err != nil {
		t.Fatal(err)
	}
	op := store.PairingOperation{ClaimID: claimID, TokenHash: hash, HostID: hostID, DeviceID: deviceID, HelloHash: bytes.Repeat([]byte{1}, 32), HelloResponse: []byte("fixture"), ExpiresAt: at.Add(time.Minute), DeviceGeneration: deviceGeneration, HostGeneration: hostGeneration, FinishHash: bytes.Repeat([]byte{2}, 32)}
	if err := s.SavePairingOperation(ctx, op); err != nil {
		t.Fatal(err)
	}
	pub := bytes.Repeat([]byte{3}, 32)
	pq := testfixture.PQKey(pub)
	op.FinishResponse, _ = proto.Marshal(&whalereinv1.PairingClaimResponse{ClaimId: claimID, HostId: hostID, DeviceId: deviceID, Phase: whalereinv1.PairingPhase_PAIRING_PHASE_FINISH, DevicePublicKey: pub, DevicePqPublicKey: pq, ProtocolVersion: 1})
	if notice == nil {
		notice = &whalereinv1.HostRequest{RequestId: "fixture-" + claimID, HostId: hostID, DeviceId: deviceID, Kind: whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE, ProtocolVersion: 1, ExpiresAtUnixMs: op.ExpiresAt.UnixMilli()}
	}
	if notice.ProtocolVersion == 0 {
		notice.ProtocolVersion = 1
	}
	notice.Body, _ = proto.Marshal(&whalereinv1.PairingClaim{ClaimId: claimID, DeviceId: deviceID, DevicePublicKey: pub, DevicePqPublicKey: pq, Phase: whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT, ExpiresAtUnixMs: notice.ExpiresAtUnixMs})
	return op, notice
}

func fixtureKeyPin(value byte) string {
	key := bytes.Repeat([]byte{value}, 32)
	return identity.Fingerprint(identity.PublicKey(key, testfixture.PQKey(key)))
}

func seedDevice(t *testing.T, s *store.Store, hostID, deviceID string) {
	t.Helper()
	ctx := context.Background()
	if _, err := s.EnsureHost(ctx, hostID); err != nil {
		t.Fatal(err)
	}
	if err := s.CreatePairedDevice(ctx, hostID, deviceID, "fp", []byte("auth-"+deviceID), time.Now().UTC()); err != nil {
		t.Fatal(err)
	}
}

func currentStamp(t *testing.T, s *store.Store, hostID, deviceID string, rawLimit int64) *store.GrantStamp {
	t.Helper()
	grant, err := s.AdmissionGrantFor(context.Background(), hostID, deviceID)
	if err != nil {
		t.Fatal(err)
	}
	return &store.GrantStamp{
		GrantGeneration:            grant.GrantGeneration,
		RevocationGeneration:       grant.RevocationGeneration,
		DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
		ResultLimitBytes:           rawLimit,
	}
}
