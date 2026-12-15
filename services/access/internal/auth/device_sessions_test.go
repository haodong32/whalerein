package auth

import (
	"bytes"
	"context"
	"errors"
	"sort"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type managedAuthFixture struct {
	permit store.DeviceSession
	hosts  map[string]bool
	err    error
}

// permitVerifierFixture returns the verified claims for the test token.
type permitVerifierFixture struct {
	permit store.DeviceSession
	err    error
}

func (f *permitVerifierFixture) VerifySessionPermit(token string, _ time.Time) (store.DeviceSession, error) {
	if f.err != nil {
		return store.DeviceSession{}, f.err
	}
	if token != "session token" {
		return store.DeviceSession{}, errors.New("permit does not match this service")
	}
	return f.permit, nil
}

// freshnessFixture reports a proven-current revocation cursor.
type freshnessFixture struct{ fresh bool }

func (f freshnessFixture) Fresh(time.Time) bool { return f.fresh }

func (f *managedAuthFixture) AdmitDeviceSession(_ context.Context, permit store.DeviceSession, _ time.Time) error {
	f.permit = permit
	return f.err
}

func (f *managedAuthFixture) DeviceSessionByCredential(_ context.Context, digest []byte, _ time.Time) (store.DeviceSession, error) {
	if !bytes.Equal(digest, f.permit.CredentialHash) {
		return store.DeviceSession{}, store.ErrNotFound
	}
	return f.permit, f.err
}

func (f *managedAuthFixture) ActiveDeviceSession(_ context.Context, id string, _ time.Time) (store.DeviceSession, error) {
	if id != f.permit.ID {
		return store.DeviceSession{}, store.ErrNotFound
	}
	return f.permit, f.err
}

func (f *managedAuthFixture) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return f.hosts, f.err
}

func (f *managedAuthFixture) ListDeviceSessionHostsPage(_ context.Context, _ store.DeviceSession, limit, offset int) ([]store.Host, error) {
	ids := make([]string, 0, len(f.hosts))
	for id, granted := range f.hosts {
		if granted {
			ids = append(ids, id)
		}
	}
	sort.Strings(ids)
	hosts := make([]store.Host, 0, limit)
	for _, id := range ids[min(offset, len(ids)):min(offset+limit, len(ids))] {
		hosts = append(hosts, store.Host{HostID: id})
	}
	return hosts, f.err
}

func TestManagedHostPageRequiresACurrentSession(t *testing.T) {
	service, _, _, _ := newService(t)
	ctx := context.Background()
	identity := Identity{DeviceID: "device", SessionID: "session"}
	if views, truncated, err := service.ListHosts(ctx, identity, 1, 0); views != nil || truncated || !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("missing session provider: hosts=%v truncated=%v err=%v", views, truncated, err)
	}
}

// Managed device tokens require a current session permit and enforce the exact
// workspace's Host grants.
func TestManagedAuthorizationScopesDeviceAccess(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	fixture := &managedAuthFixture{
		permit: store.DeviceSession{
			ID: "native-app-1", DeviceID: "device", AuthorityRevision: "revision",
			CredentialHash: HashToken("session token"), Revision: 3, ExpiresAt: time.Now().Add(time.Minute),
			ProofPublicKey: bytes.Repeat([]byte{2}, 32),
		},
		hosts: map[string]bool{"eligible": true},
	}
	service.sessions = fixture
	service.permits = &permitVerifierFixture{permit: fixture.permit}
	service.revocations = freshnessFixture{fresh: true}
	service.cfg.SessionAuthorityRevision = "revision"
	service.cfg.RequireDeviceSession = true
	for _, id := range []string{"eligible", "unrelated"} {
		fs.hosts[id] = store.Host{HostID: id}
		fs.grants[grantKey(id, "device")] = true
	}
	fs.devices["device"] = store.Device{DeviceID: "device", AuthHash: HashToken("legacy token")}
	if _, err := service.AuthenticateDeviceToken(ctx, "legacy token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("managed mode accepted old HTTP token: %v", err)
	}
	identity, err := service.AuthenticateDeviceToken(ctx, "session token")
	if err != nil || identity.DeviceID != "device" || identity.SessionID != fixture.permit.ID {
		t.Fatalf("authentication = %+v %v", identity, err)
	}
	if err := service.AuthorizeHost(ctx, identity, "eligible"); err != nil {
		t.Fatal(err)
	}
	if err := service.AuthorizeHost(ctx, identity, "unrelated"); !errors.Is(err, ErrForbidden) {
		t.Fatalf("unrelated Host: %v", err)
	}
	if hosts, truncated, err := service.ListHosts(ctx, identity, 10, 0); err != nil || truncated ||
		len(hosts) != 1 || hosts[0].HostID != "eligible" {
		t.Fatalf("hosts=%+v truncated=%v err=%v", hosts, truncated, err)
	}
	// A node that cannot prove its revocation cursor is current refuses the
	// connection instead of admitting a possibly revoked session.
	service.revocations = freshnessFixture{fresh: false}
	if _, err := service.AuthenticateDeviceToken(ctx, "session token"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("stale revocation cursor admitted a session: %v", err)
	}
	service.revocations = freshnessFixture{fresh: true}
	fixture.err = errors.New("database unavailable")
	if _, err := service.AuthenticateDeviceToken(ctx, "session token"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("store failure classification: %v", err)
	}
	fixture.err = store.ErrPairingFenced
	if _, err := service.AuthenticateDeviceToken(ctx, "session token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("fenced session classification: %v", err)
	}
	fixture.err = errors.New("database unavailable")
	if _, _, err := service.ListHosts(ctx, identity, 10, 0); !errors.Is(err, fixture.err) {
		t.Fatalf("list store failure classification: %v", err)
	}
	if err := service.AuthorizeHost(ctx, identity, "eligible"); !errors.Is(err, fixture.err) {
		t.Fatalf("authorize store failure classification: %v", err)
	}
}
