package ws

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// permitDeps is the minimal complete dependency set for an external-mode
// service that only verifies session permits. Real deps are exercised in the
// external package; here the transport authenticator must run the production
// VerifySessionPermit instead of a hand-rolled token table.
type permitDeps struct{}

// Compile-time contract: permitDeps satisfies the required external.Store
// surface, including the removal-fence methods that cannot be skipped.
var _ external.Store = permitDeps{}

func (permitDeps) AdmitOperation(_ context.Context, operation store.ExternalOperation) (store.ExternalOperation, bool, error) {
	return operation, false, nil
}

func (permitDeps) EnrollHost(_ context.Context, _ store.ExternalOperation, _ store.ExternalEnrollment) (store.ExternalEnrollment, string, bool, error) {
	return store.ExternalEnrollment{}, "", false, nil
}

func (permitDeps) Enrollment(context.Context, string) (store.ExternalEnrollment, error) {
	return store.ExternalEnrollment{}, store.ErrNotFound
}

func (permitDeps) Operation(context.Context, string) (store.ExternalOperation, error) {
	return store.ExternalOperation{}, store.ErrNotFound
}

func (permitDeps) MarkEnrollmentReady(context.Context, string, time.Time) (store.ExternalEnrollment, bool, error) {
	return store.ExternalEnrollment{}, false, nil
}

func (permitDeps) DisableEnrollmentWithTarget(context.Context, string, string, *store.RemovalTarget, time.Time) (store.DisabledEnrollment, error) {
	return store.DisabledEnrollment{}, nil
}

func (permitDeps) MarkRemovalEnforcedAt(context.Context, string, *store.ConnectionRef, time.Time) error {
	return nil
}

func (permitDeps) RecordForeignHostRemoval(context.Context, string, string, *store.RemovalTarget, time.Time) error {
	return errors.New("permitDeps: foreign host removal tombstone is not supported")
}

func (permitDeps) TargetBootstrapRemovalCover(context.Context, string, string, string) (bool, error) {
	return false, errors.New("permitDeps: target bootstrap removal cover is not supported")
}

func (permitDeps) ReplaceHostCredential(context.Context, store.ExternalOperation) (store.ExternalEnrollment, string, error) {
	return store.ExternalEnrollment{}, "", nil
}

func (permitDeps) BootstrapHostCredential(context.Context, store.ExternalOperation, store.ExternalEnrollment) (store.ExternalEnrollment, string, error) {
	return store.ExternalEnrollment{}, "", nil
}

func (permitDeps) ConsumeHostProofNonce(context.Context, []byte, string, time.Time) (bool, error) {
	return true, nil
}

func (permitDeps) DisableHostScope(context.Context, store.RevocationScope) (store.EnforcementReceipt, error) {
	return store.EnforcementReceipt{}, nil
}

func (permitDeps) ClaimCloud(context.Context, *whalereinv1.PairingClaimRequest, pairing.CloudScope) (*whalereinv1.PairingClaimResponse, error) {
	return nil, errors.New("pairing is not used")
}

func (permitDeps) CloudDeviceGrantStatus(context.Context, string, string, string) (string, error) {
	return "", nil
}

func (permitDeps) BeginCloudDeviceRevocation(context.Context, string, string, string, time.Time) (store.CloudDeviceRevocation, error) {
	return store.CloudDeviceRevocation{}, nil
}

func (permitDeps) CompleteCloudDeviceRevocationAt(context.Context, string, string, int64, *store.ConnectionRef, time.Time) error {
	return nil
}

func (permitDeps) ClearCloudDeviceRevocation(context.Context, string, string, string, int64) error {
	return nil
}

func (permitDeps) EnforceRevocationScope(context.Context, store.RevocationScope) (store.EnforcementReceipt, error) {
	return store.EnforcementReceipt{}, nil
}

func (permitDeps) HostClientIDs(context.Context, string, string, string) ([]string, error) {
	return nil, nil
}

func (permitDeps) PublishAndAwait(context.Context, string, *whalereinv1.HostRequest, time.Duration) (*whalereinv1.HostResult, error) {
	return nil, errors.New("host probe is not used")
}

func (permitDeps) HostPresence(string) (bool, bool) { return false, false }

func (permitDeps) AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error {
	return nil
}

func (permitDeps) RevokeDeviceSession(context.Context, string, int64) error { return nil }

func (permitDeps) DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error) {
	return store.DeviceSession{}, store.ErrNotFound
}

func (permitDeps) DeviceSessionPairingStatus(context.Context, store.DeviceSession, string, string) (string, error) {
	return "", store.ErrNotFound
}

func (permitDeps) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return map[string]bool{"h": true}, nil
}

// permitSessionEnforcer applies the durable session fence to live sockets, the
// same way the production wiring does.
type permitSessionEnforcer struct{ server *Server }

func (e permitSessionEnforcer) EndDeviceSession(context.Context, string) error {
	e.server.KickSession("s1")
	return nil
}

// permitAuthenticator adapts the production external-mode verifier to the
// transport authenticator. A REAUTH therefore goes through the real permit
// signature, scope, expiry, region and audience checks.
type permitAuthenticator struct{ service *external.Service }

func (a *permitAuthenticator) AuthenticateDeviceToken(_ context.Context, token string) (DeviceIdentity, error) {
	session, err := a.service.VerifySessionPermit(token, time.Now())
	if err != nil {
		return DeviceIdentity{}, ErrUnauthorized
	}
	return DeviceIdentity{DeviceID: session.DeviceID, SessionID: session.ID, ExpiresAt: session.ExpiresAt}, nil
}

