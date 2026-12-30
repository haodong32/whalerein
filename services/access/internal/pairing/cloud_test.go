package pairing

import (
	"bytes"
	"context"
	"encoding/base64"
	"errors"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

func TestCloudPairingSeparatesInvitationTokensAndRequiresAnExactReplay(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	scope := CloudScope{
		Issuer: "issuer", Audience: "https://regional.fixture.test", RegionID: "region",
		WorkspaceID: "workspace", Revision: "revision", HostID: "h1", DeviceID: "device", OperationID: "operation",
		HostKey: identity.PublicKey(testHostEd, testHostPQ), DeviceKey: identity.PublicKey(testDeviceEd, testDevicePQ), ExpiresAt: f.now.Add(time.Hour),
	}
	hello := &whalereinv1.PairingClaimRequest{ClaimId: scope.OperationID, DeviceId: scope.DeviceID,
		HandshakeMessage: []byte("initial-proof"), Phase: whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, ProtocolVersion: 1}
	finish := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	finish.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	finish.HandshakeMessage = []byte("final-proof")
	finish.Confirmed = true
	finish.DeviceToken = base64.RawURLEncoding.EncodeToString(bytes.Repeat([]byte{3}, 32))
	f.transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		var claim whalereinv1.PairingClaim
		if err := proto.Unmarshal(req.Body, &claim); err != nil {
			return nil, err
		}
		if !bytes.Equal(identity.PublicKey(claim.DevicePublicKey, claim.DevicePqPublicKey), scope.DeviceKey) {
			t.Fatal("Access did not relay the approved key")
		}
		if claim.Phase == whalereinv1.PairingPhase_PAIRING_PHASE_HELLO &&
			claim.TokenHash != pairingPrologueHash(scope.tokenHash()) {
			t.Fatal("Noise prologue lost the approved scope")
		}
		result, err := defaultPairingAnswers(req)
		if err != nil {
			return nil, err
		}
		var reply whalereinv1.PairingClaimResult
		if err := proto.Unmarshal(result.ResultBody, &reply); err != nil {
			return nil, err
		}
		reply.HostPublicKey, reply.HostPqPublicKey = identity.Split(scope.HostKey)
		if claim.GetPhase() == whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT {
			reply.GrantId = "grant_cloud_hostowned"
		}
		result.ResultBody, err = proto.Marshal(&reply)
		return result, err
	}
	rawInvitation := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	rawInvitation.Token = pairingPrologueHash(scope.tokenHash())
	if _, err := f.service.ClaimCloud(ctx, rawInvitation, scope); !errors.Is(err, ErrInvalidClaim) {
		t.Fatalf("Cloud accepted an invitation token: %v", err)
	}
	expired := scope
	expired.ExpiresAt = f.now
	if _, err := f.service.ClaimCloud(ctx, hello, expired); !errors.Is(err, ErrTokenExpired) {
		t.Fatalf("Cloud accepted expired scope: %v", err)
	}
	f.store.createErr = errors.New("storage unavailable")
	if _, err := f.service.ClaimCloud(ctx, hello, scope); !errors.Is(err, ErrInternal) {
		t.Fatalf("unexpected persistence error: %v", err)
	}
	f.store.createErr = nil
	if _, err := f.service.ClaimCloud(ctx, hello, scope); err != nil {
		t.Fatal(err)
	}
	if _, err := f.service.ClaimCloud(ctx, hello, scope); err != nil {
		t.Fatal(err)
	}
	if len(f.transport.requests) != 1 {
		t.Fatal("HELLO was sent twice")
	}
	if _, err := f.service.Claim(ctx, rawInvitation); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("Standalone redeemed a Cloud proof: %v", err)
	}
	conflicting := scope
	conflicting.WorkspaceID = "other-workspace"
	if _, err := f.service.ClaimCloud(ctx, hello, conflicting); !errors.Is(err, store.ErrOperationConflict) {
		t.Fatalf("Cloud accepted contradictory scope: %v", err)
	}
	// Another regional process can consume this exact intent between the
	// initial operation read and the transaction. Keep the claim recoverable.
	used := false
	f.store.useResult = &used
	if _, err := f.service.ClaimCloud(ctx, finish, scope); !errors.Is(err, ErrPairingCommittedUnconfirmed) {
		t.Fatalf("concurrent FINISH lost its pending operation: %v", err)
	}
	f.store.useResult = nil
	f.policy.err = errors.New("policy unavailable")
	if _, err := f.service.ClaimCloud(ctx, finish, scope); !errors.Is(err, ErrHostUnavailable) {
		t.Fatalf("Cloud returned an uninstalled grant: %v", err)
	}
	if _, err := f.service.ClaimCloud(ctx, finish, scope); !errors.Is(err, ErrHostUnavailable) {
		t.Fatalf("Cloud recovery ignored the regional policy error: %v", err)
	}
	f.policy.err = nil
	reply, err := f.service.ClaimCloud(ctx, finish, scope)
	if err != nil || reply.GetDeviceId() != scope.DeviceID || reply.GetClaimId() != scope.OperationID {
		t.Fatalf("Cloud recovery lost original identity: %v", err)
	}
	if reply.GetGrantId() != "grant_cloud_hostowned" || f.store.outcomes[scope.OperationID].GrantID != "grant_cloud_hostowned" {
		t.Fatalf("Cloud response grant = %q", reply.GetGrantId())
	}
	if f.store.confirmCalls != 1 {
		t.Fatalf("Host activation count %d, want 1", f.store.confirmCalls)
	}
}

