package auth

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"io"
	"log/slog"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/authority"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

type fakeStore struct {
	hosts               map[string]store.Host
	devices             map[string]store.Device
	grants              map[string]bool // host|device
	keys                map[string][]byte
	keyErr              error
	revokeErr           error
	pending             []store.Revocation
	pendingErr          error
	markErr             error
	markCalls           []string
	revokeHosts         []string
	revokeExists        bool
	ensureErr           error
	activeErr           error
	credentialErr       error
	grantErr            error
	listGrantErr        error
	listCalls           int
	credentials         map[string]store.EnrollmentCredential
	events              *[]string
	grantGens           map[string]store.AdmissionGrant
	enrollments         map[string]store.ExternalEnrollment
	enrollmentErr       error
	revokeGenerationErr error
}

func newFakeStore() *fakeStore {
	return &fakeStore{
		hosts:       map[string]store.Host{},
		devices:     map[string]store.Device{},
		grants:      map[string]bool{},
		keys:        map[string][]byte{},
		credentials: map[string]store.EnrollmentCredential{},
		grantGens:   map[string]store.AdmissionGrant{},
		enrollments: map[string]store.ExternalEnrollment{},
	}
}

func grantKey(hostID, deviceID string) string { return hostID + "|" + deviceID }

func (f *fakeStore) EnsureHost(_ context.Context, hostID string) (store.Host, error) {
	if f.ensureErr != nil {
		return store.Host{}, f.ensureErr
	}
	host, ok := f.hosts[hostID]
	if !ok {
		host = store.Host{HostID: hostID}
		f.hosts[hostID] = host
	}
	return host, nil
}

func (f *fakeStore) GetHost(_ context.Context, hostID string) (store.Host, error) {
	host, ok := f.hosts[hostID]
	if !ok {
		return store.Host{}, store.ErrNotFound
	}
	return host, nil
}

func (f *fakeStore) ListAuthorizedHosts(_ context.Context, deviceID string) ([]store.Host, error) {
	var out []store.Host
	for key, active := range f.grants {
		if !active {
			continue
		}
		parts := strings.Split(key, "|")
		if len(parts) == 2 && parts[1] == deviceID {
			out = append(out, f.hosts[parts[0]])
		}
	}
	return out, nil
}

func (f *fakeStore) ListAuthorizedHostsPage(ctx context.Context, deviceID string, limit, offset int) ([]store.Host, error) {
	all, err := f.ListAuthorizedHosts(ctx, deviceID)
	if err != nil || offset >= len(all) {
		return nil, err
	}
	page := all[offset:]
	if len(page) > limit {
		page = page[:limit]
	}
	return page, nil
}

func (f *fakeStore) ActiveDeviceByAuthHash(_ context.Context, authHash []byte) (store.Device, error) {
	if f.activeErr != nil {
		return store.Device{}, f.activeErr
	}
	for _, device := range f.devices {
		if bytes.Equal(device.AuthHash, authHash) && f.hasGrant(device.DeviceID) {
			return device, nil
		}
	}
	return store.Device{}, store.ErrNotFound
}

func (f *fakeStore) hasGrant(deviceID string) bool {
	for key, active := range f.grants {
		if active && strings.HasSuffix(key, "|"+deviceID) {
			return true
		}
	}
	return false
}

func (f *fakeStore) DeviceByID(_ context.Context, deviceID string) (store.Device, error) {
	device, ok := f.devices[deviceID]
	if !ok {
		return store.Device{}, store.ErrNotFound
	}
	return device, nil
}

func (f *fakeStore) HasActiveGrant(_ context.Context, hostID, deviceID string) (bool, error) {
	if f.grantErr != nil {
		return false, f.grantErr
	}
	return f.grants[grantKey(hostID, deviceID)], nil
}

func (f *fakeStore) ListHostGrants(_ context.Context, hostID string) ([]store.AdmissionGrant, error) {
	f.listCalls++
	if f.listGrantErr != nil {
		return nil, f.listGrantErr
	}
	var grants []store.AdmissionGrant
	for key, active := range f.grants {
		parts := strings.Split(key, "|")
		if len(parts) != 2 || parts[0] != hostID {
			continue
		}
		grants = append(grants, store.AdmissionGrant{
			HostID: hostID, DeviceID: parts[1], Active: active, GrantGeneration: 1,
		})
	}
	return grants, nil
}

func (f *fakeStore) ListDeviceGrants(_ context.Context, deviceID string) ([]store.AdmissionGrant, error) {
	f.listCalls++
	if f.listGrantErr != nil {
		return nil, f.listGrantErr
	}
	var grants []store.AdmissionGrant
	for key, active := range f.grants {
		parts := strings.Split(key, "|")
		if len(parts) != 2 || parts[1] != deviceID {
			continue
		}
		grants = append(grants, store.AdmissionGrant{
			HostID: parts[0], DeviceID: deviceID, Active: active, GrantGeneration: 1,
		})
	}
	return grants, nil
}

func (f *fakeStore) RevokeDeviceGrants(_ context.Context, deviceID string, at time.Time) ([]string, bool, error) {
	if f.events != nil {
		*f.events = append(*f.events, "store.revoke_device")
	}
	if f.revokeErr != nil {
		return nil, false, f.revokeErr
	}
	if _, ok := f.devices[deviceID]; !ok {
		return nil, false, nil
	}
	hosts := []string{}
	for key, active := range f.grants {
		if !active {
			continue
		}
		parts := strings.Split(key, "|")
		if len(parts) == 2 && parts[1] == deviceID {
			hosts = append(hosts, parts[0])
			f.grants[key] = false
			f.pending = append(f.pending, store.Revocation{HostID: parts[0], DeviceID: deviceID, RevokedAt: at})
		}
	}
	f.revokeHosts = hosts
	f.revokeExists = true
	return hosts, true, nil
}

func (f *fakeStore) SetHostAuthorizationKey(_ context.Context, hostID string, publicKey []byte) error {
	if f.keyErr != nil {
		return f.keyErr
	}
	if _, ok := f.hosts[hostID]; !ok {
		return store.ErrNotFound
	}
	if _, ok := f.keys[hostID]; ok {
		return nil
	}
	f.keys[hostID] = append([]byte(nil), publicKey...)
	return nil
}

func (f *fakeStore) HostAuthorizationKey(_ context.Context, hostID string) ([]byte, error) {
	if f.keyErr != nil {
		return nil, f.keyErr
	}
	key, ok := f.keys[hostID]
	if !ok || len(key) != identity.PublicKeySize {
		return nil, store.ErrNotFound
	}
	return append([]byte(nil), key...), nil
}

