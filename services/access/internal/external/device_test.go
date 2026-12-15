package external

import (
	"bytes"
	"context"
	"errors"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

type capturedClaim struct {
	scope *pairing.CloudScope
}

func (c *capturedClaim) ClaimCloud(_ context.Context, _ *whalereinv1.PairingClaimRequest, scope pairing.CloudScope) (*whalereinv1.PairingClaimResponse, error) {
	c.scope = &scope
	return &whalereinv1.PairingClaimResponse{}, nil
}

type testDeviceGrants struct {
	events      []string
	exists      bool
	begin       error
	fail        error
	enforced    bool
	applied     *store.ConnectionRef
	completedAt struct {
		generation int64
		reference  *store.ConnectionRef
	}
}

func (s *testDeviceGrants) CloudDeviceGrantStatus(context.Context, string, string, string) (string, error) {
	return "pending", nil
}

func (s *testDeviceGrants) BeginCloudDeviceRevocation(_ context.Context, _ string, hostID, deviceID string, _ time.Time) (store.CloudDeviceRevocation, error) {
	s.events = append(s.events, "record")
	if s.begin != nil {
		return store.CloudDeviceRevocation{}, s.begin
	}
	return store.CloudDeviceRevocation{
		HostID: hostID, DeviceID: deviceID, EnrollmentGeneration: 1,
		GrantGeneration: 3, Exists: s.exists, Enforced: s.enforced,
	}, nil
}

func (s *testDeviceGrants) CompleteCloudDeviceRevocationAt(_ context.Context, _ string, _ string, generation int64, applied *store.ConnectionRef, _ time.Time) error {
	s.events = append(s.events, "complete")
	s.completedAt.generation = generation
	s.completedAt.reference = applied
	return nil
}

func (s *testDeviceGrants) EnforceRevocationScope(_ context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	s.events = append(s.events, "enforce")
	if s.fail != nil {
		return store.EnforcementReceipt{Scope: scope}, s.fail
	}
	var applied []store.ScopeConnection
	if s.applied != nil {
		applied = []store.ScopeConnection{{Ref: *s.applied, ClientID: "whalerein-device-device"}}
	}
	return store.EnforcementReceipt{Scope: scope, Applied: applied, Absent: len(applied) == 0}, nil
}

func configureDeviceGrants(service *Service, claims DevicePairing, grants DeviceGrantStore, enforcer DeviceGrantEnforcer) {
	service.devicePairing, service.deviceGrants, service.deviceEnforcer = claims, grants, enforcer
}

func configureDeviceSessions(service *Service, data DeviceSessionStore, enforcer DeviceSessionEnforcer, required bool) {
	service.deviceSessions, service.sessionEnforcer, service.requireDeviceSession = data, enforcer, required
}

func TestCloudDevicePairingValidatesScopeBeforeNoise(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	req := h.request(t)
	configureDeviceGrants(h.service, nil, nil, nil)
	if _, err := h.service.PairDevice(ctx, nil, nil); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("unconfigured Device pairing returned %v", err)
	}
	if _, err := h.service.EnrollHost(ctx, req); err != nil {
		t.Fatal(err)
	}
	if _, _, err := h.data.MarkEnrollmentReady(ctx, req.HostId, issued); err != nil {
		t.Fatal(err)
	}
	data := &testDeviceGrants{}
	deviceClaim := &capturedClaim{}
	configureDeviceGrants(h.service, deviceClaim, data, data)
	a := proto.Clone(req.Authorization).(*whalereinv1.ExternalAuthorization)
	a.Purpose = PurposeDevicePairing
	a.AuthorizationId = "authorize-device"
	a.OperationId = "device-pairing-operation"
	a.EnrollmentRevision = "1"
	a.DeviceId = "new-device"
	a.DevicePublicKeys = [][]byte{bytes.Repeat([]byte{0x23}, identity.PublicKeySize)}
	claim := &whalereinv1.PairingClaimRequest{ClaimId: a.OperationId, DeviceId: a.DeviceId}
	for _, tc := range []struct {
		name string
		edit func(*whalereinv1.ExternalAuthorization)
		err  error
	}{
		{"issuer", func(a *whalereinv1.ExternalAuthorization) { a.Issuer = "other-issuer" }, ErrAuthorizationMismatch},
		{"audience", func(a *whalereinv1.ExternalAuthorization) { a.Audience = "https://other.fixture.test" }, ErrAuthorizationMismatch},
		{"region", func(a *whalereinv1.ExternalAuthorization) { a.RegionId = "other-region" }, ErrAuthorizationMismatch},
		{"purpose", func(a *whalereinv1.ExternalAuthorization) { a.Purpose = PurposeHostEnrollment }, ErrAuthorizationMismatch},
		{"workspace", func(a *whalereinv1.ExternalAuthorization) { a.WorkspaceId = "other-workspace" }, ErrAuthorizationMismatch},
		{"unknown Host", func(a *whalereinv1.ExternalAuthorization) { a.HostId = "other-host" }, ErrAuthorizationMismatch},
		{"ambiguous workspace", func(a *whalereinv1.ExternalAuthorization) { a.WorkspaceId = "workspace\n|other" }, ErrAuthorizationMismatch},
		{"operation", func(a *whalereinv1.ExternalAuthorization) { a.OperationId = "other-operation" }, ErrAuthorizationMismatch},
		{"revision", func(a *whalereinv1.ExternalAuthorization) { a.EnrollmentRevision = "2" }, ErrStaleRevision},
		{"host key", func(a *whalereinv1.ExternalAuthorization) { a.HostPublicKeys[0] = make([]byte, 32) }, ErrAuthorizationMismatch},
		{"device key", func(a *whalereinv1.ExternalAuthorization) { a.DevicePublicKeys[0] = []byte{1} }, ErrAuthorizationMismatch},
		{"future", func(a *whalereinv1.ExternalAuthorization) { a.IssuedAtUnixMs++ }, ErrAuthorizationMismatch},
		{"expiry", func(a *whalereinv1.ExternalAuthorization) { a.ExpiresAtUnixMs = issued.UnixMilli() }, ErrAuthorizationExpired},
	} {
		t.Run(tc.name, func(t *testing.T) {
			edited := proto.Clone(a).(*whalereinv1.ExternalAuthorization)
			tc.edit(edited)
			if _, err := h.service.PairDevice(ctx, h.signer.authorize(t, edited), claim); !errors.Is(err, tc.err) {
				t.Fatalf("got %v, want %v", err, tc.err)
			}
			if deviceClaim.scope != nil {
				t.Fatal("rejected scope reached the Noise transport")
			}
		})
	}
	if _, err := h.service.PairDevice(ctx, h.signer.authorize(t, a), claim); err != nil {
		t.Fatal(err)
	}
	scope := deviceClaim.scope
	if scope == nil || scope.OperationID != a.OperationId || !bytes.Equal(scope.HostKey, identity.PublicKey(req.HostSigningPublicKey, req.HostPqPublicKey)) ||
		!bytes.Equal(scope.DeviceKey, a.DevicePublicKeys[0]) {
		t.Fatal("Noise scope lost identity bindings")
	}
	if _, err := h.data.DisableEnrollmentWithTarget(ctx, req.HostId, "", nil, issued); err != nil {
		t.Fatal(err)
	}
	if _, err := h.service.PairDevice(ctx, a, claim); !errors.Is(err, ErrEnrollmentDisabled) {
		t.Fatalf("disabled Host paired a Device: %v", err)
	}
}