// A first Cloud pairing attempted while the Host is offline fails before any
// Host contact and establishes no usable grant. The same operation can pair
// once after the Host becomes ready.
func TestCloudPairingWhileHostOfflineCreatesNoUsableGrant(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	scope := CloudScope{
		Issuer: "issuer", Audience: "https://regional.fixture.test", RegionID: "region",
		WorkspaceID: "workspace", Revision: "revision", HostID: "h1", DeviceID: "device", OperationID: "operation",
		HostKey: identity.PublicKey(testHostEd, testHostPQ), DeviceKey: identity.PublicKey(testDeviceEd, testDevicePQ), ExpiresAt: f.now.Add(time.Hour),
	}
	hello := &whalereinv1.PairingClaimRequest{ClaimId: scope.OperationID, DeviceId: scope.DeviceID,
		HandshakeMessage: []byte("initial-proof"), Phase: whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, ProtocolVersion: 1}
	finish := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	finish.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	finish.HandshakeMessage = []byte("final-proof")
	finish.Confirmed = true
	finish.DeviceToken = base64.RawURLEncoding.EncodeToString(bytes.Repeat([]byte{3}, 32))

	f.transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		result, err := defaultPairingAnswers(req)
		if err != nil {
			return nil, err
		}
		var reply whalereinv1.PairingClaimResult
		if err := proto.Unmarshal(result.ResultBody, &reply); err != nil {
			return nil, err
		}
		reply.HostPublicKey, reply.HostPqPublicKey = identity.Split(scope.HostKey)
		result.ResultBody, err = proto.Marshal(&reply)
		return result, err
	}
	f.presence.online["h1"] = false
	if _, err := f.service.ClaimCloud(ctx, hello, scope); !errors.Is(err, ErrHostOffline) {
		t.Fatalf("offline first pairing = %v", err)
	}
	if len(f.transport.requests) != 0 || f.store.confirmCalls != 0 || len(f.store.grants) != 0 {
		t.Fatalf("offline first pairing reached the Host or created a grant: requests=%d confirms=%d grants=%v",
			len(f.transport.requests), f.store.confirmCalls, f.store.grants)
	}

	f.presence.online["h1"] = true
	if _, err := f.service.ClaimCloud(ctx, hello, scope); err != nil {
		t.Fatalf("recovered first pairing HELLO: %v", err)
	}
	if _, err := f.service.ClaimCloud(ctx, finish, scope); err != nil {
		t.Fatalf("recovered first pairing FINISH: %v", err)
	}
	if len(f.store.grants) != 1 || f.store.confirmCalls != 1 {
		t.Fatalf("recovered pairing grants=%v confirms=%d", f.store.grants, f.store.confirmCalls)
	}
}

