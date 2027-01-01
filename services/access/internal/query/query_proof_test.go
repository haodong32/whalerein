package query

import (
	"context"
	"errors"
	"reflect"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

// forwardedQuery admits one query through the harness and returns the exact
// HostRequest the query lane published to the Host.
func forwardedQuery(t *testing.T, h *harness) *whalereinv1.HostRequest {
	t.Helper()
	if err := h.service.Admit(context.Background(), h.queryMessage(t, nil)); err != nil {
		t.Fatalf("admit: %v", err)
	}
	messages := h.publisher.snapshot()
	if len(messages) != 1 {
		t.Fatalf("forwarded messages = %d, want 1", len(messages))
	}
	var forwarded whalereinv1.HostRequest
	if err := proto.Unmarshal(messages[0].Body, &forwarded); err != nil {
		t.Fatal(err)
	}
	return &forwarded
}

// TestQueryForwardCarriesManagedSessionProofBinding proves the transient query
// lane fills the Host's security fields from the Access-observed connection
// session and the durable proof-key state, never from the client envelope:
// a proof-bound managed session always forwards device_session_id and
// proof_expected=true (so the Host's ScopedAuthority/SessionProof gate runs),
// a proof-less legacy session forwards its session id with proof_expected=false,
// and a lookup failure stays fail-closed.
func TestQueryForwardCarriesManagedSessionProofBinding(t *testing.T) {
	cases := []struct {
		name          string
		sessionID     string
		proofKeys     map[string]bool
		proofErr      error
		mutate        func(*whalereinv1.HostRequest)
		wantSessionID string
		wantProof     bool
		wantLookups   []string
	}{
		{
			name:      "bound session with stock Core empty fields",
			sessionID: "session-1",
			proofKeys: map[string]bool{"session-1": true},
			mutate: func(req *whalereinv1.HostRequest) {
				// Stock Core sends device_session_id="" and proof_expected=false.
				req.DeviceSessionId = ""
				req.ProofExpected = false
			},
			wantSessionID: "session-1",
			wantProof:     true,
			wantLookups:   []string{"session-1"},
		},
		{
			name:      "bound session overrides client forged session and proof flag",
			sessionID: "session-1",
			proofKeys: map[string]bool{"session-1": true},
			mutate: func(req *whalereinv1.HostRequest) {
				req.DeviceSessionId = "forged-session"
				req.ProofExpected = false
			},
			wantSessionID: "session-1",
			wantProof:     true,
			wantLookups:   []string{"session-1"},
		},
		{
			name:      "proof-less legacy session keeps binding but clears proof requirement",
			sessionID: "legacy-session",
			proofKeys: map[string]bool{"legacy-session": false},
			mutate: func(req *whalereinv1.HostRequest) {
				req.DeviceSessionId = "forged-session"
				req.ProofExpected = true
			},
			wantSessionID: "legacy-session",
			wantProof:     false,
			wantLookups:   []string{"legacy-session"},
		},
		{
			name:      "proof lookup failure keeps proof required",
			sessionID: "session-1",
			proofErr:  errors.New("synthetic sessions read failure"),
			mutate: func(req *whalereinv1.HostRequest) {
				req.DeviceSessionId = ""
				req.ProofExpected = false
			},
			wantSessionID: "session-1",
			wantProof:     true,
			wantLookups:   []string{"session-1"},
		},
		{
			name:      "standalone connection clears client forged session and proof flag",
			sessionID: "",
			mutate: func(req *whalereinv1.HostRequest) {
				req.DeviceSessionId = "forged-session"
				req.ProofExpected = true
			},
			wantSessionID: "",
			wantProof:     false,
			wantLookups:   nil,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			h := newHarness(t)
			h.connections.sessionID = tc.sessionID
			h.store.proofKeys = tc.proofKeys
			h.store.proofErr = tc.proofErr
			message := h.queryMessage(t, func(req *whalereinv1.HostRequest, _ *ws.ServerMessage) {
				tc.mutate(req)
			})
			if err := h.service.Admit(context.Background(), message); err != nil {
				t.Fatalf("admit: %v", err)
			}
			messages := h.publisher.snapshot()
			if len(messages) != 1 {
				t.Fatalf("forwarded messages = %d, want 1", len(messages))
			}
			var forwarded whalereinv1.HostRequest
			if err := proto.Unmarshal(messages[0].Body, &forwarded); err != nil {
				t.Fatal(err)
			}
			if forwarded.GetDeviceSessionId() != tc.wantSessionID {
				t.Fatalf("forwarded device_session_id = %q, want %q", forwarded.GetDeviceSessionId(), tc.wantSessionID)
			}
			if forwarded.GetProofExpected() != tc.wantProof {
				t.Fatalf("forwarded proof_expected = %v, want %v", forwarded.GetProofExpected(), tc.wantProof)
			}
			h.store.mu.Lock()
			lookups := append([]string(nil), h.store.proofLookups...)
			h.store.mu.Unlock()
			if !reflect.DeepEqual(lookups, tc.wantLookups) {
				t.Fatalf("proof lookups = %v, want %v", lookups, tc.wantLookups)
			}
		})
	}
}

