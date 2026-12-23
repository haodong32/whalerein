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
	listErr             error
	listCalls           int
	credentials         map[string]store.EnrollmentCredential
	events              *[]string
	grantGens           map[string]store.AdmissionGrant
	enrollments         map[string]store.ExternalEnrollment
	enrollmentErr       error
	revokeGenerationErr error
	standalone          map[string]store.StandaloneHostCredential
	standaloneErr       error
	ensureCalls         int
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
		standalone:  map[string]store.StandaloneHostCredential{},
	}
}

func grantKey(hostID, deviceID string) string { return hostID + "|" + deviceID }

func (f *fakeStore) EnsureHost(_ context.Context, hostID string) (store.Host, error) {
	f.ensureCalls++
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

func (f *fakeStore) StandaloneHostCredential(_ context.Context, hostID string) (store.StandaloneHostCredential, error) {
	if f.standaloneErr != nil {
		return store.StandaloneHostCredential{}, f.standaloneErr
	}
	credential, ok := f.standalone[hostID]
	if !ok {
		return store.StandaloneHostCredential{}, store.ErrNotFound
	}
	return credential, nil
}

func (f *fakeStore) GetHost(_ context.Context, hostID string) (store.Host, error) {
	host, ok := f.hosts[hostID]
	if !ok {
		return store.Host{}, store.ErrNotFound
	}
	return host, nil
}

func (f *fakeStore) ListAuthorizedHosts(_ context.Context, deviceID string) ([]store.Host, error) {
	if f.listErr != nil {
		return nil, f.listErr
	}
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

func (f *fakeStore) HostRelayCredential(_ context.Context, hostID string) (store.EnrollmentCredential, error) {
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
	online          map[string]bool
	err             error
	connections     map[string][]store.ScopeConnection
	hostConnections map[string][]store.ScopeConnection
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

func (f *fakePresence) HostConnections(hostID string) []store.ScopeConnection {
	return append([]store.ScopeConnection(nil), f.hostConnections[hostID]...)
}

func (f *fakePresence) HostScopeConnection(hostID string) (store.ScopeConnection, bool) {
	list := f.hostConnections[hostID]
	if len(list) == 0 {
		return store.ScopeConnection{}, false
	}
	return list[len(list)-1], true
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
	if _, err := New(complete); err != nil {
		t.Fatalf("managed sessions rejected: %v", err)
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

func TestAuthenticateHostRejectsInvalidInputAndStoreErrors(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	if err := service.AuthenticateHost(ctx, "", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("empty hostID = %v", err)
	}
	if err := service.AuthenticateHost(ctx, "h1", "host-token"); err != nil {
		t.Fatalf("AuthenticateHost err = %v", err)
	}
	if _, ok := fs.hosts["h1"]; !ok {
		t.Fatal("host not provisioned")
	}
	if err := service.AuthenticateHost(ctx, "h1", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("host wrong = %v", err)
	}
	fs.ensureErr = errors.New("db down")
	if err := service.AuthenticateHost(ctx, "h2", "host-token"); err == nil {
		t.Fatal("expected ensure host error")
	}
	fs.ensureErr = nil
	service.cfg.HostProvisioningToken = ""
	if err := service.AuthenticateHost(ctx, "h3", ""); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unconfigured provisioning token = %v", err)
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

func TestAuthenticateHostUsesAnEnrollmentCredentialForManagedHosts(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	fs.credentials["h1"] = store.EnrollmentCredential{
		HostID:              "h1",
		RelayCredentialHash: HashToken("enrollment-secret"),
		State:               "enrollment_pending",
	}

	if err := service.AuthenticateHost(ctx, "h1", "enrollment-secret"); err != nil {
		t.Fatalf("an enrolled Host credential was refused: %v", err)
	}
	if _, ok := fs.hosts["h1"]; !ok {
		t.Fatal("the Host projection row was not ensured")
	}
	// The shared provisioning token is not accepted for a managed enrollment.
	if err := service.AuthenticateHost(ctx, "h1", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("the shared token must not authenticate a managed Host: %v", err)
	}
	// A credential issued for another Host is cross-profile and must fail.
	fs.credentials["h2"] = store.EnrollmentCredential{
		HostID:              "h2",
		RelayCredentialHash: HashToken("h2-secret"),
		State:               "enrollment_ready",
	}
	if err := service.AuthenticateHost(ctx, "h1", "h2-secret"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a cross-profile credential was accepted: %v", err)
	}
	// A disabled enrollment is revoked even with the previously valid
	// credential and even when the shared token is configured.
	disabled := time.Now().UTC()
	fs.credentials["h1"] = store.EnrollmentCredential{
		HostID:              "h1",
		RelayCredentialHash: HashToken("enrollment-secret"),
		State:               "enrollment_disabled",
		DisabledAt:          &disabled,
	}
	if err := service.AuthenticateHost(ctx, "h1", "enrollment-secret"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a disabled enrollment was accepted: %v", err)
	}
	if err := service.AuthenticateHost(ctx, "h1", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a disabled enrollment fell back to the shared token: %v", err)
	}
}

func TestAuthenticateHostKeepsStandaloneHostProvisioning(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	// No external enrollment row exists for a Standalone Host. The shared
	// provisioning token remains the only Standalone credential, so this path
	// preserves existing deployments and the identity-transport fixture.
	if err := service.AuthenticateHost(ctx, "standalone", "host-token"); err != nil {
		t.Fatalf("standalone Host provisioning was refused: %v", err)
	}
	if _, ok := fs.hosts["standalone"]; !ok {
		t.Fatal("the standalone Host projection row was not ensured")
	}
	if err := service.AuthenticateHost(ctx, "standalone", "wrong"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("a wrong standalone credential was accepted: %v", err)
	}
	// External account mode removes the shared-token fallback entirely, so an
	// unenrolled Host principal is denied before the projection is created.
	service.cfg.RequireHostEnrollment = true
	if err := service.AuthenticateHost(ctx, "unknown", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("external mode accepted an unenrolled Host: %v", err)
	}
	if _, ok := fs.hosts["unknown"]; ok {
		t.Fatal("external mode projected an unenrolled Host")
	}
	service.cfg.RequireHostEnrollment = false

	fs.credentialErr = errors.New("database unavailable")
	if err := service.AuthenticateHost(ctx, "standalone", "host-token"); err == nil {
		t.Fatal("a store failure must be surfaced")
	}

	fs.credentialErr = nil
	service.revocations = staleRevocations{}
	if err := service.AuthenticateHost(ctx, "standalone", "host-token"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("stale revocations host auth error = %v, want %v", err, ErrUnavailable)
	}
}

type staleRevocations struct{}

func (staleRevocations) Fresh(time.Time) bool { return false }

func TestDisableHostScopeFencesAdmissionAndClosesTheHost(t *testing.T) {
	service, fs, admission, presence, _, enforcer := newServiceWithFakes(t)
	ctx := context.Background()
	fs.grants[grantKey("h1", "d1")] = true
	fs.grants[grantKey("h1", "d2")] = true
	hostConnection := store.ScopeConnection{
		Ref: store.ConnectionRef{Epoch: "epoch", ID: 9}, ClientID: "whalerein-host-h1",
	}
	presence.hostConnections = map[string][]store.ScopeConnection{"h1": {hostConnection}}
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
	if len(enforcer.scope.HostConnections) != 1 || enforcer.scope.HostConnections[0] != hostConnection {
		t.Fatalf("frozen Host connection set lost: %+v", enforcer.scope.HostConnections)
	}
	if enforcer.scope.EnrollmentSuperseded {
		t.Fatal("current generation removal was marked superseded")
	}
	if _, err := service.DisableHostScope(ctx, store.RevocationScope{}); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("an empty host id must be refused, got %v", err)
	}
	enforcer.err = errors.New("line unavailable")
	if _, err := service.DisableHostScope(ctx, scope); err == nil {
		t.Fatal("an enforcement failure must be surfaced")
	}
}

// A reconnect overlap can leave two live Host sockets when the enrollment is
// disabled. The frozen Host-disable scope must carry both instances so
// enforcement closes every one of them, while keeping the newest as the
// primary receipt reference.
func TestDisableHostScopeFreezesEveryOverlappingHostConnection(t *testing.T) {
	service, fs, admission, presence, _, enforcer := newServiceWithFakes(t)
	ctx := context.Background()
	fs.grants[grantKey("h1", "d1")] = true
	older := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch", ID: 7}, ClientID: "host:h1"}
	newer := store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "epoch", ID: 8}, ClientID: "host:h1"}
	presence.hostConnections = map[string][]store.ScopeConnection{"h1": {older, newer}}
	scope := store.RevocationScope{HostID: "h1", Grants: []store.ScopeGrant{
		{HostID: "h1", DeviceID: "d1", GrantGeneration: 4},
	}}
	if _, err := service.DisableHostScope(ctx, scope); err != nil {
		t.Fatal(err)
	}
	if !admission.denied[grantKey("h1", "d1")] {
		t.Fatal("local admission was not fenced")
	}
	if len(enforcer.scope.HostConnections) != 2 ||
		enforcer.scope.HostConnections[0] != older || enforcer.scope.HostConnections[1] != newer {
		t.Fatalf("frozen Host connection overlap = %+v", enforcer.scope.HostConnections)
	}
	if enforcer.scope.HostConnection == nil || *enforcer.scope.HostConnection != newer {
		t.Fatalf("primary frozen Host connection = %+v, want newest %+v", enforcer.scope.HostConnection, newer)
	}
	if enforcer.scope.EnrollmentSuperseded {
		t.Fatal("overlapping current-generation removal was marked superseded")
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
