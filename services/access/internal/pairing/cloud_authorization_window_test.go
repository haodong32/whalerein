package pairing

import (
	"bytes"
	"context"
	"errors"
	"reflect"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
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
//
// A live operation never extends the authorization window: the same retry
// carrying the expired authorization must still fail with ErrTokenExpired
// before any Host contact or operation mutation. The retry must reuse the
// stored HELLO reply instead of re-running the Host handshake, and a FINISH
// retry must reach the Host exactly once each for FINISH, AUTHORIZE and COMMIT.
func TestCloudPairingRetryAcceptsACurrentAuthorization(t *testing.T) {
	ctx := context.Background()
	hello := cloudClaimRequest(whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, "initial-proof")
	finish := cloudClaimRequest(whalereinv1.PairingPhase_PAIRING_PHASE_FINISH, "final-proof")

	for _, tc := range []struct {
		name        string
		request     *whalereinv1.PairingClaimRequest
		wantCommits bool
		wantPhases  []whalereinv1.PairingPhase
	}{
		{
			name:    "HELLO retry after the earlier authorization expired",
			request: hello,
			wantPhases: []whalereinv1.PairingPhase{
				whalereinv1.PairingPhase_PAIRING_PHASE_HELLO,
			},
		},
		{
			name:        "FINISH with a renewed authorization after the earlier one expired",
			request:     finish,
			wantCommits: true,
			wantPhases: []whalereinv1.PairingPhase{
				whalereinv1.PairingPhase_PAIRING_PHASE_HELLO,
				whalereinv1.PairingPhase_PAIRING_PHASE_FINISH,
				whalereinv1.PairingPhase_PAIRING_PHASE_AUTHORIZE,
				whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT,
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newFixture(t)
			original := currentCloudScope(f.now.Add(30 * time.Second))
			first, err := f.service.ClaimCloud(ctx, hello, original)
			if err != nil {
				t.Fatalf("initial HELLO: %v", err)
			}
			if len(first.GetHandshakeMessage()) == 0 {
				t.Fatal("initial HELLO returned no Host reply")
			}
			// The first authorization expires while the HELLO operation (one
			// minute in this fixture) is still live. Retrying with the expired
			// authorization must not be rescued by the live operation.
			f.now = f.now.Add(45 * time.Second)
			beforeOperation := f.store.operations["operation"]
			beforeRequests := len(f.transport.requests)
			if _, err := f.service.ClaimCloud(ctx, tc.request, original); !errors.Is(err, ErrTokenExpired) {
				t.Fatalf("retry with the expired authorization = %v, want ErrTokenExpired", err)
			}
			if got := len(f.transport.requests); got != beforeRequests {
				t.Fatalf("expired authorization contacted the Host: requests=%d, want %d", got, beforeRequests)
			}
			if afterOperation := f.store.operations["operation"]; !reflect.DeepEqual(afterOperation, beforeOperation) {
				t.Fatalf("expired authorization mutated the operation: before=%+v after=%+v",
					beforeOperation, afterOperation)
			}
			if f.store.confirmCalls != 0 || len(f.store.grants) != 0 {
				t.Fatalf("expired authorization committed: confirms=%d grants=%v",
					f.store.confirmCalls, f.store.grants)
			}
			// The client retries the same claim with a fresh authorization for
			// the same scope.
			reply, err := f.service.ClaimCloud(ctx, tc.request, currentCloudScope(f.now.Add(5*time.Minute)))
			if err != nil {
				t.Fatalf("retry with current authorization = %v, want success", err)
			}
			phases := make([]whalereinv1.PairingPhase, 0, len(f.transport.requests))
			for _, request := range f.transport.requests {
				var claim whalereinv1.PairingClaim
				if err := proto.Unmarshal(request.GetBody(), &claim); err != nil {
					t.Fatalf("Host request claim decode: %v", err)
				}
				phases = append(phases, claim.GetPhase())
			}
			if !reflect.DeepEqual(phases, tc.wantPhases) {
				t.Fatalf("Host request phases = %v, want %v", phases, tc.wantPhases)
			}
			if !tc.wantCommits {
				if !bytes.Equal(reply.GetHandshakeMessage(), first.GetHandshakeMessage()) {
					t.Fatalf("HELLO retry returned a different Host reply: %x", reply.GetHandshakeMessage())
				}
				// A retry for a live operation must reuse the stored Host reply,
				// never re-run the Host HELLO handshake.
				if got := len(f.transport.requests); got != 1 {
					t.Fatalf("HELLO retry Host requests = %d, want 1", got)
				}
				if f.store.confirmCalls != 0 || len(f.store.grants) != 0 {
					t.Fatalf("HELLO retry committed: confirms=%d grants=%v",
						f.store.confirmCalls, f.store.grants)
				}
				return
			}
			if reply.GetStatus() != statusCommitted || reply.GetGrantId() != "grant_fixture" {
				t.Fatalf("FINISH retry response = %+v", reply)
			}
			if len(f.store.grants) != 1 || f.store.confirmCalls != 1 {
				t.Fatalf("FINISH retry grants=%v confirms=%d", f.store.grants, f.store.confirmCalls)
			}
			if len(f.transport.requests) != 4 {
				t.Fatalf("FINISH Host requests = %d, want 4 (HELLO, FINISH, AUTHORIZE, COMMIT)",
					len(f.transport.requests))
			}
		})
	}
}
