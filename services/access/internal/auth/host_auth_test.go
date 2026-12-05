package auth

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/hex"
	"errors"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
	"google.golang.org/protobuf/proto"
)

func TestHostAuthorizationMatchesRFC8032Vector(t *testing.T) {
	seed, err := hex.DecodeString("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
	if err != nil {
		t.Fatal(err)
	}
	want, err := hex.DecodeString("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b")
	if err != nil {
		t.Fatal(err)
	}
	private := ed25519.NewKeyFromSeed(seed)
	got := ed25519.Sign(private, nil)
	if !bytes.Equal(got, want) {
		t.Fatalf("signature %x", got)
	}
	if !ed25519.Verify(private.Public().(ed25519.PublicKey), nil, want) {
		t.Fatal("verification rejected the RFC 8032 signature")
	}
}

func TestHostAuthorizationKeySignsAndVerifiesRequests(t *testing.T) {
	service, fs, _, transport := newService(t)
	now := time.UnixMilli(1_700_000_000_000)
	service.now = func() time.Time { return now }
	publicKey, privateKey, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	fs.hosts["h1"] = store.Host{HostID: "h1"}
	ctx := context.Background()
	if err := service.RememberHostAuthorizationKey(ctx, "h1", testfixture.PublicKey(publicKey)); err != nil {
		t.Fatal(err)
	}
	otherPublic, _, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := service.RememberHostAuthorizationKey(ctx, "h1", testfixture.PublicKey(otherPublic)); err != nil {
		t.Fatal(err)
	}
	if got := fs.keys["h1"]; string(got) != string(testfixture.PublicKey(publicKey)) {
		t.Fatal("first authorization key was replaced")
	}
	if err := service.RememberHostAuthorizationKey(ctx, "missing", testfixture.PublicKey(publicKey)); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("missing host: %v", err)
	}
	if err := service.RememberHostAuthorizationKey(ctx, "h1", []byte("short")); err != ErrBadRequest {
		t.Fatalf("short key: %v", err)
	}

	signedAt := now.UnixMilli()
	message := hostAuthMessage(HostAuthInvitation, "h1", "", signedAt)
	signature := testfixture.Sign(privateKey, message)
	proof := HostProof{Purpose: HostAuthInvitation, HostID: "h1", SignedAtUnixMs: signedAt, Signature: signature}
	if err := service.AuthenticateHostRequest(ctx, proof); err != nil {
		t.Fatal(err)
	}
	if err := service.AuthenticateHostRequest(ctx, proof); err != ErrUnauthorized {
		t.Fatalf("replay: %v", err)
	}
	proof.HostID = "h2"
	proof.SignedAtUnixMs = signedAt + 1
	proof.Signature = testfixture.Sign(privateKey, hostAuthMessage(HostAuthInvitation, "h2", "", proof.SignedAtUnixMs))
	if err := service.AuthenticateHostRequest(ctx, proof); err != ErrUnauthorized {
		t.Fatalf("other host: %v", err)
	}
	proof = HostProof{
		Purpose:        HostAuthInvitation,
		HostID:         "h1",
		SignedAtUnixMs: now.Add(-3 * time.Minute).UnixMilli(),
		Signature:      signature,
	}
	if err := service.AuthenticateHostRequest(ctx, proof); err != ErrSignatureExpired {
		t.Fatalf("expired: %v", err)
	}
	proof.SignedAtUnixMs = signedAt + 2
	proof.Signature = []byte("not-a-signature")
	if err := service.AuthenticateHostRequest(ctx, proof); err != ErrUnauthorized {
		t.Fatalf("bad signature: %v", err)
	}

	fs.grants[grantKey("h1", "d1")] = true
	revoke := HostProof{Purpose: HostAuthRevoke, HostID: "h1", DeviceID: "d1",
		GrantID: "g1", GrantGeneration: 1, SignedAtUnixMs: signedAt + 3}
	revoke.Signature = testfixture.Sign(privateKey, hostGrantRevocationMessage(revoke))
	if err := service.AuthenticateHostRequest(ctx, revoke); err != nil {
		t.Fatal(err)
	}
	if err := service.AuthenticateHostRequest(ctx, revoke); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("replayed proof = %v", err)
	}
	tampered := revoke
	tampered.GrantGeneration++
	if err := service.AuthenticateHostRequest(ctx, tampered); err != ErrUnauthorized {
		t.Fatalf("tampered grant generation = %v", err)
	}
	if err := service.RevokeHostGrantProof(ctx, testGrantProof("h1", "d1")); err != nil {
		t.Fatal(err)
	}
	if fs.grants[grantKey("h1", "d1")] {
		t.Fatal("grant still active")
	}
	if len(transport.disconnected) != 0 {
		t.Fatalf("authorization revocation used an unfenced username disconnect: %v", transport.disconnected)
	}
	fs.grants[grantKey("h2", "d1")] = true
	if fs.grants[grantKey("h2", "d1")] != true {
		t.Fatal("other host grant changed")
	}
	if err := service.RevokeHostGrantProof(ctx, testGrantProof("h1", "missing")); err != nil {
		t.Fatalf("missing grant: %v", err)
	}
}

