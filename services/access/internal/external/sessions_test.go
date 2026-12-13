package external

import (
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

type sessionFixture struct {
	current     store.DeviceSession
	endID       string
	endRevision int64
	refusal     error
}

func (*sessionFixture) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return nil, nil
}

func (f *sessionFixture) RevokeDeviceSession(_ context.Context, id string, rev int64) error {
	f.endID, f.endRevision = id, rev
	return f.refusal
}

func (f *sessionFixture) DeviceSessionByCredential(_ context.Context, digest []byte, _ time.Time) (store.DeviceSession, error) {
	if string(digest) != string(f.current.CredentialHash) {
		return store.DeviceSession{}, store.ErrNotFound
	}
	return f.current, f.refusal
}

func (f *sessionFixture) DeviceSessionPairingStatus(_ context.Context, permission store.DeviceSession, _, _ string) (string, error) {
	if permission.ID != f.current.ID {
		return "", store.ErrNotFound
	}
	return "terminal", nil
}

type sessionEnforcerFixture struct {
	ended   string
	refusal error
}

func (f *sessionEnforcerFixture) EndDeviceSession(_ context.Context, id string) error {
	f.ended = id
	return f.refusal
}

// The permit is verified entirely locally: signature, audience, environment,
// authority revision, region, Device key, proof key, lifetime and clock skew.
func TestSessionPermitVerifiesEveryScopeLocally(t *testing.T) {
	const sessionID, env, authority = "session-a", "local", "rev-1"
	signer := newIssuer(t, "region-key", issued.Add(-time.Hour), issued.Add(time.Hour))
	trust := trustFor(signer)
	trust.SessionEnvironment, trust.SessionAuthorityRevision = env, authority
	service := &Service{trust: trust, now: func() time.Time { return issued }}
	digest := sha256.Sum256([]byte("fixture credentials"))
	authorization := func() *whalereinv1.ExternalAuthorization {
		a := baseAuth(trust.Issuer)
		a.Purpose, a.OperationId = PurposeDeviceSession, sessionID
		a.HostId, a.Precondition = "", env
		a.EnrollmentRevision, a.ExpectedRevision = authority, "2"
		a.DeviceId, a.DevicePublicKeys = "device-a", [][]byte{make([]byte, identity.PublicKeySize)}
		a.SessionProofPublicKey = make([]byte, ed25519.PublicKeySize)
		a.Nonce = digest[:]
		return a
	}
	token := func(a *whalereinv1.ExternalAuthorization) string {
		signer.authorize(t, a)
		raw, err := proto.Marshal(a)
		if err != nil {
			t.Fatal(err)
		}
		return base64.RawURLEncoding.EncodeToString(raw)
	}

	for _, mutation := range []struct {
		name   string
		change func(*whalereinv1.ExternalAuthorization)
	}{
		{"authority", func(a *whalereinv1.ExternalAuthorization) { a.EnrollmentRevision = "stale" }},
		{"environment", func(a *whalereinv1.ExternalAuthorization) { a.Precondition = "other" }},
		{"session", func(a *whalereinv1.ExternalAuthorization) { a.OperationId = "other id" }},
		{"digest", func(a *whalereinv1.ExternalAuthorization) { a.Nonce = []byte("short") }},
		{"duration", func(a *whalereinv1.ExternalAuthorization) {
			a.ExpiresAtUnixMs = a.IssuedAtUnixMs + int64(MaxDeviceSessionLifetime) + 1000
		}},
		{"issue-time", func(a *whalereinv1.ExternalAuthorization) { a.IssuedAtUnixMs += 1000 }},
		{"revision", func(a *whalereinv1.ExternalAuthorization) { a.ExpectedRevision = "0" }},
		{"Device key", func(a *whalereinv1.ExternalAuthorization) { a.DevicePublicKeys = nil }},
		{"proof key", func(a *whalereinv1.ExternalAuthorization) { a.SessionProofPublicKey = nil }},
		{"Host scope", func(a *whalereinv1.ExternalAuthorization) { a.HostId = "host" }},
	} {
		t.Run(mutation.name, func(t *testing.T) {
			a := authorization()
			mutation.change(a)
			if _, err := service.VerifySessionPermit(token(a), issued); !errors.Is(err, ErrAuthorizationMismatch) {
				t.Fatalf("successful or misclassified validation: %v", err)
			}
		})
	}

	if _, err := service.VerifySessionPermit("not base64!", issued); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatal("malformed token was accepted")
	}
	tampered := authorization()
	valid := token(tampered)
	raw, err := base64.RawURLEncoding.DecodeString(valid)
	if err != nil {
		t.Fatal(err)
	}
	claim := &whalereinv1.ExternalAuthorization{}
	if err := proto.Unmarshal(raw, claim); err != nil {
		t.Fatal(err)
	}
	claim.ExpectedRevision = "9"
	raw, err = proto.Marshal(claim)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := service.VerifySessionPermit(base64.RawURLEncoding.EncodeToString(raw), issued); !errors.Is(err, ErrAuthorizationSignature) {
		t.Fatalf("tampered token error = %v", err)
	}

	permission, err := service.VerifySessionPermit(valid, issued)
	if err != nil {
		t.Fatal(err)
	}
	if permission.ID != sessionID || permission.Revision != 2 || permission.DeviceID != "device-a" ||
		permission.WorkspaceID == "" || !permission.ExpiresAt.Equal(expires) ||
		string(permission.CredentialHash) != string(HashBytes([]byte(valid))) ||
		len(permission.ProofPublicKey) != ed25519.PublicKeySize ||
		permission.KeyFingerprint != identity.Fingerprint(make([]byte, identity.PublicKeySize)) {
		t.Fatalf("verified permission = %+v", permission)
	}
	if _, err := service.VerifySessionPermit(valid, expires.Add(time.Second)); !errors.Is(err, ErrAuthorizationExpired) {
		t.Fatalf("expired token error = %v", err)
	}
}

// Logout keeps the durable regional fence even when the connected broker
// remains unavailable and applies only to the original session.
func TestDeviceSessionRevocationPersistsBeforeBrokerAcknowledgment(t *testing.T) {
	data := &sessionFixture{}
	broker := &sessionEnforcerFixture{refusal: errors.New("broker unavailable")}
	service := &Service{}
	configureDeviceSessions(service, data, broker, true)
	ctx := context.Background()
	if err := service.RevokeDeviceSession(ctx, "session-a", 0); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("invalid revision: %v", err)
	}
	if err := service.RevokeDeviceSession(ctx, "session-a", 3); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("expected pending enforcement: %v", err)
	}
	if data.endID != "session-a" || data.endRevision != 3 || broker.ended != data.endID {
		t.Fatal("wrong session revocation fence or broker scope")
	}
	broker.refusal = nil
	if err := service.RevokeDeviceSession(ctx, "session-a", 3); err != nil {
		t.Fatalf("retry could not confirm enforcement: %v", err)
	}
}