func (f *fakeStore) HostBrokerCredential(_ context.Context, hostID string) (store.EnrollmentCredential, error) {
	if f.credentialErr != nil {
		return store.EnrollmentCredential{}, f.credentialErr
	}
	credential, ok := f.credentials[hostID]
	if !ok {
		return store.EnrollmentCredential{}, store.ErrNotFound
	}
	return credential, nil
}

func (f *fakeStore) AdmissionGrantFor(_ context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	key := grantKey(hostID, deviceID)
	if grant, ok := f.grantGens[key]; ok {
		return grant, nil
	}
	active, ok := f.grants[key]
	if !ok {
		return store.AdmissionGrant{}, store.ErrNotFound
	}
	return store.AdmissionGrant{HostID: hostID, DeviceID: deviceID, Active: active, GrantGeneration: 1}, nil
}

func (f *fakeStore) RevokeGrantGeneration(_ context.Context, hostID, deviceID string, grantGeneration uint64, _ time.Time) (bool, error) {
	if f.revokeGenerationErr != nil {
		return false, f.revokeGenerationErr
	}
	if f.events != nil {
		*f.events = append(*f.events, "store.revoke_generation")
	}
	key := grantKey(hostID, deviceID)
	current := uint64(1)
	if grant, ok := f.grantGens[key]; ok {
		current = grant.GrantGeneration
	}
	if _, ok := f.grants[key]; !ok {
		return false, nil
	}
	if current != grantGeneration {
		return false, nil
	}
	f.grants[key] = false
	return true, nil
}

func (f *fakeStore) Enrollment(_ context.Context, hostID string) (store.ExternalEnrollment, error) {
	if f.enrollmentErr != nil {
		return store.ExternalEnrollment{}, f.enrollmentErr
	}
	if enrollment, ok := f.enrollments[hostID]; ok {
		return enrollment, nil
	}
	return store.ExternalEnrollment{}, store.ErrNotFound
}

func testGrantProof(hostID, deviceID string) HostProof {
	return HostProof{HostID: hostID, DeviceID: deviceID, GrantID: "fixture-grant", GrantGeneration: 1}
}

func (f *fakeStore) RevokeExactGrant(_ context.Context, hostID, deviceID, grantID string, generation uint64, _ time.Time, beforeWrite func()) (bool, error) {
	key := grantKey(hostID, deviceID)
	if _, ok := f.grants[key]; !ok || grantID == "" || generation != 1 {
		return false, nil
	}
	if beforeWrite != nil {
		beforeWrite()
	}
	if f.events != nil {
		*f.events = append(*f.events, "store.revoke_grant")
	}
	f.grants[key] = false
	return true, nil
}

func (f *fakeStore) PendingRevocations(_ context.Context, hostID string) ([]store.Revocation, error) {
	if f.pendingErr != nil {
		return nil, f.pendingErr
	}
	var out []store.Revocation
	for _, item := range f.pending {
		if item.HostID == "" || item.HostID == hostID {
			out = append(out, item)
		}
	}
	return out, nil
}

func (f *fakeStore) MarkRevocationsReplayed(_ context.Context, hostID string, deviceIDs []string, _, _ time.Time, _ map[string]uint64) error {
	if f.markErr != nil {
		return f.markErr
	}
	f.markCalls = append(f.markCalls, hostID+":"+strings.Join(deviceIDs, ","))
	marked := map[string]bool{}
	for _, id := range deviceIDs {
		marked[id] = true
	}
	remaining := f.pending[:0]
	for _, item := range f.pending {
		if !marked[item.DeviceID] {
			remaining = append(remaining, item)
		}
	}
	f.pending = remaining
	return nil
}

type fakePresence struct {
	online      map[string]bool
	err         error
	connections map[string][]store.ScopeConnection
	hostConns   map[string]store.ScopeConnection
}

func (f *fakePresence) IsHostOnline(_ context.Context, hostID string) bool {
	if f.err != nil {
		return false
	}
	return f.online[hostID]
}

func (f *fakePresence) DeviceConnections(deviceID string) []store.ScopeConnection {
	return append([]store.ScopeConnection(nil), f.connections[deviceID]...)
}

func (f *fakePresence) HostScopeConnection(hostID string) (store.ScopeConnection, bool) {
	connection, ok := f.hostConns[hostID]
	return connection, ok
}

// fakeAdmission mimics the bounded local grant authority.
type fakeAdmission struct {
	store        *fakeStore
	err          error
	allowErr     error
	denied       map[string]bool
	deviceDenied map[string]bool
	allowCalls   []string
	events       *[]string
}

func newFakeAdmission(store *fakeStore) *fakeAdmission {
	return &fakeAdmission{store: store, denied: map[string]bool{}, deviceDenied: map[string]bool{}}
}

func (f *fakeAdmission) record(event string) {
	if f.events != nil {
		*f.events = append(*f.events, event)
	}
}

func (f *fakeAdmission) Authorize(_ context.Context, hostID, deviceID string) (bool, error) {
	if f.err != nil {
		return false, f.err
	}
	key := grantKey(hostID, deviceID)
	if f.denied[key] || f.deviceDenied[deviceID] {
		f.record("admission.authorize_denied")
		return false, nil
	}
	return f.store.HasActiveGrant(context.Background(), hostID, deviceID)
}

func (f *fakeAdmission) Deny(hostID, deviceID string) {
	f.record("admission.deny")
	f.denied[grantKey(hostID, deviceID)] = true
}

func (f *fakeAdmission) BeginGrantRevoke(hostID, deviceID string) func() {
	f.Deny(hostID, deviceID)
	return func() { f.record("admission.finish_grant_revoke") }
}

func (f *fakeAdmission) DenyDevice(deviceID string) {
	f.record("admission.deny_device")
	f.deviceDenied[deviceID] = true
}

func (f *fakeAdmission) CompleteDeviceRevoke(deviceID string) {
	f.record("admission.complete_device_revoke")
	delete(f.deviceDenied, deviceID)
}

func (f *fakeAdmission) Allow(_ context.Context, hostID, deviceID string) error {
	if f.allowErr != nil {
		return f.allowErr
	}
	f.record("admission.allow")
	f.allowCalls = append(f.allowCalls, grantKey(hostID, deviceID))
	delete(f.denied, grantKey(hostID, deviceID))
	f.store.grants[grantKey(hostID, deviceID)] = true
	return nil
}

type fakeEnforcer struct {
	err   error
	calls []string
	scope store.RevocationScope
	// applied is returned as the confirmed connection evidence.
	applied []store.ScopeConnection
}

func (f *fakeEnforcer) receipt(scope store.RevocationScope) store.EnforcementReceipt {
	f.scope = scope
	return store.EnforcementReceipt{Scope: scope, Applied: append([]store.ScopeConnection(nil), f.applied...), Absent: len(f.applied) == 0}
}

func (f *fakeEnforcer) RevokeGrant(_ context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	f.calls = append(f.calls, "grant:"+scope.HostID+":"+scope.DeviceID)
	return f.receipt(scope), f.err
}

