package external

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

type relaySessionStore struct {
	session  store.DeviceSession
	hosts    map[string]bool
	hostErr  error
	lookup   error
	endedID  string
	endedRev int64
}

func (s *relaySessionStore) AdmitDeviceSession(_ context.Context, session store.DeviceSession, _ time.Time) error {
	s.session = session
	return nil
}

func (s *relaySessionStore) RevokeDeviceSession(_ context.Context, id string, revision int64) error {
	s.endedID, s.endedRev = id, revision
	return nil
}

func (s *relaySessionStore) DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error) {
	return s.session, s.lookup
}

func (s *relaySessionStore) DeviceSessionPairingStatus(context.Context, store.DeviceSession, string, string) (string, error) {
	return "terminal", nil
}

func (s *relaySessionStore) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return s.hosts, s.hostErr
}

// relayProbe records one Access -> Host request and answers it as the Host.
type relayProbe struct {
	requests []*whalereinv1.HostRequest
	answer   func(*whalereinv1.HostRequest) (*whalereinv1.HostResult, error)
}

func (p *relayProbe) PublishAndAwait(_ context.Context, hostID string, request *whalereinv1.HostRequest, _ time.Duration) (*whalereinv1.HostResult, error) {
	p.requests = append(p.requests, request)
	if p.answer != nil {
		return p.answer(request)
	}
	return &whalereinv1.HostResult{
		RequestId: request.GetRequestId(), HostId: hostID, Status: whalereinv1.OnlineStatus_succeeded,
	}, nil
}

func newRelayService(sessions DeviceSessionStore, probe HostClientProbe) *Service {
	return &Service{
		trust:           Trust{SessionAuthorityRevision: "rev-1"},
		deviceSessions:  sessions,
		sessionEnforcer: &sessionEnforcerFixture{},
		hostClientProbe: probe,
		now:             func() time.Time { return time.Unix(1_800_000_000, 0).UTC() },
	}
}