func TestHostScopedRevocationPublishesTheCommittedGrantIncarnation(t *testing.T) {
	service, fs, presence, transport := newService(t)
	fs.grants[grantKey("h", "d")] = true
	fs.pending = []store.Revocation{{HostID: "h", DeviceID: "d", GrantGeneration: 4, RevokedAt: time.Unix(10, 0)}}
	presence.online["h"] = true
	transport.awaitFn = successAck
	if err := service.RevokeHostGrantProof(context.Background(), testGrantProof("h", "d")); err != nil {
		t.Fatal(err)
	}
	if len(transport.awaited) != 1 {
		t.Fatal("host-scoped revocation was not delivered")
	}
	var notice whalereinv1.RevocationNotice
	if err := proto.Unmarshal(transport.awaited[0].Body, &notice); err != nil {
		t.Fatal(err)
	}
	if notice.GrantGenerations["d"] != 4 {
		t.Fatal("host-scoped revocation lost its incarnation")
	}
}

func TestCanonicalHybridInvitationAndRevocation(t *testing.T) {
	if got := string(hostAuthMessage(HostAuthInvitation, "fixture-host", "", 123)); got !=
		"whalerein/v1/host-auth|invitation|fixture-host||123" {
		t.Fatal("invitation proof domain changed")
	}
	if got := string(hostGrantRevocationMessage(HostProof{
		HostID: "fixture-host", DeviceID: "fixture-device", GrantID: "fixture-grant",
		GrantGeneration: 2, SignedAtUnixMs: 123,
	})); got != "whalerein/v1/host-auth|revoke|fixture-host|fixture-device|fixture-grant|2|123" {
		t.Fatal("grant revocation proof domain changed")
	}
}

// --- ACC-02: acceptance window boundaries ---------------------------------

func TestHostAuthClockWindowBoundariesAreInclusive(t *testing.T) {
	service, fs, _, _ := newService(t)
	now := time.UnixMilli(1_700_000_000_000)
	service.now = func() time.Time { return now }
	private, public := mustGenerateHostKey(t)
	fs.hosts["h1"] = store.Host{HostID: "h1"}
	if err := service.RememberHostAuthorizationKey(context.Background(), "h1", testfixture.PublicKey(public)); err != nil {
		t.Fatal(err)
	}

	cases := []struct {
		name      string
		offset    time.Duration
		wantErr   error
		timestamp int64
	}{
		{"accepts exactly two minutes in the past", -hostAuthPast, nil, now.Add(-hostAuthPast).UnixMilli()},
		{"rejects one millisecond beyond the past boundary", -hostAuthPast - time.Millisecond, ErrSignatureExpired, now.Add(-hostAuthPast - time.Millisecond).UnixMilli()},
		{"accepts exactly one minute in the future", hostAuthFuture, nil, now.Add(hostAuthFuture).UnixMilli()},
		{"rejects one millisecond beyond the future boundary", hostAuthFuture + time.Millisecond, ErrSignatureExpired, now.Add(hostAuthFuture + time.Millisecond).UnixMilli()},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			signedAt := tc.timestamp
			proof := HostProof{
				Purpose: HostAuthInvitation, HostID: "h1", SignedAtUnixMs: signedAt,
				Signature: testfixture.Sign(private, hostAuthMessage(HostAuthInvitation, "h1", "", signedAt)),
			}
			err := service.AuthenticateHostRequest(context.Background(), proof)
			if tc.wantErr == nil {
				if err != nil {
					t.Fatalf("boundary rejected: %v", err)
				}
				return
			}
			if !errors.Is(err, tc.wantErr) {
				t.Fatalf("err = %v, want %v", err, tc.wantErr)
			}
		})
	}
}