// queryStoreWithoutProofReader exposes only the required query.Store surface,
// modelling a store implementation that cannot report session proof-key state.
type queryStoreWithoutProofReader struct {
	inner *fakeStore
}

func (s *queryStoreWithoutProofReader) AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	return s.inner.AdmissionGrantFor(ctx, hostID, deviceID)
}

func (s *queryStoreWithoutProofReader) GetPayload(ctx context.Context, objectID string) (store.PayloadObject, error) {
	return s.inner.GetPayload(ctx, objectID)
}

func (s *queryStoreWithoutProofReader) MarkPayloadIssued(ctx context.Context, scope store.PayloadIssueScope, now time.Time) (bool, error) {
	return s.inner.MarkPayloadIssued(ctx, scope, now)
}

// TestQueryForwardManagedSessionDefaultsProofRequiredWithoutProofReader proves
// a store that cannot answer the optional proof-key lookup never downgrades a
// managed session to Access-only admission: the forwarded request still names
// the session and keeps proof_expected=true. A standalone connection remains
// unbound and proof_expected=false.
func TestQueryForwardManagedSessionDefaultsProofRequiredWithoutProofReader(t *testing.T) {
	for _, tc := range []struct {
		name          string
		sessionID     string
		wantSessionID string
		wantProof     bool
	}{
		{name: "managed session", sessionID: "session-1", wantSessionID: "session-1", wantProof: true},
		{name: "standalone", sessionID: "", wantSessionID: "", wantProof: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := newHarness(t)
			h.connections.sessionID = tc.sessionID
			service, err := New(Dependencies{
				Store:       &queryStoreWithoutProofReader{inner: h.store},
				Connections: h.connections,
				Hosts:       h.hosts,
				Publisher:   h.publisher,
				Config: Config{
					MaxWaiters:              16,
					MaxWaitersPerConnection: 8,
					MaxTTL:                  time.Minute,
					Now:                     func() time.Time { return h.now },
				},
			})
			if err != nil {
				t.Fatal(err)
			}
			h.service = service
			forwarded := forwardedQuery(t, h)
			if forwarded.GetDeviceSessionId() != tc.wantSessionID || forwarded.GetProofExpected() != tc.wantProof {
				t.Fatalf("forwarded session=%q proof=%v, want session=%q proof=%v",
					forwarded.GetDeviceSessionId(), forwarded.GetProofExpected(), tc.wantSessionID, tc.wantProof)
			}
			h.store.mu.Lock()
			lookups := len(h.store.proofLookups)
			h.store.mu.Unlock()
			if lookups != 0 {
				t.Fatalf("proof lookups = %d, want 0 without a proof reader", lookups)
			}
		})
	}
}