func (f *fakeEnforcer) RevokeDevice(_ context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	f.calls = append(f.calls, "device:"+scope.DeviceID)
	return f.receipt(scope), f.err
}

func (f *fakeEnforcer) RevokeHost(_ context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	f.calls = append(f.calls, "host:"+scope.HostID)
	for _, grant := range scope.Grants {
		f.calls = append(f.calls, "host-grant:"+scope.HostID+":"+grant.DeviceID)
	}
	return f.receipt(scope), f.err
}

type fakeTransport struct {
	publishErr    error
	awaitErr      error
	disconnectErr error
	published     []*whalereinv1.HostRequest
	awaited       []*whalereinv1.HostRequest
	disconnected  []string
	awaitFn       func(*whalereinv1.HostRequest) (*whalereinv1.HostResult, error)
}

func (f *fakeTransport) PublishAndAwait(_ context.Context, _ string, req *whalereinv1.HostRequest, _ time.Duration) (*whalereinv1.HostResult, error) {
	f.awaited = append(f.awaited, req)
	if f.awaitErr != nil {
		return nil, f.awaitErr
	}
	if f.awaitFn != nil {
		return f.awaitFn(req)
	}
	return nil, errors.New("no await function")
}

func (f *fakeTransport) Publish(_ context.Context, _ string, req *whalereinv1.HostRequest) error {
	if f.publishErr != nil {
		return f.publishErr
	}
	f.published = append(f.published, req)
	return nil
}

func (f *fakeTransport) DisconnectDevice(_ context.Context, deviceID string) error {
	f.disconnected = append(f.disconnected, deviceID)
	return f.disconnectErr
}

func newService(t *testing.T) (*Service, *fakeStore, *fakePresence, *fakeTransport) {
	t.Helper()
	service, fs, _, presence, transport, _ := newServiceWithFakes(t)
	return service, fs, presence, transport
}

func newServiceWithFakes(t *testing.T) (*Service, *fakeStore, *fakeAdmission, *fakePresence, *fakeTransport, *fakeEnforcer) {
	t.Helper()
	fs := newFakeStore()
	admission := newFakeAdmission(fs)
	enforcer := &fakeEnforcer{}
	presence := &fakePresence{online: map[string]bool{}}
	transport := &fakeTransport{}
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	service, err := New(Dependencies{
		Store: fs, Admission: admission, Enforcer: enforcer,
		Presence: presence, Transport: transport,
		Config: Config{
			AdminToken: "admin-token", HostProvisioningToken: "host-token",
			AccessUsername: "access", AccessPassword: "access-pass",
			ProtocolVersion: 1, RevocationAckTimeout: time.Second,
		},
		Metrics: diagnostics.NewMetrics(),
		Masker:  diagnostics.NewMaskerWithKey([]byte("test")),
		Logger:  logger,
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, fs, admission, presence, transport, enforcer
}

func TestNewRejectsMissingRequiredDependencies(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("expected error")
	}
	if _, err := New(Dependencies{Store: newFakeStore()}); err == nil {
		t.Fatal("expected admission error")
	}
	if _, err := New(Dependencies{Store: newFakeStore(), Admission: newFakeAdmission(newFakeStore())}); err == nil {
		t.Fatal("expected enforcer error")
	}
	if _, err := New(Dependencies{Store: newFakeStore(), Admission: newFakeAdmission(newFakeStore()), Enforcer: &fakeEnforcer{}}); err == nil {
		t.Fatal("expected presence error")
	}
	if _, err := New(Dependencies{Store: newFakeStore(), Admission: newFakeAdmission(newFakeStore()), Enforcer: &fakeEnforcer{}, Presence: &fakePresence{}}); err == nil {
		t.Fatal("expected transport error")
	}
	complete := Dependencies{
		Store: newFakeStore(), Admission: newFakeAdmission(newFakeStore()), Enforcer: &fakeEnforcer{},
		Presence: &fakePresence{}, Transport: &fakeTransport{},
	}
	complete.Sessions = &managedAuthFixture{}
	if _, err := New(complete); err == nil {
		t.Fatal("managed sessions without publication delivery were accepted")
	}
	complete.AuthorityDelivery = authority.NewTracker()
	if _, err := New(complete); err != nil {
		t.Fatalf("managed sessions with publication delivery rejected: %v", err)
	}
}

func TestTokenHashingAuthenticatesAdminAndRejectsInvalidTokens(t *testing.T) {
	if len(HashToken("token")) != 32 {
		t.Fatal("hash length")
	}
	if !tokenEqual("a", "a") || tokenEqual("a", "b") {
		t.Fatal("tokenEqual")
	}
	service, _, _, _ := newService(t)
	if err := service.AuthenticateAdmin("admin-token"); err != nil {
		t.Fatal(err)
	}
	if err := service.AuthenticateAdmin("wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("err = %v", err)
	}
	if err := service.AuthenticateAdmin(""); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("empty err = %v", err)
	}
}

func TestDeviceAuthenticationReturnsOnlyGrantedHosts(t *testing.T) {
	service, fs, presence, _ := newService(t)
	ctx := context.Background()
	hash := HashToken("device-token")
	fs.devices["d1"] = store.Device{DeviceID: "d1", AuthHash: hash}
	fs.hosts["h1"] = store.Host{HostID: "h1", Fingerprint: "fp", ProtocolVersion: 1}
	fs.grants[grantKey("h1", "d1")] = true
	presence.online["h1"] = true

	identity, err := service.AuthenticateDeviceToken(ctx, "device-token")
	if err != nil || identity.DeviceID != "d1" {
		t.Fatalf("identity = %+v err=%v", identity, err)
	}
	if _, err := service.AuthenticateDeviceToken(ctx, ""); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("empty err = %v", err)
	}
	if _, err := service.AuthenticateDeviceToken(ctx, "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("wrong err = %v", err)
	}
	fs.activeErr = errors.New("db down")
	if _, err := service.AuthenticateDeviceToken(ctx, "device-token"); err == nil || errors.Is(err, ErrUnauthorized) {
		t.Fatalf("store error = %v", err)
	}
	fs.activeErr = nil

	if err := service.AuthorizeHost(ctx, identity, "h1"); err != nil {
		t.Fatal(err)
	}
	if err := service.AuthorizeHost(ctx, identity, "h2"); !errors.Is(err, ErrForbidden) {
		t.Fatalf("forbidden err = %v", err)
	}
	hosts, truncated, err := service.ListHosts(ctx, identity, 10, 0)
	if err != nil || truncated || len(hosts) != 1 || !hosts[0].Online || hosts[0].Fingerprint != "fp" {
		t.Fatalf("hosts = %+v truncated=%v err=%v", hosts, truncated, err)
	}
	if _, _, err := service.ListHosts(ctx, identity, 0, 0); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("zero limit err = %v", err)
	}
	if _, _, err := service.ListHosts(ctx, identity, 10, -1); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("negative offset err = %v", err)
	}
	fs.grants[grantKey("h1", "d1")] = false
	if err := service.AuthorizeHost(ctx, identity, "h1"); !errors.Is(err, ErrForbidden) {
		t.Fatalf("revoked err = %v", err)
	}
}