func TestCloudDeviceRevocationCompletesOnlyAfterEnforcement(t *testing.T) {
	h := newHarness(t)
	data := &testDeviceGrants{exists: true, fail: errors.New("line unavailable")}
	ctx := context.Background()
	configureDeviceGrants(h.service, nil, nil, nil)
	if _, err := h.service.DeviceGrantStatus(ctx, "workspace", "host", "device"); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("unconfigured status returned %v", err)
	}
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("unconfigured revocation returned %v", err)
	}
	configureDeviceGrants(h.service, nil, data, data)
	if state, err := h.service.DeviceGrantStatus(ctx, "workspace", "host", "device"); err != nil || state != "pending" {
		t.Fatalf("expected pending status, got %q, %v", state, err)
	}
	data.begin = store.ErrNotFound
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "unknown-host", "device"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("unexpected unknown host result: %v", err)
	}
	if got := len(data.events); got != 1 || data.events[0] != "record" {
		t.Fatalf("scope failure should stop enforcement, got %v", data.events)
	}
	data.begin, data.events = nil, nil
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("expected pending enforcement, got %v", err)
	}
	if got := len(data.events); got != 2 || data.events[0] != "record" || data.events[1] != "enforce" {
		t.Fatalf("unexpected event order %v", data.events)
	}
	data.fail = nil
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); err != nil {
		t.Fatal(err)
	}
	if got := len(data.events); got != 5 || data.events[4] != "complete" {
		t.Fatalf("unexpected event order %v", data.events)
	}
	data.events = nil
	data.exists = false
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "unpaired"); err != nil {
		t.Fatal(err)
	}
	if got := len(data.events); got != 2 || data.events[0] != "record" || data.events[1] != "complete" {
		t.Fatalf("pre-grant revocation should record a fence without a live line, got %v", data.events)
	}
}