func (a *permitAuthenticator) AuthorizeHost(context.Context, DeviceIdentity, string) error {
	return nil
}

func (a *permitAuthenticator) AuthenticateHost(context.Context, string, string) (HostIdentity, error) {
	return HostIdentity{}, ErrUnauthorized
}

type permitIssuer struct {
	trust external.Trust
	key   ed25519.PrivateKey
}

func newPermitIssuer(t *testing.T) permitIssuer {
	t.Helper()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	return permitIssuer{
		key: private,
		trust: external.Trust{
			Issuer:                   "fixture://issuer/a",
			ServiceIdentity:          "https://access.fixture.test",
			Region:                   "fixture-a",
			SessionEnvironment:       "local",
			SessionAuthorityRevision: "rev-1",
			ClockSkew:                5 * time.Second,
			Keys: []external.VerificationKey{{
				ID: "issuer-1", PublicKey: public,
				NotBefore: now.Add(-time.Hour), NotAfter: now.Add(time.Hour),
			}},
		},
	}
}

// mint builds and signs one permit exactly as Central would.
func (i permitIssuer) mint(t *testing.T, sessionID, deviceID string, lifetime time.Duration) string {
	t.Helper()
	now := time.Now()
	authorization := &whalereinv1.ExternalAuthorization{
		AuthVersion:           external.AuthVersion,
		AuthorizationId:       "auth-1",
		Issuer:                i.trust.Issuer,
		Audience:              i.trust.ServiceIdentity,
		Purpose:               external.PurposeDeviceSession,
		WorkspaceId:           "ws-1",
		RegionId:              i.trust.Region,
		OperationId:           sessionID,
		EnrollmentRevision:    i.trust.SessionAuthorityRevision,
		Precondition:          i.trust.SessionEnvironment,
		ExpectedRevision:      "2",
		DeviceId:              deviceID,
		DevicePublicKeys:      [][]byte{make([]byte, identity.PublicKeySize)},
		SessionProofPublicKey: make([]byte, ed25519.PublicKeySize),
		IssuedAtUnixMs:        now.Add(-time.Second).UnixMilli(),
		ExpiresAtUnixMs:       now.Add(lifetime).UnixMilli(),
		KeyId:                 "issuer-1",
		Nonce:                 make([]byte, sha256.Size),
	}
	authorization.Signature = ed25519.Sign(i.key, []byte(external.CanonicalInput(authorization)))
	raw, err := proto.Marshal(authorization)
	if err != nil {
		t.Fatal(err)
	}
	return base64.RawURLEncoding.EncodeToString(raw)
}

func newPermitServer(t *testing.T) (*Server, permitIssuer, *external.Service) {
	t.Helper()
	issuer := newPermitIssuer(t)
	authenticator := &permitAuthenticator{}
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		authenticator, authenticator, nil)
	if err != nil {
		t.Fatal(err)
	}
	service, err := external.New(external.Dependencies{
		Trust:                 issuer.trust,
		Store:                 permitDeps{},
		HostEnforcer:          permitDeps{},
		DevicePairing:         permitDeps{},
		DeviceGrants:          permitDeps{},
		DeviceEnforcer:        permitDeps{},
		HostClientProbe:       permitDeps{},
		DeviceSessions:        permitDeps{},
		DeviceSessionEnforcer: permitSessionEnforcer{server: server},
	})
	if err != nil {
		t.Fatal(err)
	}
	authenticator.service = service
	return server, issuer, service
}

// TestReauthRunsTheRealSessionPermitVerifier proves the transport refresh path
// is wired through external.VerifySessionPermit: a renewed permit for the same
// session survives, while a correctly signed permit for another Device is
// refused after verification.
func TestReauthRunsTheRealSessionPermitVerifier(t *testing.T) {
	server, issuer, service := newPermitServer(t)
	url := newTestURL(t, server)

	valid := issuer.mint(t, "s1", "d1", 4*time.Minute)
	renewed := issuer.mint(t, "s1", "d1", 4*time.Minute)

	first := dial(t, url, valid)
	waitConnections(t, server, 1)
	writeFrame(t, first, Frame{Type: TypeReauth, Body: []byte(renewed)})
	writeFrame(t, first, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d1/event"})
	if ack := readFrame(t, first, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("renewed permit was not accepted: %+v", ack)
	}
	_ = first.CloseNow()

	foreign := issuer.mint(t, "s1", "d2", 4*time.Minute)
	second := dial(t, url, valid)
	waitConnections(t, server, 1)
	writeFrame(t, second, Frame{Type: TypeReauth, Body: []byte(foreign)})
	if code := closeCode(t, second); code != CloseReauthFailed {
		t.Fatalf("permit for another Device closed with %d, want %d", code, CloseReauthFailed)
	}

	// A malformed or unsigned refresh must not be accepted either.
	third := dial(t, url, valid)
	waitConnections(t, server, 1)
	writeFrame(t, third, Frame{Type: TypeReauth, Body: []byte("not-a-permit")})
	if code := closeCode(t, third); code != CloseReauthFailed {
		t.Fatalf("invalid permit closed with %d, want %d", code, CloseReauthFailed)
	}

	// A revocation that lands mid-connection closes the live socket through the
	// durable session fence.
	fourth := dial(t, url, valid)
	waitConnections(t, server, 1)
	if err := service.RevokeDeviceSession(context.Background(), "s1", 2); err != nil {
		t.Fatalf("revoke: %v", err)
	}
	if code := closeCode(t, fourth); code != CloseRevoked {
		t.Fatalf("revoked session closed with %d, want %d", code, CloseRevoked)
	}
}
