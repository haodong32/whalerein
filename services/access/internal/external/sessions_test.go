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
		encode func(string) string
	}{
		{"authority", func(a *whalereinv1.ExternalAuthorization) { a.EnrollmentRevision = "stale" }, nil},
		{"environment", func(a *whalereinv1.ExternalAuthorization) { a.Precondition = "other" }, nil},
		{"region", func(a *whalereinv1.ExternalAuthorization) { a.RegionId = "other-region" }, nil},
		{"audience", func(a *whalereinv1.ExternalAuthorization) { a.Audience = "https://other.fixture.test" }, nil},
		{"purpose", func(a *whalereinv1.ExternalAuthorization) { a.Purpose = PurposeHostEnrollment }, nil},
		{"session", func(a *whalereinv1.ExternalAuthorization) { a.OperationId = "other id" }, nil},
		{"digest", func(a *whalereinv1.ExternalAuthorization) { a.Nonce = []byte("short") }, nil},
		{"duration", func(a *whalereinv1.ExternalAuthorization) {
			a.ExpiresAtUnixMs = a.IssuedAtUnixMs + int64(MaxDeviceSessionLifetime) + 1000
		}, nil},
		{"issue-time", func(a *whalereinv1.ExternalAuthorization) { a.IssuedAtUnixMs += 1000 }, nil},
		{"revision", func(a *whalereinv1.ExternalAuthorization) { a.ExpectedRevision = "0" }, nil},
		{"Device key", func(a *whalereinv1.ExternalAuthorization) { a.DevicePublicKeys = nil }, nil},
		{"proof key", func(a *whalereinv1.ExternalAuthorization) { a.SessionProofPublicKey = nil }, nil},
		{"Host scope", func(a *whalereinv1.ExternalAuthorization) { a.HostId = "host" }, nil},
		// A lenient RawURLEncoding decoder accepts the padded spelling of the
		// same signed bytes; Strict must reject it before any verification.
		{"non-canonical base64", func(*whalereinv1.ExternalAuthorization) {}, func(s string) string { return s + "=" }},
	} {
		t.Run(mutation.name, func(t *testing.T) {
			a := authorization()
			mutation.change(a)
			token := token(a)
			if mutation.encode != nil {
				token = mutation.encode(token)
			}
			if _, err := service.VerifySessionPermit(token, issued); !errors.Is(err, ErrAuthorizationMismatch) {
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
	expectedDigest, err := PermitDigest(valid)
	if err != nil {
		t.Fatal(err)
	}
	if permission.ID != sessionID || permission.Revision != 2 || permission.DeviceID != "device-a" ||
		permission.WorkspaceID == "" || !permission.ExpiresAt.Equal(expires) ||
		string(permission.CredentialHash) != string(expectedDigest) ||
		len(permission.ProofPublicKey) != ed25519.PublicKeySize ||
		permission.KeyFingerprint != identity.Fingerprint(make([]byte, identity.PublicKeySize)) {
		t.Fatalf("verified permission = %+v", permission)
	}
	if _, err := service.VerifySessionPermit(valid, expires.Add(time.Second)); !errors.Is(err, ErrAuthorizationExpired) {
		t.Fatalf("expired token error = %v", err)
	}
}

// Logout keeps the durable regional fence even when the connected relay
// remains unavailable and applies only to the original session.
func TestDeviceSessionRevocationPersistsBeforeRelayAcknowledgment(t *testing.T) {
	data := &sessionFixture{}
	relay := &sessionEnforcerFixture{refusal: errors.New("relay unavailable")}
	service := &Service{}
	configureDeviceSessions(service, data, relay, true)
	ctx := context.Background()
	if err := service.RevokeDeviceSession(ctx, "session-a", 0); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("invalid revision: %v", err)
	}
	if err := service.RevokeDeviceSession(ctx, "session-a", 3); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("expected pending enforcement: %v", err)
	}
	if data.endID != "session-a" || data.endRevision != 3 || relay.ended != data.endID {
		t.Fatal("wrong session revocation fence or relay scope")
	}
	relay.refusal = nil
	if err := service.RevokeDeviceSession(ctx, "session-a", 3); err != nil {
		t.Fatalf("retry could not confirm enforcement: %v", err)
	}
}

// TestSessionPermitDigestIsCanonical covers M2: the stored digest covers the
// decoded protobuf bytes and the strict decoder rejects a second spelling that
// only a lenient decoder would map to the same permit.
func TestSessionPermitDigestIsCanonical(t *testing.T) {
	canonical, err := PermitDigest("AQ")
	if err != nil || string(canonical) != string(HashBytes([]byte{1})) {
		t.Fatalf("canonical digest = %x, %v", canonical, err)
	}
	// "AR" carries non-zero trailing bits: only a lenient decoder accepts it.
	if _, err := PermitDigest("AR"); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("non-canonical encoding accepted: %v", err)
	}
	if _, err := PermitDigest("AQ=="); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("padded encoding accepted: %v", err)
	}
}

// TestNonCanonicalPermitIsRejectedAtVerification proves the strict decode runs
// before signature verification, so an alternate spelling never reaches the
// trusted path.
func TestNonCanonicalPermitIsRejectedAtVerification(t *testing.T) {
	const sessionID, env, authority = "session-a", "local", "rev-1"
	signer := newIssuer(t, "region-key", issued.Add(-time.Hour), issued.Add(time.Hour))
	trust := trustFor(signer)
	trust.SessionEnvironment, trust.SessionAuthorityRevision = env, authority
	service := &Service{trust: trust, now: func() time.Time { return issued }}
	a := baseAuth(trust.Issuer)
	a.Purpose, a.OperationId = PurposeDeviceSession, sessionID
	a.HostId, a.Precondition = "", env
	a.EnrollmentRevision, a.ExpectedRevision = authority, "2"
	a.DeviceId, a.DevicePublicKeys = "device-a", [][]byte{make([]byte, identity.PublicKeySize)}
	a.SessionProofPublicKey = make([]byte, ed25519.PublicKeySize)
	digest := sha256.Sum256([]byte("fixture credentials"))
	a.Nonce = digest[:]
	signer.authorize(t, a)
	raw, err := proto.Marshal(a)
	if err != nil {
		t.Fatal(err)
	}
	valid := base64.RawURLEncoding.EncodeToString(raw)
	if _, err := service.VerifySessionPermit(valid, issued); err != nil {
		t.Fatalf("canonical permit refused: %v", err)
	}
	if _, err := service.VerifySessionPermit(valid+"=", issued); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("padded permit accepted: %v", err)
	}
}
