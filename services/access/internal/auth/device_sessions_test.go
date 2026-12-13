package auth

import (
	"bytes"
	"context"
	"errors"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/authority"
	"github.com/whalerein/whalerein/services/access/internal/policy"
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
	if _, err := service.BrokerPolicy(ctx, BrokerIdentity{Kind: KindDevice, DeviceID: identity.DeviceID, SessionID: identity.SessionID}); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("missing session provider broker policy = %v", err)
	}
	errStorage := errors.New("fixture database unavailable")
	service.sessions = &managedAuthFixture{permit: store.DeviceSession{ID: identity.SessionID}, err: errStorage}
	if _, err := service.BrokerPolicy(ctx, BrokerIdentity{Kind: KindDevice, DeviceID: identity.DeviceID, SessionID: identity.SessionID}); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("unavailable session provider broker policy = %v", err)
	}
}

// Managed HTTP and WebSocket both require a current credential and the exact
// workspace's Host grants. Broker projection omits Device-wide presence.
func TestManagedAuthorizationScopesHTTPAndBroker(t *testing.T) {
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
	service.authority = deliveredAuthority("eligible", "device", "native-app-1", 1)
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
	if _, err := service.AuthenticateBroker(ctx, "whalerein-device-device", "device:device", "legacy token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("managed mode accepted old WebSocket token: %v", err)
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
	brokerIdentity, err := service.AuthenticateBroker(ctx, "whalerein-session-native-app-1-live", "session:native-app-1", "session token")
	if err != nil || brokerIdentity.DeviceID != identity.DeviceID || brokerIdentity.SessionID != identity.SessionID {
		t.Fatalf("broker authentication = %+v %v", brokerIdentity, err)
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-session-native-app-1-BAD", "session:native-app-1", "session token"); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("incorrect client ID accepted: %v", err)
	}
	if _, err := service.AuthenticateBroker(ctx, "whalerein-session-unrelated", "session:unrelated", "session token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("credential accepted under another WebSocket username: %v", err)
	}
	connection, err := service.BrokerPolicy(ctx, brokerIdentity)
	if err != nil || connection.SessionID != identity.SessionID || connection.Will != "" ||
		connection.SessionRevision != 3 || connection.SessionExpiresAt != fixture.permit.ExpiresAt.UnixMilli() ||
		len(connection.Entries) != 10 {
		t.Fatalf("connection=%+v err=%v", connection, err)
	}
	for _, entry := range connection.Entries {
		if entry.HostID != "eligible" {
			t.Fatalf("out of scope policy: %+v", entry)
		}
	}
	service.cfg.SessionAuthorityRevision = "new-revision"
	if result := service.ManagedBrokerPolicy(ctx, identity.SessionID, identity.DeviceID); result.Outcome != policy.ManagedDenied {
		t.Fatalf("stale managed session outcome = %+v", result)
	}
	// A node that cannot prove its revocation cursor is current refuses the
	// connection instead of admitting a possibly revoked session.
	service.revocations = freshnessFixture{fresh: false}
	if _, err := service.AuthenticateDeviceToken(ctx, "session token"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("stale revocation cursor admitted a session: %v", err)
	}
	service.revocations = freshnessFixture{fresh: true}
	fixture.err = errors.New("database unavailable")
	if _, err := service.AuthenticateDeviceToken(ctx, "session token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("store failure classification: %v", err)
	}
	if _, _, err := service.ListHosts(ctx, identity, 10, 0); !errors.Is(err, fixture.err) {
		t.Fatalf("list store failure classification: %v", err)
	}
	if err := service.AuthorizeHost(ctx, identity, "eligible"); !errors.Is(err, fixture.err) {
		t.Fatalf("authorize store failure classification: %v", err)
	}
	if result := service.ManagedBrokerPolicy(ctx, identity.SessionID, identity.DeviceID); result.Outcome != policy.ManagedUnavailable {
		t.Fatalf("broker store failure became %+v", result)
	}
}

// authorityDeliveryFixture is the observable publication pipeline used by the
// managed policy tests.
type authorityDeliveryFixture struct {
	publications map[string]authority.Publication
	wakes        int
}

func (f *authorityDeliveryFixture) RequestRenewal() {
	f.wakes++
}

func (f *authorityDeliveryFixture) Publication(hostID, deviceID, sessionID string) (authority.Publication, bool) {
	publication, ok := f.publications[hostID+"|"+deviceID+"|"+sessionID]
	return publication, ok
}

func deliveredAuthority(hostID, deviceID, sessionID string, generation uint64) *authorityDeliveryFixture {
	return &authorityDeliveryFixture{publications: map[string]authority.Publication{
		hostID + "|" + deviceID + "|" + sessionID: {
			HostID: hostID, DeviceID: deviceID, SessionID: sessionID,
			GrantGeneration: generation, AuthorityID: "authority-1",
			State: authority.PublicationDelivered, UpdatedAt: time.Now().UTC(),
		},
	}}
}

// A managed session is usable only after its exact grant's authority reaches
// the Host. Pending and failed publication are explicit Unavailable results,
// never an empty but successful policy.
func TestManagedBrokerPolicyRequiresDeliveredAuthority(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	fixture := &managedAuthFixture{
		permit: store.DeviceSession{
			ID: "session", DeviceID: "device", AuthorityRevision: "revision",
			CredentialHash: HashToken("session token"), Revision: 2, ExpiresAt: time.Now().Add(time.Minute),
			ProofPublicKey: bytes.Repeat([]byte{2}, 32),
		},
		hosts: map[string]bool{"host": true},
	}
	service.sessions = fixture
	service.cfg.SessionAuthorityRevision = "revision"
	fs.grants[grantKey("host", "device")] = true

	service.authority = &authorityDeliveryFixture{publications: map[string]authority.Publication{
		"host|device|session": {
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 1, State: authority.PublicationPending,
		},
	}}
	result := service.ManagedBrokerPolicy(ctx, "session", "device")
	if result.Outcome != policy.ManagedUnavailable || len(result.Connection.Entries) != 0 {
		t.Fatalf("pending authority was advertised: %+v", result)
	}

	failed := &authorityDeliveryFixture{publications: map[string]authority.Publication{
		"host|device|session": {
			HostID: "host", DeviceID: "device", SessionID: "session",
			GrantGeneration: 1, State: authority.PublicationFailed, Reason: "host timeout",
		},
	}}
	service.authority = failed
	result = service.ManagedBrokerPolicy(ctx, "session", "device")
	if result.Outcome != policy.ManagedUnavailable || !strings.Contains(result.Reason, "host timeout") || failed.wakes != 1 {
		t.Fatalf("failed authority was not visible or did not request renewal: %+v wakes=%d", result, failed.wakes)
	}

	// A delivered record for a superseded grant does not authorize the current
	// grant generation.
	stale := deliveredAuthority("host", "device", "session", 2)
	service.authority = stale
	result = service.ManagedBrokerPolicy(ctx, "session", "device")
	if result.Outcome != policy.ManagedUnavailable || stale.wakes != 1 {
		t.Fatalf("stale delivered authority authorized a replacement grant: %+v", result)
	}

	service.authority = deliveredAuthority("host", "device", "session", 1)
	result = service.ManagedBrokerPolicy(ctx, "session", "device")
	if result.Outcome != policy.ManagedAuthorized || result.Connection.SessionID != "session" {
		t.Fatalf("delivered authority did not authorize: %+v", result)
	}
	var granted bool
	for _, entry := range result.Connection.Entries {
		if entry.HostID == "host" && strings.Contains(entry.Filter, "/h/host/d/device/event") {
			granted = true
		}
	}
	if !granted {
		t.Fatalf("managed policy omitted the Host grant: %+v", result.Connection.Entries)
	}
}

// A managed session without a proof key is ineligible for any authority
// delivery, so it can never be projected as an authorized broker policy.
func TestManagedBrokerPolicyRejectsAManagedSessionWithoutAProofKey(t *testing.T) {
	service, fs, _, _ := newService(t)
	ctx := context.Background()
	service.sessions = &managedAuthFixture{
		permit: store.DeviceSession{
			ID: "session", DeviceID: "device", AuthorityRevision: "revision",
			CredentialHash: HashToken("session token"), Revision: 2, ExpiresAt: time.Now().Add(time.Minute),
		},
		hosts: map[string]bool{"host": true},
	}
	service.cfg.SessionAuthorityRevision = "revision"
	fs.grants[grantKey("host", "device")] = true
	service.authority = deliveredAuthority("host", "device", "session", 1)

	result := service.ManagedBrokerPolicy(ctx, "session", "device")
	if result.Outcome != policy.ManagedUnavailable ||
		!strings.Contains(result.Reason, "proof key") ||
		len(result.Connection.Entries) != 0 {
		t.Fatalf("a session without a proof key was projected: %+v", result)
	}
}