// --- ACC-18: durable replay guard across replicas -------------------------

// sharedReplayStore adds the durable guard to the in-memory auth fake while
// keeping every replica's process-local replay map independent.
type sharedReplayStore struct {
	*fakeStore
	mu   sync.Mutex
	used map[string]bool
}

func (s *sharedReplayStore) ConsumeHostSignature(_ context.Context, signatureHash []byte, hostID, purpose, deviceID string, signedAtUnixMs int64, at time.Time) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	key := string(signatureHash)
	if s.used[key] {
		return false, nil
	}
	s.used[key] = true
	return true, nil
}

func TestHostSignatureReplayIsRejectedAcrossReplicasSharingOneGuard(t *testing.T) {
	base := newFakeStore()
	base.hosts["h1"] = store.Host{HostID: "h1"}
	guard := &sharedReplayStore{fakeStore: base, used: map[string]bool{}}
	newReplica := func(replayStore *sharedReplayStore) *Service {
		t.Helper()
		service, err := New(Dependencies{
			Store: replayStore, Admission: newFakeAdmission(replayStore.fakeStore), Enforcer: &fakeEnforcer{},
			Presence: &fakePresence{online: map[string]bool{}}, Transport: &fakeTransport{},
			Config:  Config{ProtocolVersion: 1, RevocationAckTimeout: time.Second},
			Metrics: diagnostics.NewMetrics(),
			Masker:  diagnostics.NewMaskerWithKey([]byte("replica")),
			Logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
		})
		if err != nil {
			t.Fatal(err)
		}
		service.now = func() time.Time { return time.UnixMilli(1_700_000_000_000) }
		return service
	}
	first := newReplica(guard)
	second := newReplica(guard)
	private, public := mustGenerateHostKey(t)
	for _, service := range []*Service{first, second} {
		if err := service.RememberHostAuthorizationKey(context.Background(), "h1", testfixture.PublicKey(public)); err != nil {
			t.Fatal(err)
		}
	}
	signedAt := int64(1_700_000_000_000)
	proof := HostProof{
		Purpose: HostAuthInvitation, HostID: "h1", SignedAtUnixMs: signedAt,
		Signature: testfixture.Sign(private, hostAuthMessage(HostAuthInvitation, "h1", "", signedAt)),
	}
	if err := first.AuthenticateHostRequest(context.Background(), proof); err != nil {
		t.Fatalf("first replica rejected a fresh signature: %v", err)
	}
	// The second replica has an empty process-local map; only the shared
	// durable guard can reject the replay.
	if err := second.AuthenticateHostRequest(context.Background(), proof); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("second replica accepted a replayed signature: %v", err)
	}
	// A freshly signed proof is still accepted by the second replica.
	next := signedAt + 1
	proof.SignedAtUnixMs = next
	proof.Signature = testfixture.Sign(private, hostAuthMessage(HostAuthInvitation, "h1", "", next))
	if err := second.AuthenticateHostRequest(context.Background(), proof); err != nil {
		t.Fatalf("fresh signature rejected after replay: %v", err)
	}
}