// TestSessionProofRelayVerifiesPossessionAndCachesWithoutLeakingIdentity proves
// the possession proof is checked against the permit-bound proof key before the
// Host request is relayed, and that the cache is reclaimable by the sweeper.
func TestSessionProofRelayVerifiesPossessionAndRejectsMismatches(t *testing.T) {
	now := time.Unix(1_800_000_000, 0).UTC()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	sessions := &relaySessionStore{
		session: store.DeviceSession{
			ID: "session-1", DeviceID: "device-1", AuthorityRevision: "rev-1",
			ProofPublicKey: public, ExpiresAt: now.Add(time.Minute),
		},
		hosts: map[string]bool{"host-1": true},
	}
	probe := &relayProbe{}
	service := newRelayService(sessions, probe)
	service.trust = Trust{SessionAuthorityRevision: "rev-1"}
	service.now = func() time.Time { return now }

	credential := base64.RawURLEncoding.EncodeToString([]byte{1})
	digest := HashBytes([]byte{1})
	sessions.session.CredentialHash = digest

	proof := &whalereinv1.SessionProof{
		SessionId: "session-1", HostId: "host-1", DeviceId: "device-1", ChannelId: "channel-1",
		TranscriptHash: make([]byte, 32),
		IssuedAtUnixMs: now.Add(-time.Second).UnixMilli(), ExpiresAtUnixMs: now.Add(30 * time.Second).UnixMilli(),
	}
	proof.Signature = ed25519.Sign(private, sessionProofInput(proof))
	if err := service.RegisterSessionProof(context.Background(), "session-1", credential, proof); err != nil {
		t.Fatalf("register proof: %v", err)
	}
	if len(probe.requests) != 1 || probe.requests[0].GetKind() != whalereinv1.RequestKind_REQUEST_KIND_SESSION_PROOF ||
		probe.requests[0].GetHostId() != "host-1" || probe.requests[0].GetDeviceId() != "device-1" {
		t.Fatalf("relayed proof request = %+v", probe.requests)
	}
	service.proofMu.Lock()
	cached := len(service.sessionProofs)
	service.proofMu.Unlock()
	if cached != 1 {
		t.Fatalf("cached proofs = %d", cached)
	}
	// Advancing the clock past the permit expiry lets the sweep reclaim it.
	late := now.Add(2 * time.Minute)
	service.now = func() time.Time { return late }
	service.SweepSessionProofs()
	service.proofMu.Lock()
	cached = len(service.sessionProofs)
	service.proofMu.Unlock()
	if cached != 0 {
		t.Fatalf("expired proofs were not swept: %d", cached)
	}

	// A proof for another Device, with a bad signature, or for a Host that is
	// not granted to the session is refused before any Host request.
	for name, mutate := range map[string]func(*whalereinv1.SessionProof){
		"other device":  func(p *whalereinv1.SessionProof) { p.DeviceId = "device-2" },
		"bad signature": func(p *whalereinv1.SessionProof) { p.Signature = make([]byte, ed25519.SignatureSize) },
		"other host":    func(p *whalereinv1.SessionProof) { p.HostId = "host-2" },
		"bad transcript": func(p *whalereinv1.SessionProof) {
			p.TranscriptHash = []byte("short")
		},
	} {
		t.Run(name, func(t *testing.T) {
			service.now = func() time.Time { return now }
			bad := proto.Clone(proof).(*whalereinv1.SessionProof)
			mutate(bad)
			if err := service.RegisterSessionProof(context.Background(), "session-1", credential, bad); err == nil {
				t.Fatal("invalid session proof was accepted")
			}
		})
	}
	if err := service.RegisterSessionProof(context.Background(), "session-1", "", proof); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("empty credential error = %v", err)
	}
	sessions.hostErr = errors.New("db down")
	if err := service.RegisterSessionProof(context.Background(), "session-1", credential, proof); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("scope read error = %v", err)
	}
	sessions.hostErr = nil
	sessions.lookup = store.ErrNotFound
	if err := service.RegisterSessionProof(context.Background(), "session-1", credential, proof); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("missing session error = %v", err)
	}
	sessions.lookup = nil
	if err := service.RegisterSessionProof(context.Background(), "other-session", credential, proof); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("other session error = %v", err)
	}
}