func TestIdentityFromCredentialsRejectsMalformedPrincipals(t *testing.T) {
	service, _, _, _ := newService(t)
	cases := []struct {
		clientID string
		username string
		kind     PrincipalKind
		hostID   string
		deviceID string
		wantErr  bool
	}{
		{"anything", "access", KindAccess, "", "", false},
		{"", "access", "", "", "", true},
		{"whalerein-host-h1", "host:h1", KindHost, "h1", "", false},
		{"wrong", "host:h1", "", "", "", true},
		{"whalerein-device-d1", "device:d1", KindDevice, "", "d1", false},
		{"whalerein-device-d1-abc123", "device:d1", KindDevice, "", "d1", false},
		{"whalerein-device-d1-", "device:d1", "", "", "", true},
		{"whalerein-device-d1-ABC", "device:d1", "", "", "", true},
		{"whalerein-device-d1-abcdefghijklmnopqrstuvwxyz0123456", "device:d1", "", "", "", true},
		{"whalerein-device-d1", "device:d2", "", "", "", true},
		{"x", "other", "", "", "", true},
	}
	for _, tc := range cases {
		identity, err := service.IdentityFromCredentials(tc.clientID, tc.username)
		if (err != nil) != tc.wantErr {
			t.Fatalf("%q/%q err = %v", tc.clientID, tc.username, err)
		}
		if err == nil && (identity.Kind != tc.kind || identity.HostID != tc.hostID || identity.DeviceID != tc.deviceID) {
			t.Fatalf("%q/%q identity = %+v", tc.clientID, tc.username, identity)
		}
	}
}

func TestAuthenticateBrokerAllowsProvisionedHostsAndGrantedDevices(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	if _, err := service.AuthenticateBroker(ctx, "access-client", "access", "access-pass"); err != nil {
		t.Fatal(err)
	}
	if _, err := service.AuthenticateBroker(ctx, "access-client", "access", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("access wrong = %v", err)
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "host-token"); err != nil {
		t.Fatal(err)
	}
	if _, ok := fs.hosts["h1"]; !ok {
		t.Fatal("host not provisioned")
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("host wrong = %v", err)
	}
	fs.ensureErr = errors.New("db down")
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h2", "host:h2", "host-token"); err == nil {
		t.Fatal("expected ensure host error")
	}
	fs.ensureErr = nil

	fs.devices["d1"] = store.Device{DeviceID: "d1", AuthHash: HashToken("device-token")}
	fs.grants[grantKey("h1", "d1")] = true
	if _, err := service.AuthenticateBroker(ctx, "whalerein-device-d1", "device:d1", "device-token"); err != nil {
		t.Fatal(err)
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-device-d1", "device:d1", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("device wrong = %v", err)
	}
	fs.devices["d2"] = store.Device{DeviceID: "d2", AuthHash: HashToken("device-2")}
	fs.grants[grantKey("h1", "d2")] = true
	if _, err := service.AuthenticateBroker(ctx, "whalerein-device-d1", "device:d1", "device-2"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("device id mismatch = %v", err)
	}
	// Revoked device (no live grant) is rejected for WebSocket.
	fs.grants[grantKey("h1", "d2")] = false
	if _, err := service.AuthenticateBroker(ctx, "whalerein-device-d2", "device:d2", "device-2"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("revoked device = %v", err)
	}
	fs.activeErr = errors.New("db down")
	if _, err := service.AuthenticateBroker(ctx, "whalerein-device-d1", "device:d1", "device-token"); err == nil {
		t.Fatal("expected store error")
	}
	fs.activeErr = nil
	if _, err := service.AuthenticateBroker(ctx, "x", "other", "x"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unknown = %v", err)
	}
	if !service.AuthenticateAccessCredentials("access", "access-pass") || service.AuthenticateAccessCredentials("access", "x") {
		t.Fatal("access credentials check")
	}
}

func TestBrokerCredentialsFailClosedWithoutConfigurationOrEnrollment(t *testing.T) {
	service, _, _, _ := newService(t)
	ctx := context.Background()
	const probeID = "whalerein-probe-0123456789abcdef0123456789abcdef"
	service.cfg.AccessPassword = ""
	service.cfg.HostProvisioningToken = ""
	for _, principal := range [][2]string{{"access", service.cfg.AccessUsername}, {probeID, "probe:host"}} {
		if _, err := service.AuthenticateBroker(ctx, principal[0], principal[1], ""); !errors.Is(err, ErrUnauthorized) {
			t.Fatalf("unconfigured broker credential result = %v", err)
		}
	}
	service.cfg.RequireHostEnrollment = true
	service.cfg.HostProvisioningToken = "fixture-provisioning"
	if _, err := service.AuthenticateBroker(ctx, probeID, "probe:host", "fixture-provisioning"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("managed provisioning probe result = %v", err)
	}
}

func TestProbeRequiresProvisioningCredentialWithoutRegisteringHostOrGrantingTopics(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	clientID := "whalerein-probe-0123456789abcdef0123456789abcdef"
	fs.ensureErr = errors.New("must not provision hosts")
	identity, err := service.AuthenticateBroker(ctx, clientID, "probe:new-host", "host-token")
	if err != nil || identity.Kind != KindProbe || identity.HostID != "new-host" {
		t.Fatalf("probe identity = %+v, error = %v", identity, err)
	}
	if len(fs.hosts) != 0 {
		t.Fatal("probe registered a host")
	}
	if _, err := service.AuthenticateBroker(ctx, clientID, "probe:new-host", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("wrong probe credential = %v", err)
	}
	for _, action := range []string{ActionPublish, ActionSubscribe} {
		for _, topic := range []string{"whalerein/v1/h/new-host/request", "whalerein/v1/h/new-host/result", "whalerein/v1/h/new-host/event", "$SYS/#", "#"} {
			if allowed, err := projectedTopicPermission(ctx, service, identity, action, topic); err != nil || allowed {
				t.Fatalf("probe allowed %s on %s", action, topic)
			}
		}
	}
	for _, pair := range [][2]string{
		{"whalerein-host-new-host", "probe:new-host"},
		{clientID, "host:new-host"},
		{"whalerein-probe-short", "probe:new-host"},
		{clientID, "probe:"}, {clientID, "probe:bad/#"},
	} {
		if _, err := service.IdentityFromCredentials(pair[0], pair[1]); err == nil {
			t.Fatal("malformed probe identity accepted")
		}
	}
}

