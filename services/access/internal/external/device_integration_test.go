//go:build integration

package external_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/httpapi"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

type regionalPairingPeer struct {
	hostKey, hostPQKey     []byte
	deviceKey, devicePQKey []byte
	commitUnavailable      bool
	commits                int
}

func (p *regionalPairingPeer) SupportsPairing(string) bool               { return true }
func (p *regionalPairingPeer) IsHostOnline(context.Context, string) bool { return true }
func (p *regionalPairingPeer) PublishAndAwait(_ context.Context, _ string, req *whalereinv1.HostRequest, _ time.Duration) (*whalereinv1.HostResult, error) {
	claim := &whalereinv1.PairingClaim{}
	if err := proto.Unmarshal(req.Body, claim); err != nil {
		return nil, err
	}
	if !bytes.Equal(claim.DevicePublicKey, p.deviceKey) {
		return nil, errors.New("the relayed Device key was not the authorized key")
	}
	result := &whalereinv1.PairingClaimResult{DeviceId: claim.DeviceId, HostPublicKey: p.hostKey, HostPqPublicKey: p.hostPQKey}
	switch claim.Phase {
	case whalereinv1.PairingPhase_PAIRING_PHASE_HELLO:
		result.NoiseMessage = []byte("scripted-noise-hello")
	case whalereinv1.PairingPhase_PAIRING_PHASE_FINISH:
		result.DevicePublicKey = p.deviceKey
		result.DevicePqPublicKey = p.devicePQKey
		result.DeviceAuthHash = claim.DeviceAuthHash
	case whalereinv1.PairingPhase_PAIRING_PHASE_AUTHORIZE:
		result.Authorized = true
	case whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT:
		if p.commitUnavailable {
			return nil, errors.New("simulated interruption before Host activation")
		}
		p.commits++
		result.Authorized = true
	default:
		return nil, errors.New("unexpected pairing phase")
	}
	body, err := proto.Marshal(result)
	if err != nil {
		return nil, err
	}
	return &whalereinv1.HostResult{
		RequestId: req.RequestId, HostId: req.HostId, DeviceId: req.DeviceId,
		Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body,
	}, nil
}

type regionalGrantEnforcement struct{ data *store.Store }

func (e regionalGrantEnforcement) ApplyPairing(ctx context.Context, host, device string) error {
	active, err := e.data.HasActiveGrant(ctx, host, device)
	if err == nil && !active {
		return errors.New("policy was applied before the Host confirmed activation")
	}
	return err
}

func (e regionalGrantEnforcement) EnforceRevocationScope(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	for _, grant := range scope.Grants {
		if err := e.data.RevokeGrant(ctx, grant.HostID, grant.DeviceID, time.Now().UTC()); err != nil {
			return store.EnforcementReceipt{Scope: scope}, err
		}
	}
	return store.EnforcementReceipt{Scope: scope, Absent: true}, nil
}

