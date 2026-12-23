package pairing

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// CloudScope is a verified account authorization for one exact Noise exchange.
type CloudScope struct {
	Issuer, Audience, WorkspaceID, RegionID, Revision string
	HostID, DeviceID, OperationID, SessionID          string
	KeyGeneration                                     int64
	HostKey, DeviceKey                                []byte
	ExpiresAt                                         time.Time
}

func (s CloudScope) tokenHash() []byte {
	digest := sha256.Sum256([]byte(strings.Join([]string{
		"whalerein/v1/cloud-pairing", s.Issuer, s.Audience, s.WorkspaceID,
		s.RegionID, s.Revision, s.HostID, s.DeviceID, s.OperationID,
		hex.EncodeToString(s.HostKey), hex.EncodeToString(s.DeviceKey),
	}, "\n")))
	// The database namespace is disjoint from all one-time invitation hashes.
	// The Host receives the untagged hash as its Noise prologue input.
	return append([]byte{store.CloudPairingHashTag}, digest[:]...)
}

func pairingPrologueHash(tokenHash []byte) string {
	if store.IsCloudPairingHash(tokenHash) {
		tokenHash = tokenHash[1:]
	}
	return hex.EncodeToString(tokenHash)
}

// ClaimCloud reuses the invitation proof and activation machinery after the
// external account service verifies the portable authorization independently.
func (s *Service) ClaimCloud(ctx context.Context, request *whalereinv1.PairingClaimRequest, scope CloudScope) (*whalereinv1.PairingClaimResponse, error) {
	if !identifier.ValidHostID(scope.HostID) || !identifier.ValidDeviceID(scope.DeviceID) {
		return nil, ErrInvalidClaim
	}
	if request.GetToken() != "" || request.GetClaimId() != scope.OperationID || request.GetDeviceId() != scope.DeviceID {
		return nil, ErrInvalidClaim
	}
	return s.claim(ctx, request, &scope, false)
}

// prepareCloudClaim records the current authorization's window for every Cloud
// pairing attempt. A retry for the same scope may present a refreshed
// authorization after the earlier one expired, so the stored window follows
// the latest verified authorization; the operation's own expiry still bounds
// the claim and a different scope keeps its separate token row.
func (s *Service) prepareCloudClaim(ctx context.Context, scope *CloudScope, hash []byte, now time.Time) error {
	if err := s.store.UpsertPairingToken(ctx, hash, scope.HostID, scope.ExpiresAt, now); err != nil {
		return ErrInternal
	}
	return nil
}

func (scope *CloudScope) matchesHost(key []byte) bool {
	return scope == nil || bytes.Equal(scope.HostKey, key)
}

func (scope *CloudScope) matchesDevice(key []byte) bool {
	return scope == nil || bytes.Equal(scope.DeviceKey, key)
}