func TestAuthorizeACLAllowsOnlyPrincipalOwnedTopics(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	fs.grants[grantKey("h1", "d1")] = true
	host := BrokerIdentity{Kind: KindHost, HostID: "h1"}
	device := BrokerIdentity{Kind: KindDevice, DeviceID: "d1"}

	cases := []struct {
		name     string
		identity BrokerIdentity
		action   string
		topic    string
		allow    bool
	}{
		{"allows host subscription to its own requests", host, ActionSubscribe, "whalerein/v1/h/h1/request", true},
		{"denies host subscription to another host requests", host, ActionSubscribe, "whalerein/v1/h/h2/request", false},
		{"denies host wildcard subscriptions", host, ActionSubscribe, "whalerein/v1/h/+/request", false},
		{"allows host subscription to its own presence", host, ActionSubscribe, "whalerein/v1/h/h1/presence", true},
		{"denies host subscription to another host presence", host, ActionSubscribe, "whalerein/v1/h/h2/presence", false},
		{"denies host wildcard presence subscription", host, ActionSubscribe, "whalerein/v1/h/+/presence", false},
		{"denies host publication to presence", host, ActionPublish, "whalerein/v1/h/h1/presence", false},
		{"allows host publication to its own results", host, ActionPublish, "whalerein/v1/h/h1/result", true},
		{"allows host publication to its own events", host, ActionPublish, "whalerein/v1/h/h1/event", true},
		{"denies host publication to the retired host live topic", host, ActionPublish, "whalerein/v1/h/h1/live", false},
		{"allows host publication to a device live preview", host, ActionPublish, "whalerein/v1/h/h1/d/d1/live", true},
		{"denies host publication to another host device live preview", host, ActionPublish, "whalerein/v1/h/h2/d/d1/live", false},
		{"denies host subscription to live previews", host, ActionSubscribe, "whalerein/v1/h/h1/live", false},
		{"denies host publication to request topics", host, ActionPublish, "whalerein/v1/h/h1/request", false},
		{"denies host publication to device event topics", host, ActionPublish, "whalerein/v1/h/h1/d/d1/event", false},
		{"allows device subscription to its granted event topic", device, ActionSubscribe, "whalerein/v1/h/h1/d/d1/event", true},
		{"allows device subscription to its granted live topic", device, ActionSubscribe, "whalerein/v1/h/h1/d/d1/live", true},
		{"allows device subscription to its query replies", device, ActionSubscribe, "whalerein/v1/h/h1/d/d1/reply", true},
		{"allows device publication of its own query", device, ActionPublish, "whalerein/v1/h/h1/d/d1/query", true},
		{"denies device publication of another device query", device, ActionPublish, "whalerein/v1/h/h1/d/d2/query", false},
		{"denies device subscription to another device live topic", device, ActionSubscribe, "whalerein/v1/h/h1/d/d2/live", false},
		{"denies device subscription to host live topic", device, ActionSubscribe, "whalerein/v1/h/h1/live", false},
		{"denies device publication to live previews", device, ActionPublish, "whalerein/v1/h/h1/d/d1/live", false},
		{"denies device subscription to another device events", device, ActionSubscribe, "whalerein/v1/h/h1/d/d2/event", false},
		{"denies device subscription to host event topic", device, ActionSubscribe, "whalerein/v1/h/h1/event", false},
		{"denies device wildcard subscriptions", device, ActionSubscribe, "whalerein/v1/h/h1/d/+/event", false},
		{"denies device subscription to last wills", device, ActionSubscribe, "whalerein/v1/presence/device/+", false},
		{"denies publication to the retired device will topic", device, ActionPublish, "whalerein/v1/presence/device/d1", false},
		{"denies device publication to another device last will", device, ActionPublish, "whalerein/v1/presence/device/d2", false},
		{"denies device publication to a will wildcard", device, ActionPublish, "whalerein/v1/presence/device/+", false},
		{"denies device publication to request topic", device, ActionPublish, "whalerein/v1/h/h1/request", false},
		{"denies unknown broker principal", BrokerIdentity{Kind: "other"}, ActionSubscribe, "whalerein/v1/h/h1/request", false},
		{"denies unsupported ACL action", host, "admin", "whalerein/v1/h/h1/request", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			allowed, err := projectedTopicPermission(ctx, service, tc.identity, tc.action, tc.topic)
			if err != nil {
				t.Fatalf("err = %v", err)
			}
			if allowed != tc.allow {
				t.Fatalf("allowed = %v, want %v", allowed, tc.allow)
			}
		})
	}
	fs.grants[grantKey("h1", "d1")] = false
	if allowed, _ := projectedTopicPermission(ctx, service, device, ActionSubscribe, "whalerein/v1/h/h1/d/d1/event"); allowed {
		t.Fatal("revoked grant allowed")
	}
	fs.grants[grantKey("h1", "d1")] = true
	fs.listGrantErr = errors.New("db down")
	if _, err := projectedTopicPermission(ctx, service, device, ActionSubscribe, "whalerein/v1/h/h1/d/d1/event"); err == nil {
		t.Fatal("expected store error")
	}
}

func successAck(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
	var notice whalereinv1.RevocationNotice
	if err := proto.Unmarshal(req.GetBody(), &notice); err != nil {
		return nil, err
	}
	ack, _ := proto.Marshal(&whalereinv1.RevocationAck{ReplayId: notice.GetReplayId(), DeviceIds: notice.GetDeviceIds()})
	return &whalereinv1.HostResult{Status: whalereinv1.OnlineStatus_succeeded, ResultBody: ack}, nil
}