func TestConsoleRevocationStaysPendingUntilTheRelayConfirmsTheFrozenScope(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	data := &testDeviceGrants{exists: true, fail: errors.New("relay timeout")}
	configureDeviceGrants(h.service, nil, data, data)

	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("expected a pending enforcement, got %v", err)
	}
	if len(data.events) != 2 || data.events[0] != "record" || data.events[1] != "enforce" {
		t.Fatalf("a lost acknowledgement must leave the receipt pending: %v", data.events)
	}

	// A successful retry re-issues exactly the frozen scope and records the
	// applied connection.
	reference := store.ConnectionRef{Epoch: "access-epoch", ID: 17}
	data.fail = nil
	data.applied = &reference
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); err != nil {
		t.Fatal(err)
	}
	if len(data.events) != 5 || data.events[4] != "complete" {
		t.Fatalf("retry did not confirm enforcement: %v", data.events)
	}
	if data.completedAt.generation != 1 {
		t.Fatalf("completion lost the frozen enrollment generation: %+v", data.completedAt)
	}
	if data.completedAt.reference == nil || *data.completedAt.reference != reference {
		t.Fatalf("completion lost the applied connection: %+v", data.completedAt)
	}

	// An already enforced receipt is idempotent and issues no further work.
	data.events = nil
	data.enforced = true
	if err := h.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); err != nil {
		t.Fatal(err)
	}
	if len(data.events) != 1 || data.events[0] != "record" {
		t.Fatalf("an enforced receipt was replayed: %v", data.events)
	}
}

func TestPendingRevocationSurvivesRestartAndFreshnessFailure(t *testing.T) {
	ctx := context.Background()
	data := &testDeviceGrants{exists: true, fail: errors.New("relay freshness expired")}
	first := newHarness(t)
	configureDeviceGrants(first.service, nil, data, data)
	if err := first.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); !errors.Is(err, ErrEnforcementUnavailable) {
		t.Fatalf("expected a pending enforcement, got %v", err)
	}

	// A restarted Access with the same durable receipt re-issues the frozen
	// scope; freshness expiry never advances the operation to enforced.
	second := newHarness(t)
	configureDeviceGrants(second.service, nil, data, data)
	data.fail = nil
	if err := second.service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); err != nil {
		t.Fatal(err)
	}
	if data.events[len(data.events)-1] != "complete" {
		t.Fatalf("restart retry did not confirm enforcement: %v", data.events)
	}
}