// A Host that predates Host-owned grant identities accepts COMMIT without a
// GrantId. The first FINISH returns the committed receipt with an empty grant;
// an exact retry after a lost response must replay that same receipt instead of
// reporting the binding unconfirmed.
func TestCommittedFinishRetriesWithALegacyHostGrantID(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	scope := CloudScope{
		Issuer: "issuer", Audience: "https://regional.fixture.test", RegionID: "region",
		WorkspaceID: "workspace", Revision: "revision", HostID: "h1", DeviceID: "device", OperationID: "operation",
		HostKey: identity.PublicKey(testHostEd, testHostPQ), DeviceKey: identity.PublicKey(testDeviceEd, testDevicePQ), ExpiresAt: f.now.Add(time.Hour),
	}
	hello := &whalereinv1.PairingClaimRequest{ClaimId: scope.OperationID, DeviceId: scope.DeviceID,
		HandshakeMessage: []byte("initial-proof"), Phase: whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, ProtocolVersion: 1}
	finish := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	finish.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	finish.HandshakeMessage = []byte("final-proof")
	finish.Confirmed = true
	finish.DeviceToken = base64.RawURLEncoding.EncodeToString(bytes.Repeat([]byte{3}, 32))
	f.transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		result, err := defaultPairingAnswers(req)
		if err != nil {
			return nil, err
		}
		var reply whalereinv1.PairingClaimResult
		if err := proto.Unmarshal(result.ResultBody, &reply); err != nil {
			return nil, err
		}
		reply.HostPublicKey, reply.HostPqPublicKey = identity.Split(scope.HostKey)
		// Legacy Hosts predate grant identities and omit them everywhere.
		reply.GrantId = ""
		result.ResultBody, err = proto.Marshal(&reply)
		return result, err
	}
	if _, err := f.service.ClaimCloud(ctx, hello, scope); err != nil {
		t.Fatal(err)
	}
	first, err := f.service.ClaimCloud(ctx, finish, scope)
	if err != nil {
		t.Fatalf("first FINISH: %v", err)
	}
	if first.GetStatus() != statusCommitted || first.GetGrantId() != "" {
		t.Fatalf("committed response = %+v", first)
	}
	hostCalls := len(f.transport.requests)
	retried, err := f.service.ClaimCloud(ctx, finish, scope)
	if err != nil {
		t.Fatalf("exact FINISH retry: %v", err)
	}
	if retried.GetStatus() != statusCommitted || retried.GetGrantId() != "" {
		t.Fatalf("retried response = %+v", retried)
	}
	if len(f.transport.requests) != hostCalls {
		t.Fatalf("retry contacted the Host again: %d -> %d", hostCalls, len(f.transport.requests))
	}
}

func TestCloudPairingTriggersPostCommitSync(t *testing.T) {
	f := newFixture(t)
	var syncCalls int
	f.service.onCloudPairingCommitted = func(context.Context) {
		syncCalls++
	}
	ctx := context.Background()
	scope := CloudScope{
		Issuer: "issuer", Audience: "https://regional.fixture.test", RegionID: "region",
		WorkspaceID: "workspace", Revision: "revision", HostID: "h1", DeviceID: "device", OperationID: "op-sync",
		HostKey: identity.PublicKey(testHostEd, testHostPQ), DeviceKey: identity.PublicKey(testDeviceEd, testDevicePQ), ExpiresAt: f.now.Add(time.Hour),
	}
	hello := &whalereinv1.PairingClaimRequest{ClaimId: scope.OperationID, DeviceId: scope.DeviceID,
		HandshakeMessage: []byte("initial-proof"), Phase: whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, ProtocolVersion: 1}
	finish := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	finish.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	finish.HandshakeMessage = []byte("final-proof")
	finish.Confirmed = true
	finish.DeviceToken = base64.RawURLEncoding.EncodeToString(bytes.Repeat([]byte{4}, 32))

	if _, err := f.service.ClaimCloud(ctx, hello, scope); err != nil {
		t.Fatalf("HELLO: %v", err)
	}
	if syncCalls != 0 {
		t.Fatalf("HELLO must not trigger post-commit sync, got %d", syncCalls)
	}
	if _, err := f.service.ClaimCloud(ctx, finish, scope); err != nil {
		t.Fatalf("FINISH: %v", err)
	}
	if syncCalls != 1 {
		t.Fatalf("FINISH must trigger post-commit sync once, got %d", syncCalls)
	}
}