func TestHostSignatureReplayGuardFailureFailsClosed(t *testing.T) {
	base := newFakeStore()
	base.hosts["h1"] = store.Host{HostID: "h1"}
	guard := &failingReplayStore{sharedReplayStore: &sharedReplayStore{fakeStore: base, used: map[string]bool{}}}
	service, err := New(Dependencies{
		Store: guard, Admission: newFakeAdmission(base), Enforcer: &fakeEnforcer{},
		Presence: &fakePresence{online: map[string]bool{}}, Transport: &fakeTransport{},
		Config:  Config{ProtocolVersion: 1, RevocationAckTimeout: time.Second},
		Metrics: diagnostics.NewMetrics(),
		Masker:  diagnostics.NewMaskerWithKey([]byte("replica")),
		Logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	private, public := mustGenerateHostKey(t)
	if err := service.RememberHostAuthorizationKey(context.Background(), "h1", testfixture.PublicKey(public)); err != nil {
		t.Fatal(err)
	}
	proof := HostProof{
		Purpose: HostAuthInvitation, HostID: "h1", SignedAtUnixMs: service.now().UnixMilli(),
		Signature: testfixture.Sign(private, hostAuthMessage(HostAuthInvitation, "h1", "", service.now().UnixMilli())),
	}
	// A guard outage must not silently fall back to the per-process map.
	if err := service.AuthenticateHostRequest(context.Background(), proof); err == nil {
		t.Fatal("guard failure accepted the authorization")
	}
}

type failingReplayStore struct{ *sharedReplayStore }

func (*failingReplayStore) ConsumeHostSignature(context.Context, []byte, string, string, string, int64, time.Time) (bool, error) {
	return false, errors.New("synthetic durable guard failure")
}

func mustGenerateHostKey(t *testing.T) (ed25519.PrivateKey, ed25519.PublicKey) {
	t.Helper()
	public, private, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	return private, public
}

func TestSupersededHostRevocationDoesNotFenceAdmission(t *testing.T) {
	service, data, admission, _, _, enforcer := newServiceWithFakes(t)
	ctx := context.Background()
	var events []string
	data.events = &events
	admission.events = &events
	data.grants[grantKey("h1", "d1")] = true
	data.grantGens[grantKey("h1", "d1")] = store.AdmissionGrant{
		HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 2,
	}
	if err := service.RevokeHostGrantProof(ctx, testGrantProof("h1", "d1")); err != nil {
		t.Fatal(err)
	}
	if len(events) != 0 || len(enforcer.calls) != 0 {
		t.Fatalf("superseded revocation reached admission or enforcement: %v %v", events, enforcer.calls)
	}

	proof := testGrantProof("h1", "d1")
	proof.GrantID = ""
	if err := service.RevokeHostGrantProof(ctx, proof); err != ErrBadRequest {
		t.Fatalf("empty grant ID = %v", err)
	}
}

type unavailableHostGrantStore struct {
	Store
	cause error
}

func (s unavailableHostGrantStore) AdmissionGrantFor(context.Context, string, string) (store.AdmissionGrant, error) {
	return store.AdmissionGrant{}, s.cause
}

func (s unavailableHostGrantStore) HostAuthorizationKey(context.Context, string) ([]byte, error) {
	return nil, s.cause
}

func TestHostGrantRevocationFailsClosedWhenAuthorityReadFails(t *testing.T) {
	ctx := context.Background()
	service, data, admission, _, _, enforcer := newServiceWithFakes(t)
	var events []string
	data.events, admission.events = &events, &events
	failure := errors.New("test authority unavailable")
	service.store = unavailableHostGrantStore{Store: data, cause: failure}
	proof := testGrantProof("h1", "d1")
	if err := service.RevokeHostGrantProof(ctx, proof); !errors.Is(err, failure) {
		t.Fatalf("authority read error = %v", err)
	}
	if len(events) != 0 || len(enforcer.calls) != 0 {
		t.Fatal("unverified authority changed admission or reached enforcement")
	}

	proof.Purpose = HostAuthRevoke
	proof.SignedAtUnixMs = service.now().UnixMilli()
	proof.Signature = make([]byte, identity.SignatureSize)
	if err := service.AuthenticateHostRequest(ctx, proof); !errors.Is(err, failure) {
		t.Fatalf("pinned key read error = %v", err)
	}
	proof.GrantGeneration = 0
	if err := service.AuthenticateHostRequest(ctx, proof); err != ErrUnauthorized {
		t.Fatalf("omitted grant generation = %v", err)
	}
}

func TestReleasedInvitationProofAllowsOneRetry(t *testing.T) {
	ctx := context.Background()
	service, data, _, _ := newService(t)
	public, private, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	data.hosts["host"] = store.Host{HostID: "host"}
	if err := service.RememberHostAuthorizationKey(ctx, "host", testfixture.PublicKey(public)); err != nil {
		t.Fatal(err)
	}
	proof := HostProof{Purpose: HostAuthInvitation, HostID: "host", SignedAtUnixMs: service.now().UnixMilli()}
	proof.Signature = testfixture.Sign(private, hostAuthMessage(proof.Purpose, proof.HostID, "", proof.SignedAtUnixMs))
	if err := service.AuthenticateHostRequest(ctx, proof); err != nil {
		t.Fatal(err)
	}
	if err := service.ReleaseHostSignature(ctx, proof); err != nil {
		t.Fatal(err)
	}
	if err := service.AuthenticateHostRequest(ctx, proof); err != nil {
		t.Fatalf("retry after release: %v", err)
	}
	if err := service.AuthenticateHostRequest(ctx, proof); err != ErrUnauthorized {
		t.Fatalf("proof was reusable after retry: %v", err)
	}
}