func TestRevokeDeviceDeniesAccessAndReplaysHostNotices(t *testing.T) {
	service, fs, _, presence, transport, enforcer := newServiceWithFakes(t)
	ctx := context.Background()
	const credential = "fixture-device-credential"
	fs.devices["d1"] = store.Device{DeviceID: "d1", AuthHash: HashToken(credential)}
	fs.hosts["h1"] = store.Host{HostID: "h1"}
	fs.hosts["h2"] = store.Host{HostID: "h2"}
	fs.grants[grantKey("h1", "d1")] = true
	fs.grants[grantKey("h2", "d1")] = true
	presence.online["h1"] = true
	transport.awaitFn = successAck

	if _, err := service.AuthenticateDeviceToken(ctx, credential); err != nil {
		t.Fatalf("initial device authentication: %v", err)
	}
	if err := service.RevokeDevice(ctx, "d1"); err != nil {
		t.Fatal(err)
	}
	if len(transport.disconnected) != 0 {
		t.Fatalf("authorization revocation used an unfenced username disconnect: %v", transport.disconnected)
	}
	if len(enforcer.calls) != 1 || enforcer.calls[0] != "device:d1" {
		t.Fatalf("scoped enforcer calls = %v", enforcer.calls)
	}
	if len(fs.markCalls) != 1 || fs.markCalls[0] != "h1:d1" {
		t.Fatalf("mark calls = %v", fs.markCalls)
	}
	if len(transport.awaited) != 1 {
		t.Fatalf("awaited = %d", len(transport.awaited))
	}
	var notice whalereinv1.RevocationNotice
	if err := proto.Unmarshal(transport.awaited[0].GetBody(), &notice); err != nil {
		t.Fatal(err)
	}
	if notice.GetFinal() || len(notice.GetDeviceIds()) != 1 || notice.GetDeviceIds()[0] != "d1" {
		t.Fatalf("notice = %+v", &notice)
	}

	if _, err := service.AuthenticateDeviceToken(ctx, credential); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("revoked device authentication: %v", err)
	}
	if err := service.RevokeDevice(ctx, "d1"); err != nil {
		t.Fatalf("repeat revoke: %v", err)
	}

	if err := service.RevokeDevice(ctx, "missing"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("missing = %v", err)
	}
	if err := service.RevokeDevice(ctx, ""); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("empty = %v", err)
	}

	// Transport failure leaves replayed_at unset.
	fs.devices["d2"] = store.Device{DeviceID: "d2"}
	fs.grants[grantKey("h1", "d2")] = true
	transport.awaitErr = errors.New("timeout")
	if err := service.RevokeDevice(ctx, "d2"); err != nil {
		t.Fatalf("transport error should not fail the API: %v", err)
	}
	transport.awaitErr = nil

	// Invalid acknowledgements do not mark replay.
	for name, fn := range map[string]func(*whalereinv1.HostRequest) (*whalereinv1.HostResult, error){
		"does not acknowledge revocation when host returns nil result": func(*whalereinv1.HostRequest) (*whalereinv1.HostResult, error) { return nil, nil },
		"rejects revocation when host result is failed": func(*whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
			return &whalereinv1.HostResult{Status: whalereinv1.OnlineStatus_failed}, nil
		},
		"rejects revocation with malformed acknowledgement": func(*whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
			return &whalereinv1.HostResult{Status: whalereinv1.OnlineStatus_succeeded, ResultBody: []byte("x")}, nil
		},
		"rejects acknowledgement with a different replay ID": func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
			ack, _ := proto.Marshal(&whalereinv1.RevocationAck{ReplayId: "other", DeviceIds: []string{"d3"}})
			return &whalereinv1.HostResult{Status: whalereinv1.OnlineStatus_succeeded, ResultBody: ack}, nil
		},
		"rejects acknowledgement omitting the revoked device": func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
			var notice whalereinv1.RevocationNotice
			_ = proto.Unmarshal(req.GetBody(), &notice)
			ack, _ := proto.Marshal(&whalereinv1.RevocationAck{ReplayId: notice.GetReplayId()})
			return &whalereinv1.HostResult{Status: whalereinv1.OnlineStatus_succeeded, ResultBody: ack}, nil
		},
	} {
		t.Run(name, func(t *testing.T) {
			fs.devices["d3"] = store.Device{DeviceID: "d3"}
			fs.grants[grantKey("h1", "d3")] = true
			fs.markCalls = nil
			transport.awaitFn = fn
			if err := service.RevokeDevice(ctx, "d3"); err != nil {
				t.Fatal(err)
			}
			if len(fs.markCalls) != 0 {
				t.Fatalf("marked after invalid ack: %v", fs.markCalls)
			}
		})
	}

	transport.awaitFn = successAck
	fs.devices["d4"] = store.Device{DeviceID: "d4"}
	fs.grants[grantKey("h1", "d4")] = true
	transport.disconnectErr = errors.New("kick failed")
	if err := service.RevokeDevice(ctx, "d4"); err != nil {
		t.Fatalf("disconnect error should be non-fatal: %v", err)
	}
	transport.disconnectErr = nil

	fs.devices["d5"] = store.Device{DeviceID: "d5"}
	fs.grants[grantKey("h1", "d5")] = true
	fs.markErr = errors.New("db down")
	if err := service.RevokeDevice(ctx, "d5"); err == nil {
		t.Fatal("expected mark error")
	}
	fs.markErr = nil
	fs.revokeErr = errors.New("db down")
	if err := service.RevokeDevice(ctx, "d1"); err == nil {
		t.Fatal("expected revoke error")
	}
}

func TestReplayPendingRevocationsWaitsForAcknowledgement(t *testing.T) {
	service, fs, _, transport := newService(t)
	ctx := context.Background()
	now := time.Now()
	fs.pending = []store.Revocation{{DeviceID: "d1", RevokedAt: now.Add(-time.Minute)}, {DeviceID: "d2", RevokedAt: now}}
	transport.awaitFn = successAck
	if err := service.ReplayPendingRevocations(ctx, "h1"); err != nil {
		t.Fatal(err)
	}
	if len(transport.awaited) != 2 || len(transport.published) != 0 {
		t.Fatalf("awaited=%d published=%d", len(transport.awaited), len(transport.published))
	}
	var pendingNotice, final whalereinv1.RevocationNotice
	if err := proto.Unmarshal(transport.awaited[0].GetBody(), &pendingNotice); err != nil {
		t.Fatal(err)
	}
	if final := pendingNotice.GetFinal(); final {
		t.Fatal("pending batch marked final")
	}
	if err := proto.Unmarshal(transport.awaited[1].GetBody(), &final); err != nil {
		t.Fatal(err)
	}
	if !final.GetFinal() || len(final.GetDeviceIds()) != 0 {
		t.Fatalf("final = %+v", &final)
	}
	if len(fs.markCalls) != 1 || fs.markCalls[0] != "h1:d1,d2" {
		t.Fatalf("mark calls = %v", fs.markCalls)
	}

	// No pending rows still publishes the final empty batch and awaits its ack.
	transport.awaited = nil
	transport.published = nil
	if err := service.ReplayPendingRevocations(ctx, "h2"); err != nil {
		t.Fatal(err)
	}
	if len(transport.awaited) != 1 || len(transport.published) != 0 {
		t.Fatalf("empty replay awaited=%d published=%d", len(transport.awaited), len(transport.published))
	}

	// A failed pending ack must not publish final.
	fs.pending = []store.Revocation{{DeviceID: "d3", RevokedAt: now}}
	transport.awaited = nil
	transport.published = nil
	transport.awaitErr = errors.New("timeout")
	if err := service.ReplayPendingRevocations(ctx, "h1"); err == nil {
		t.Fatal("expected ack error")
	}
	if len(transport.awaited) != 1 {
		t.Fatalf("final should not be attempted: %d", len(transport.awaited))
	}
	transport.awaitErr = nil
	transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		ack, _ := proto.Marshal(&whalereinv1.RevocationAck{ReplayId: "wrong"})
		return &whalereinv1.HostResult{Status: whalereinv1.OnlineStatus_succeeded, ResultBody: ack}, nil
	}
	if err := service.ReplayPendingRevocations(ctx, "h1"); err == nil {
		t.Fatal("expected ack validation error")
	}
	transport.awaitFn = successAck
	fs.markErr = errors.New("db down")
	if err := service.ReplayPendingRevocations(ctx, "h1"); err == nil {
		t.Fatal("expected mark error")
	}
	fs.markErr = nil
	transport.awaitErr = errors.New("ws down")
	fs.pending = nil
	transport.awaited = nil
	if err := service.ReplayPendingRevocations(ctx, "h1"); err == nil {
		t.Fatal("expected final await error")
	}
	transport.awaitErr = nil
	fs.pendingErr = errors.New("db down")
	if err := service.ReplayPendingRevocations(ctx, "h1"); err == nil {
		t.Fatal("expected pending error")
	}
	if err := service.ReplayPendingRevocations(ctx, ""); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("empty host = %v", err)
	}
}

