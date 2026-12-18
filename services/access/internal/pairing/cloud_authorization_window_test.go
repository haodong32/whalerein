package pairing

import (
	"bytes"
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// currentCloudScope builds the approved Cloud pairing scope for the fixture
// Host and Device identities with the supplied authorization expiry.
func currentCloudScope(expiresAt time.Time) CloudScope {
	return CloudScope{
		Issuer: "issuer", Audience: "https://regional.fixture.test", RegionID: "region",
		WorkspaceID: "workspace", Revision: "revision", HostID: "h1", DeviceID: "device", OperationID: "operation",
		HostKey: identity.PublicKey(testHostEd, testHostPQ), DeviceKey: identity.PublicKey(testDeviceEd, testDevicePQ),
		ExpiresAt: expiresAt,
	}
}

func cloudClaimRequest(phase whalereinv1.PairingPhase, handshake string) *whalereinv1.PairingClaimRequest {
	request := &whalereinv1.PairingClaimRequest{
		ClaimId: "operation", DeviceId: "device", HandshakeMessage: []byte(handshake),
		Phase: phase, ProtocolVersion: 1,
	}
	if phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH {
		request.Confirmed = true
		request.DeviceToken = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
	}
	return request
}

// Cloud pairing retries fetch a fresh account authorization for the same scope.
// A live pairing operation and a valid current authorization must not be
// refused because the authorization presented on an earlier attempt expired.
func TestCloudPairingRetryAcceptsACurrentAuthorization(t *testing.T) {
	ctx := context.Background()
	hello := cloudClaimRequest(whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, "initial-proof")
	finish := cloudClaimRequest(whalereinv1.PairingPhase_PAIRING_PHASE_FINISH, "final-proof")

	for _, tc := range []struct {
		name        string
		request     *whalereinv1.PairingClaimRequest
		wantCommits bool
	}{
		{name: "HELLO retry after the earlier authorization expired", request: hello},
		{name: "FINISH with a renewed authorization after the earlier one expired", request: finish, wantCommits: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newFixture(t)
			first, err := f.service.ClaimCloud(ctx, hello, currentCloudScope(f.now.Add(30*time.Second)))
			if err != nil {
				t.Fatalf("initial HELLO: %v", err)
			}
			if len(first.GetHandshakeMessage()) == 0 {
				t.Fatal("initial HELLO returned no Host reply")
			}
			// The first authorization expires while the HELLO operation (one
			// minute in this fixture) is still live. The client retries the
			// same claim with a fresh authorization for the same scope.
			f.now = f.now.Add(45 * time.Second)
			reply, err := f.service.ClaimCloud(ctx, tc.request, currentCloudScope(f.now.Add(5*time.Minute)))
			if err != nil {
				t.Fatalf("retry with current authorization = %v, want success", err)
			}
			if !tc.wantCommits {
				if !bytes.Equal(reply.GetHandshakeMessage(), first.GetHandshakeMessage()) {
					t.Fatalf("HELLO retry returned a different Host reply: %x", reply.GetHandshakeMessage())
				}
				return
			}
			if reply.GetStatus() != statusCommitted || reply.GetGrantId() != "grant_fixture" {
				t.Fatalf("FINISH retry response = %+v", reply)
			}
			if len(f.store.grants) != 1 || f.store.confirmCalls != 1 {
				t.Fatalf("FINISH retry grants=%v confirms=%d", f.store.grants, f.store.confirmCalls)
			}
		})
	}
}
