package requests

import (
	"context"
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestCommandForwardCarriesManagedSessionProofBinding pins the durable command
// lane's half of the Access→Host security-field contract that the transient
// query lane mirrors: device_session_id and proof_expected are derived from
// the durable row's managed session and device_sessions.proof_public_key, never
// from client-supplied request fields.
func TestCommandForwardCarriesManagedSessionProofBinding(t *testing.T) {
	cases := []struct {
		name          string
		sessionID     string
		proofKeys     map[string]bool
		proofErr      error
		wantSessionID string
		wantProof     bool
		wantLookups   int
	}{
		{name: "bound managed session", sessionID: "session-1", proofKeys: map[string]bool{"session-1": true}, wantSessionID: "session-1", wantProof: true, wantLookups: 1},
		{name: "proof-less legacy session", sessionID: "legacy-session", proofKeys: map[string]bool{"legacy-session": false}, wantSessionID: "legacy-session", wantProof: false, wantLookups: 1},
		{name: "proof lookup failure stays fail-closed", sessionID: "session-1", proofErr: errors.New("synthetic sessions read failure"), wantSessionID: "session-1", wantProof: true, wantLookups: 1},
		{name: "standalone row", sessionID: "", wantSessionID: "", wantProof: false, wantLookups: 0},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newFixture(t)
			row := pendingForwardRow(f.now, "command-1")
			row.DeviceSessionID = tc.sessionID
			row.Kind = whalereinv1.RequestKind_REQUEST_KIND_COMMAND
			f.store.claimRows = []store.Request{row}
			f.store.proofKeys = tc.proofKeys
			f.store.proofErr = tc.proofErr
			if err := f.service.ForwardDue(context.Background()); err != nil {
				t.Fatalf("ForwardDue: %v", err)
			}
			if len(f.relay.published) != 1 {
				t.Fatalf("published = %d, want 1", len(f.relay.published))
			}
			forwarded := f.relay.published[0]
			if forwarded.GetDeviceSessionId() != tc.wantSessionID || forwarded.GetProofExpected() != tc.wantProof {
				t.Fatalf("forwarded session=%q proof=%v, want session=%q proof=%v",
					forwarded.GetDeviceSessionId(), forwarded.GetProofExpected(), tc.wantSessionID, tc.wantProof)
			}
			if len(f.store.proofLookups) != tc.wantLookups {
				t.Fatalf("proof lookups = %v, want %d", f.store.proofLookups, tc.wantLookups)
			}
		})
	}
}