func TestOpaqueIDAndHostRevocationRequestRejectInvalidSignatures(t *testing.T) {
	first, second := opaqueID(), opaqueID()
	if first == second || len(first) < 20 {
		t.Fatal("opaque id")
	}
	notice := &whalereinv1.RevocationNotice{ReplayId: "r", DeviceIds: []string{"d"}}
	req, err := revocationRequest("h1", notice, 1, time.Unix(10, 0))
	if err != nil || req.GetHostId() != "h1" || req.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_REVOCATION {
		t.Fatalf("req = %+v err=%v", req, err)
	}
	if err := verifyRevocationAck(nil, notice); err == nil {
		t.Fatal("nil ack")
	}
}

func TestRevocationAuditIncludesOriginEvenWhenHostOffline(t *testing.T) {
	service, fs, _, _ := newService(t)
	var output bytes.Buffer
	service.logger = slog.New(slog.NewJSONHandler(&output, nil))
	fs.devices["device-audit-raw"] = store.Device{DeviceID: "device-audit-raw"}
	fs.grants[grantKey("h1", "device-audit-raw")] = true
	ctx := diagnostics.WithTraceID(context.Background(), "operation-audit")
	if err := service.RevokeDevice(ctx, "device-audit-raw"); err != nil {
		t.Fatal(err)
	}
	var record map[string]any
	if err := json.Unmarshal(bytes.TrimSpace(output.Bytes()), &record); err != nil {
		t.Fatal(err)
	}
	if record["source"] != "device_request" || record["trace_id"] != "operation-audit" || record["msg"] != "revocation committed" || record["revoked_at_unix_ms"] == nil {
		t.Fatal("missing revocation provenance")
	}
	if strings.Contains(output.String(), "device-audit-raw") {
		t.Fatal("raw device leaked")
	}
	output.Reset()
	fs.grants[grantKey("h1", "device-audit-raw")] = true
	if err := service.RevokeHostGrantProof(ctx, testGrantProof("h1", "device-audit-raw")); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(output.String(), `"source":"host_settings"`) {
		t.Fatal("missing host origin")
	}
}

func TestDeviceCanOnlyPublishItsOwnReadyAdvertisement(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	fs.grants[grantKey("h1", "d1")] = true
	identity := BrokerIdentity{Kind: KindDevice, DeviceID: "d1"}
	for _, item := range []struct {
		action  string
		topic   string
		allowed bool
	}{
		{ActionPublish, "whalerein/v1/h/h1/d/d1/ready", true},
		{ActionSubscribe, "whalerein/v1/h/h1/d/d1/ready", false},
		{ActionPublish, "whalerein/v1/h/h1/d/other/ready", false},
		{ActionPublish, "whalerein/v1/h/h1/d/d1/event", false},
		{ActionPublish, "whalerein/v1/h/h1/d/d1/notice", false},
		// The retired device acknowledgement topic is denied.
		{ActionPublish, "whalerein/v1/h/h1/d/d1/ack", false},
	} {
		allowed, err := projectedTopicPermission(ctx, service, identity, item.action, item.topic)
		if err != nil || allowed != item.allowed {
			t.Fatalf("invalid ready authorization for %s %s: allowed=%v err=%v", item.action, item.topic, allowed, err)
		}
	}
	fs.listGrantErr = errors.New("offline")
	if _, err := projectedTopicPermission(ctx, service, identity, ActionPublish, "whalerein/v1/h/h1/d/d1/ready"); err == nil {
		t.Fatal("authorization lookup failure ignored")
	}
}

type repairDuringRevoke struct {
	*fakeStore
	repair func()
}

func (r *repairDuringRevoke) RevokeDeviceGrants(ctx context.Context, deviceID string, at time.Time) ([]string, bool, error) {
	hosts, exists, err := r.fakeStore.RevokeDeviceGrants(ctx, deviceID, at)
	r.repair()
	return hosts, exists, err
}

func TestRevocationAfterConcurrentRepairDoesNotSendAnOldGrantNotice(t *testing.T) {
	service, fs, presence, transport := newService(t)
	fs.devices["d"] = store.Device{DeviceID: "d"}
	fs.hosts["h"] = store.Host{HostID: "h"}
	fs.grants[grantKey("h", "d")] = true
	presence.online["h"] = true
	repairing := &repairDuringRevoke{fakeStore: fs, repair: func() {
		fs.grants[grantKey("h", "d")] = true
		fs.pending = nil
	}}
	service.store = repairing
	if err := service.RevokeDevice(context.Background(), "d"); err != nil {
		t.Fatal(err)
	}
	if len(transport.awaited) != 0 {
		t.Fatal("stale notice sent after repair")
	}
	if !fs.grants[grantKey("h", "d")] {
		t.Fatal("repair grant removed")
	}
}

func TestReplayCarriesEachGrantGenerationAndUsesItForAcknowledgement(t *testing.T) {
	service, fs, _, transport := newService(t)
	fs.pending = []store.Revocation{{DeviceID: "a", GrantGeneration: 2, RevokedAt: time.Unix(10, 0)}, {DeviceID: "b", GrantGeneration: 7, RevokedAt: time.Unix(20, 0)}}
	transport.awaitFn = func(request *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		var notice whalereinv1.RevocationNotice
		if err := proto.Unmarshal(request.Body, &notice); err != nil {
			t.Fatal(err)
		}
		if !notice.Final && (notice.GrantGenerations["a"] != 2 || notice.GrantGenerations["b"] != 7) {
			t.Fatal("grant incarnation lost in replay batch")
		}
		return successAck(request)
	}
	if err := service.ReplayPendingRevocations(context.Background(), "h"); err != nil {
		t.Fatal(err)
	}
}