// Both phases carry the regional bearer and a signed pairing scoped to that
// same session, workspace, region, Device and pinned key.
func TestManagedPairingRequiresMatchingSessionPermission(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	req := h.request(t)
	if _, err := h.service.EnrollHost(ctx, req); err != nil {
		t.Fatal(err)
	}
	if _, _, err := h.data.MarkEnrollmentReady(ctx, req.HostId, issued); err != nil {
		t.Fatal(err)
	}
	grants := &testDeviceGrants{}
	noise := &capturedClaim{}
	configureDeviceGrants(h.service, noise, grants, grants)
	a := proto.Clone(req.Authorization).(*whalereinv1.ExternalAuthorization)
	a.Purpose, a.AuthorizationId, a.OperationId = PurposeDevicePairing, "auth", "operation"
	a.EnrollmentRevision, a.Precondition, a.DeviceId = "1", "original-session", "device"
	a.DevicePublicKeys = [][]byte{make([]byte, identity.PublicKeySize)}
	claim := &whalereinv1.PairingClaimRequest{ClaimId: a.OperationId, DeviceId: a.DeviceId}
	a = h.signer.authorize(t, a)
	// The bearer is a raw-URL base64 permit, so the fixture must be canonical.
	const token = "cmVnaW9uYWwgZml4dHVyZSB0b2tlbg"
	credentialHash, err := PermitDigest(token)
	if err != nil {
		t.Fatal(err)
	}
	fingerprint := identity.Fingerprint(a.DevicePublicKeys[0])
	permission := store.DeviceSession{
		ID: a.Precondition, DeviceID: a.DeviceId, AuthorityRevision: "serving",
		WorkspaceID: a.WorkspaceId, RegionID: a.RegionId, KeyFingerprint: fingerprint,
		CredentialHash: credentialHash,
	}
	h.service.trust.SessionAuthorityRevision = "serving"
	data := &sessionFixture{current: permission}
	configureDeviceSessions(h.service, data, &sessionEnforcerFixture{}, true)
	if _, err := h.service.PairDevice(ctx, a, claim); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("missing bearer accepted: %v", err)
	}
	if _, err := h.service.PairDevice(WithDeviceSessionCredential(ctx, "wrong"), a, claim); !errors.Is(err, ErrAuthorizationMismatch) {
		t.Fatalf("unequal bearer accepted: %v", err)
	}
	authenticated := WithDeviceSessionCredential(ctx, token)
	for _, mutation := range []func(*store.DeviceSession){
		func(s *store.DeviceSession) { s.ID = "new-session" },
		func(s *store.DeviceSession) { s.DeviceID = "different-device" },
		func(s *store.DeviceSession) { s.WorkspaceID = "foreign" },
		func(s *store.DeviceSession) { s.RegionID = "foreign" },
		func(s *store.DeviceSession) { s.KeyFingerprint = "different-key" },
		func(s *store.DeviceSession) { s.AuthorityRevision = "previous" },
	} {
		data.current = permission
		mutation(&data.current)
		if _, err := h.service.PairDevice(authenticated, a, claim); !errors.Is(err, ErrAuthorizationMismatch) {
			t.Fatalf("mismatched session scope accepted: %v", err)
		}
	}
	if noise.scope != nil {
		t.Fatal("invalid permission reached Noise")
	}
	data.current = permission
	data.refusal = errors.New("unavailable")
	if _, err := h.service.PairDevice(authenticated, a, claim); !errors.Is(err, data.refusal) {
		t.Fatalf("store failure classification: %v", err)
	}
	data.refusal = nil
	if _, err := h.service.PairDevice(authenticated, a, claim); err != nil || noise.scope == nil || noise.scope.SessionID != permission.ID {
		t.Fatalf("matched permission scope=%+v err=%v", noise.scope, err)
	}
}