// A Cloud-signed pairing survives a lost activation response, and Access denies
// credentials before Host confirmation and after a scoped revocation.
func TestCloudDevicePairingActivationRecoveryAndRevocation(t *testing.T) {
	ctx := context.Background()
	database, _ := storetest.NewSQLite(t)
	provider := newProvider(t)
	hostKey := bytes.Repeat([]byte{1}, 32)
	deviceKey := bytes.Repeat([]byte{2}, 32)
	peer := &regionalPairingPeer{
		hostKey: hostKey, hostPQKey: testfixture.PQKey(hostKey),
		deviceKey: deviceKey, devicePQKey: testfixture.PQKey(deviceKey),
		commitUnavailable: true,
	}
	enforcement := regionalGrantEnforcement{data: database}
	claims, err := pairing.New(pairing.Dependencies{
		Presence: peer, Transport: peer, Store: database, Policy: enforcement,
		Config: pairing.Config{ClaimTTL: time.Minute, ClaimTimeout: time.Second, ProtocolVersion: 1},
	})
	if err != nil {
		t.Fatal(err)
	}
	deps := externalDependencies(external.Trust{
		Issuer: issuerID, ServiceIdentity: serviceURL, Region: regionID,
		Keys: []external.VerificationKey{{ID: provider.key.id, PublicKey: provider.key.public}},
	}, database, "mqtts://access.fixture.test:443")
	deps.DevicePairing, deps.DeviceGrants, deps.DeviceEnforcer = claims, database, enforcement
	service, err := external.New(deps)
	if err != nil {
		t.Fatal(err)
	}
	api, err := httpapi.New(httpapi.Dependencies{
		Auth: &acceptAdmin{}, Pairing: claims, Requests: stubRequests{}, External: service,
		Readiness: diagnostics.NewReadiness(),
	})
	if err != nil {
		t.Fatal(err)
	}
	server := httptest.NewServer(api.PublicHandler())
	t.Cleanup(server.Close)
	now := time.Now().UTC()
	operation := store.ExternalOperation{
		OperationID: "host-enrollment", AuthorizationID: "host-authorization",
		Purpose: external.PurposeHostEnrollment, WorkspaceID: "workspace", RegionID: regionID,
		HostID: "host", PayloadDigest: []byte{1}, EnrollmentRevision: "1", State: "operation_committed",
	}
	signingKey := peer.hostKey
	_, _, _, err = database.EnrollHost(ctx, operation, store.ExternalEnrollment{
		HostID: "host", WorkspaceID: "workspace", EnrollmentRevision: "1", State: "enrollment_pending",
		HostSigningPublicKey: signingKey, HostPqPublicKey: peer.hostPQKey,
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := database.EnsureHost(ctx, "host"); err != nil {
		t.Fatal(err)
	}
	if _, advanced, err := database.MarkEnrollmentReady(ctx, "host", now); err != nil || !advanced {
		t.Fatalf("enrollment did not become ready: %v", err)
	}
	auth := func(device, operation string) *whalereinv1.ExternalAuthorization {
		return provider.issue(t, &whalereinv1.ExternalAuthorization{
			AuthVersion: external.AuthVersion, AuthorizationId: "auth-" + operation, Purpose: external.PurposeDevicePairing,
			WorkspaceId: "workspace", RegionId: regionID, EnrollmentRevision: "1", HostId: "host",
			OperationId: operation, DeviceId: device, DevicePublicKeys: [][]byte{identity.PublicKey(peer.deviceKey, peer.devicePQKey)},
			HostPublicKeys: [][]byte{signingKey, peer.hostPQKey}, IssuedAtUnixMs: now.UnixMilli(),
			ExpiresAtUnixMs: now.Add(time.Minute).UnixMilli(), Nonce: bytes.Repeat([]byte{4}, 16),
		})
	}
	wireClaim := func(a *whalereinv1.ExternalAuthorization, claim *whalereinv1.PairingClaimRequest, expected int) {
		t.Helper()
		aJSON, err := protojson.Marshal(a)
		if err != nil {
			t.Fatal(err)
		}
		cJSON, err := protojson.Marshal(claim)
		if err != nil {
			t.Fatal(err)
		}
		body, err := json.Marshal(map[string]json.RawMessage{"authorization": aJSON, "claim": cJSON})
		if err != nil {
			t.Fatal(err)
		}
		webRequest(t, server.URL, http.MethodPost, "/v1/enrollments/devices/pairing", "provider-bearer", body, expected)
	}
	checkGrant := func(device string, expectedState string, usable bool) {
		t.Helper()
		state, err := database.CloudDeviceGrantStatus(ctx, "workspace", "host", device)
		if err != nil || state != expectedState {
			t.Fatalf("grant status %q, %v, want %q", state, err, expectedState)
		}
		active, err := database.HasActiveGrant(ctx, "host", device)
		if err != nil || active != usable {
			t.Fatalf("grant active %v, %v, want %v", active, err, usable)
		}
	}
	checkClients := func(want string) {
		t.Helper()
		got, err := database.HostClientIDs(ctx, "workspace", "host", "1")
		if err != nil || (want == "" && len(got) != 0) || (want != "" && (len(got) != 1 || got[0] != want)) {
			t.Fatalf("Host clients = %v, want %q, error = %v", got, want, err)
		}
	}
	for _, scope := range [][3]string{{"foreign", "host", "1"}, {"workspace", "host", "2"}, {"workspace", "other", "1"}} {
		if _, err := database.HostClientIDs(ctx, scope[0], scope[1], scope[2]); !errors.Is(err, store.ErrNotFound) {
			t.Fatalf("foreign Host client scope %v: %v", scope, err)
		}
	}
	hello := &whalereinv1.PairingClaimRequest{
		ClaimId: "pairing", DeviceId: "device", NoiseMessage: []byte("hello"),
		Phase: whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, ProtocolVersion: 1,
	}
	finish := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	finish.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	finish.NoiseMessage = []byte("finish")
	finish.Confirmed = true
	finish.DeviceToken = base64.RawURLEncoding.EncodeToString(bytes.Repeat([]byte{5}, 32))
	proof := auth("device", "pairing")
	wireClaim(proof, hello, http.StatusOK)
	wireClaim(proof, finish, http.StatusServiceUnavailable)
	checkGrant("device", "pending", false)
	checkClients("")
	credentialHash := sha256.Sum256([]byte(finish.DeviceToken))
	if _, err := database.ActiveDeviceByAuthHash(ctx, credentialHash[:]); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("unconfirmed credential lookup returned %v", err)
	}

	peer.commitUnavailable = false
	wireClaim(proof, finish, http.StatusOK)
	checkGrant("device", "ready", true)
	checkClients("device")
	refreshed := proto.Clone(proof).(*whalereinv1.ExternalAuthorization)
	refreshed.AuthorizationId = "refreshed-pairing-authorization"
	wireClaim(provider.issue(t, refreshed), finish, http.StatusOK)
	if peer.commits != 1 {
		t.Fatalf("Host activation ran %d times", peer.commits)
	}

	// A single Device can pair to two Hosts in one workspace. Revoking one
	// pairing removes only that Host's row from its client list.
	secondOperation := operation
	secondOperation.OperationID, secondOperation.AuthorizationID = "another-enrollment", "another-host-authorization"
	secondOperation.HostID, secondOperation.EnrollmentRevision = "another-host", "2"
	_, _, _, err = database.EnrollHost(ctx, secondOperation, store.ExternalEnrollment{
		HostID: "another-host", WorkspaceID: "workspace", EnrollmentRevision: "2", State: "enrollment_pending",
		HostSigningPublicKey: signingKey, HostPqPublicKey: peer.hostPQKey,
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := database.EnsureHost(ctx, "another-host"); err != nil {
		t.Fatal(err)
	}
	if _, advanced, err := database.MarkEnrollmentReady(ctx, "another-host", now); err != nil || !advanced {
		t.Fatalf("sibling enrollment was not ready: %v", err)
	}
	sibling := auth("device", "sibling-pair")
	sibling.HostId, sibling.EnrollmentRevision = "another-host", "2"
	sibling = provider.issue(t, sibling)
	siblingHello := proto.Clone(hello).(*whalereinv1.PairingClaimRequest)
	siblingFinish := proto.Clone(finish).(*whalereinv1.PairingClaimRequest)
	siblingHello.ClaimId, siblingFinish.ClaimId = "sibling-pair", "sibling-pair"
	wireClaim(sibling, siblingHello, http.StatusOK)
	wireClaim(sibling, siblingFinish, http.StatusOK)
	checkSibling := func() {
		t.Helper()
		got, err := database.HostClientIDs(ctx, "workspace", "another-host", "2")
		if err != nil || len(got) != 1 || got[0] != "device" {
			t.Fatalf("sibling Host client list = %v, error = %v", got, err)
		}
	}
	checkSibling()

	path := "/v1/enrollments/hosts/host/devices/device"
	webRequest(t, server.URL, http.MethodGet, path+"?workspaceId=workspace", "", nil, http.StatusNotFound)
	if _, err := service.DeviceGrantStatus(ctx, "another-workspace", "host", "device"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("foreign workspace status err = %v, want store.ErrNotFound", err)
	}
	if err := service.RevokeDeviceGrant(ctx, "workspace", "host", "device"); err != nil {
		t.Fatalf("RevokeDeviceGrant(device) = %v", err)
	}
	checkGrant("device", "revoked", false)
	checkClients("")
	checkSibling()
	wireClaim(proof, finish, http.StatusConflict)

	hello.ClaimId, hello.DeviceId = "before-commit", "another-device"
	finish.ClaimId, finish.DeviceId = hello.ClaimId, hello.DeviceId
	otherProof := auth(hello.DeviceId, hello.ClaimId)
	wireClaim(otherProof, hello, http.StatusOK)
	if err := service.RevokeDeviceGrant(ctx, "workspace", "host", "another-device"); err != nil {
		t.Fatalf("RevokeDeviceGrant(another-device) = %v", err)
	}
	wireClaim(otherProof, finish, http.StatusConflict)
	checkGrant("another-device", "revoked", false)
}

func webRequest(t *testing.T, base, method, path, bearer string, body []byte, expected int) {
	t.Helper()
	req, err := http.NewRequest(method, base+path, bytes.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if bearer != "" {
		req.Header.Set("Authorization", "Bearer "+bearer)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = resp.Body.Close() }()
	_, _ = io.Copy(io.Discard, resp.Body)
	if resp.StatusCode != expected {
		t.Fatalf("%s %s returned HTTP %d, want %d", method, path, resp.StatusCode, expected)
	}
}