func TestAuthenticateBrokerUsesAnEnrollmentCredentialForManagedHosts(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	fs.credentials["h1"] = store.EnrollmentCredential{
		HostID:               "h1",
		BrokerCredentialHash: HashToken("enrollment-secret"),
		State:                "enrollment_pending",
	}

	identity, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "enrollment-secret")
	if err != nil {
		t.Fatalf("an enrolled Host credential was refused: %v", err)
	}
	if identity.Kind != KindHost || identity.HostID != "h1" {
		t.Fatalf("unexpected identity %+v", identity)
	}
	if _, ok := fs.hosts["h1"]; !ok {
		t.Fatal("the Host projection row was not ensured")
	}
	// The shared provisioning token is not accepted for a managed enrollment.
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("the shared token must not authenticate a managed Host: %v", err)
	}
	// A credential issued for another Host is cross-profile and must fail.
	fs.credentials["h2"] = store.EnrollmentCredential{
		HostID:               "h2",
		BrokerCredentialHash: HashToken("h2-secret"),
		State:                "enrollment_ready",
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "h2-secret"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a cross-profile credential was accepted: %v", err)
	}
	// A disabled enrollment is revoked even with the previously valid
	// credential and even when the shared token is configured.
	disabled := time.Now().UTC()
	fs.credentials["h1"] = store.EnrollmentCredential{
		HostID:               "h1",
		BrokerCredentialHash: HashToken("enrollment-secret"),
		State:                "enrollment_disabled",
		DisabledAt:           &disabled,
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "enrollment-secret"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a disabled enrollment was accepted: %v", err)
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-h1", "host:h1", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a disabled enrollment fell back to the shared token: %v", err)
	}
}

func TestAuthenticateBrokerKeepsStandaloneHostProvisioning(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	// No external enrollment row exists for a Standalone Host. The shared
	// provisioning token remains the only Standalone credential, so this path
	// preserves existing deployments and the identity-transport fixture.
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-standalone", "host:standalone", "host-token"); err != nil {
		t.Fatalf("standalone Host provisioning was refused: %v", err)
	}
	if _, ok := fs.hosts["standalone"]; !ok {
		t.Fatal("the standalone Host projection row was not ensured")
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-standalone", "host:standalone", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a wrong standalone credential was accepted: %v", err)
	}
	// External account mode removes the shared-token fallback entirely, so an
	// unenrolled Host principal is denied before the projection is created.
	service.cfg.RequireHostEnrollment = true
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-unknown", "host:unknown", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("external mode accepted an unenrolled Host: %v", err)
	}
	if _, ok := fs.hosts["unknown"]; ok {
		t.Fatal("external mode projected an unenrolled Host")
	}
	service.cfg.RequireHostEnrollment = false

	fs.credentialErr = errors.New("database unavailable")
	if _, err := service.AuthenticateBroker(ctx, "whalerein-host-standalone", "host:standalone", "host-token"); err == nil {
		t.Fatal("a store failure must be surfaced")
	}
}

func TestDisableHostScopeFencesAdmissionAndClosesTheHost(t *testing.T) {
	service, fs, admission, presence, _, enforcer := newServiceWithFakes(t)
	ctx := context.Background()
	fs.grants[grantKey("h1", "d1")] = true
	fs.grants[grantKey("h1", "d2")] = true
	hostConnection := store.ScopeConnection{
		Ref: store.ConnectionRef{Epoch: "epoch", ID: 9}, ClientID: "whalerein-host-h1",
	}
	presence.hostConns = map[string]store.ScopeConnection{"h1": hostConnection}
	scope := store.RevocationScope{HostID: "h1", Grants: []store.ScopeGrant{
		{HostID: "h1", DeviceID: "d1", GrantGeneration: 4},
		{HostID: "h1", DeviceID: "d2", GrantGeneration: 7},
	}}
	_, err := service.DisableHostScope(ctx, scope)
	if err != nil {
		t.Fatal(err)
	}
	if !admission.denied[grantKey("h1", "d1")] || !admission.denied[grantKey("h1", "d2")] {
		t.Fatalf("local admission was not fenced: %+v", admission.denied)
	}
	seen := map[string]bool{}
	for _, call := range enforcer.calls {
		seen[call] = true
	}
	if !seen["host:h1"] {
		t.Fatalf("the Host session was not closed: %v", enforcer.calls)
	}
	if !seen["host-grant:h1:d1"] || !seen["host-grant:h1:d2"] {
		t.Fatalf("the revoked grants were not denied: %v", enforcer.calls)
	}
	if enforcer.scope.HostConnection == nil || *enforcer.scope.HostConnection != hostConnection {
		t.Fatalf("frozen Host connection lost: %+v", enforcer.scope)
	}
	if _, err := service.DisableHostScope(ctx, store.RevocationScope{}); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("an empty host id must be refused, got %v", err)
	}
	enforcer.err = errors.New("line unavailable")
	if _, err := service.DisableHostScope(ctx, scope); err == nil {
		t.Fatal("an enforcement failure must be surfaced")
	}
}

func TestReplayPendingRevocationsDrainsConcurrentRevocationBeforeFinal(t *testing.T) {
	service, fs, _, transport := newService(t)
	ctx := context.Background()
	now := time.Now()
	fs.pending = []store.Revocation{{DeviceID: "d1", RevokedAt: now.Add(-time.Minute), GrantGeneration: 1}}
	injected := false
	transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		var notice whalereinv1.RevocationNotice
		if err := proto.Unmarshal(req.GetBody(), &notice); err == nil && !notice.GetFinal() && !injected {
			injected = true
			// A concurrent revocation commits while batch 1 is awaiting Host ack.
			fs.pending = []store.Revocation{{DeviceID: "d2", RevokedAt: now, GrantGeneration: 2}}
		}
		return successAck(req)
	}
	if err := service.ReplayPendingRevocations(ctx, "h1"); err != nil {
		t.Fatal(err)
	}
	// Expect 3 notices: batch 1 (d1), batch 2 (d2), then Final: true.
	if len(transport.awaited) != 3 {
		t.Fatalf("awaited = %d notices, want 3 (d1, d2, final)", len(transport.awaited))
	}
	var second, final whalereinv1.RevocationNotice
	if err := proto.Unmarshal(transport.awaited[1].GetBody(), &second); err != nil {
		t.Fatal(err)
	}
	if second.GetFinal() || len(second.GetDeviceIds()) != 1 || second.GetDeviceIds()[0] != "d2" {
		t.Fatalf("second notice = %+v, want non-final d2", &second)
	}
	if err := proto.Unmarshal(transport.awaited[2].GetBody(), &final); err != nil {
		t.Fatal(err)
	}
	if !final.GetFinal() {
		t.Fatalf("third notice = %+v, want final=true", &final)
	}
}