// TestRelayAuthorityForwardsOnlyAnAuthorityBoundToTheLiveSession proves Access
// authenticates the bearer, proves the authority belongs to that session and
// an active grant, and forwards the exact envelope to the named Host.
func TestRelayAuthorityForwardsOnlyAnAuthorityBoundToTheLiveSession(t *testing.T) {
	now := time.Unix(1_800_000_000, 0).UTC()
	sessions := &relaySessionStore{
		session: store.DeviceSession{
			ID: "session-1", DeviceID: "device-1", AuthorityRevision: "rev-1",
			ProofPublicKey: make([]byte, ed25519.PublicKeySize), ExpiresAt: now.Add(time.Minute),
		},
		hosts: map[string]bool{"host-1": true},
	}
	probe := &relayProbe{}
	service := newRelayService(sessions, probe)
	service.trust = Trust{SessionAuthorityRevision: "rev-1"}
	service.now = func() time.Time { return now }
	credential := base64.RawURLEncoding.EncodeToString([]byte{1})

	authority := &whalereinv1.ScopedAuthority{
		HostId: "host-1", DeviceId: "device-1", SessionId: "session-1",
		SessionProofPublicKey: make([]byte, ed25519.PublicKeySize),
		IssuedAtUnixMs:        now.Add(-time.Second).UnixMilli(),
		ExpiresAtUnixMs:       now.Add(time.Minute).UnixMilli(),
	}
	if err := service.RelayAuthority(context.Background(), credential, authority); err != nil {
		t.Fatalf("relay authority: %v", err)
	}
	if len(probe.requests) != 1 || probe.requests[0].GetKind() != whalereinv1.RequestKind_REQUEST_KIND_AUTHORITY ||
		probe.requests[0].GetHostId() != "host-1" {
		t.Fatalf("relayed authority request = %+v", probe.requests)
	}

	for name, mutate := range map[string]func(*whalereinv1.ScopedAuthority){
		"other device":  func(a *whalereinv1.ScopedAuthority) { a.DeviceId = "device-2" },
		"other session": func(a *whalereinv1.ScopedAuthority) { a.SessionId = "session-2" },
		"other host":    func(a *whalereinv1.ScopedAuthority) { a.HostId = "host-2" },
		"expired":       func(a *whalereinv1.ScopedAuthority) { a.ExpiresAtUnixMs = now.Add(-time.Second).UnixMilli() },
		"missing proof": func(a *whalereinv1.ScopedAuthority) { a.SessionProofPublicKey = nil },
	} {
		t.Run(name, func(t *testing.T) {
			bad := proto.Clone(authority).(*whalereinv1.ScopedAuthority)
			mutate(bad)
			if err := service.RelayAuthority(context.Background(), credential, bad); !errors.Is(err, ErrAuthorizationMismatch) {
				t.Fatalf("invalid authority error = %v", err)
			}
		})
	}
	if err := service.RelayAuthority(context.Background(), credential, nil); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("nil authority error = %v", err)
	}
	// The Host must be granted to the session before the envelope is forwarded.
	sessions.hosts = map[string]bool{}
	if err := service.RelayAuthority(context.Background(), credential, authority); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("ungranted host error = %v", err)
	}
	// A Host that refuses the request surfaces as enforcement unavailable.
	sessions.hosts = map[string]bool{"host-1": true}
	probe.answer = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		return &whalereinv1.HostResult{RequestId: req.GetRequestId(), HostId: req.GetHostId(), Status: whalereinv1.OnlineStatus_failed}, nil
	}
	if err := service.RelayAuthority(context.Background(), credential, authority); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("failed Host result error = %v", err)
	}
}

func TestSessionRevocationAndPairingStatusUseTheDurableFence(t *testing.T) {
	data := &sessionFixture{current: store.DeviceSession{
		ID: "session-a", CredentialHash: HashBytes([]byte{1}),
		AuthorityRevision: "rev-1", ExpiresAt: time.Now().Add(time.Minute),
	}}
	relay := &sessionEnforcerFixture{}
	service := &Service{now: time.Now}
	configureDeviceSessions(service, data, relay, true)
	service.trust = Trust{SessionAuthorityRevision: "rev-1"}
	if err := service.EndRevokedSession(context.Background(), "session-a", 0); err != nil {
		t.Fatalf("end revoked session: %v", err)
	}
	if data.endID != "session-a" || data.endRevision != 1 || relay.ended != "session-a" {
		t.Fatalf("revocation fenced %q/%d relay=%q", data.endID, data.endRevision, relay.ended)
	}
	credential := base64.RawURLEncoding.EncodeToString([]byte{1})
	if status, err := service.DeviceSessionPairingStatus(context.Background(), credential, "host-1", "claim-1"); err != nil || status != "terminal" {
		t.Fatalf("pairing status = %q, %v", status, err)
	}
	if _, err := service.DeviceSessionPairingStatus(context.Background(), "not base64!", "host-1", "claim-1"); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("malformed credential error = %v", err)
	}
	data.current.AuthorityRevision = "stale"
	if _, err := service.DeviceSessionPairingStatus(context.Background(), credential, "host-1", "claim-1"); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("stale revision error = %v", err)
	}
	data.current.AuthorityRevision = "rev-1"
	data.refusal = store.ErrNotFound
	if _, err := service.DeviceSessionPairingStatus(context.Background(), credential, "host-1", "claim-1"); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("missing session error = %v", err)
	}
}
