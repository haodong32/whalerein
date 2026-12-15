package auth

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestTokenEqualEmptyAndAdminConfiguration covers the empty-secret guard: a
// service without a configured admin token must never accept any bearer.
func TestTokenEqualEmptyAndAdminConfiguration(t *testing.T) {
	if tokenEqual("anything", "") {
		t.Fatal("an empty stored token compared equal")
	}
	service, _, _, _ := newService(t)
	service.cfg.AdminToken = ""
	if err := service.AuthenticateAdmin("anything"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("admin without a configured token error = %v", err)
	}
}

// TestConfigureSessionPermitsRequiresTheSessionStore proves the startup wiring
// installs the verifier and that a verified permit without a local session store
// fails closed instead of trusting the permit alone.
func TestConfigureSessionPermitsRequiresTheSessionStore(t *testing.T) {
	service, _, _, _ := newService(t)
	permit := store.DeviceSession{
		ID: "session-1", DeviceID: "device-1", CredentialHash: HashToken("permit"),
		Revision: 1, ExpiresAt: time.Now().Add(time.Minute),
	}
	service.ConfigureSessionPermits(&permitVerifierFixture{permit: permit}, freshnessFixture{fresh: true})
	if _, err := service.AuthenticateDeviceToken(context.Background(), "session token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("permit without a session store error = %v", err)
	}
}

type admitFailureSessions struct {
	lookupErr error
	admitErr  error
	permit    store.DeviceSession
	activeErr error
	hosts     map[string]bool
	pageErr   error
}

func (f *admitFailureSessions) AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error {
	return f.admitErr
}

func (f *admitFailureSessions) DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error) {
	return store.DeviceSession{}, f.lookupErr
}

func (f *admitFailureSessions) ActiveDeviceSession(context.Context, string, time.Time) (store.DeviceSession, error) {
	return f.permit, f.activeErr
}

func (f *admitFailureSessions) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return f.hosts, nil
}

func (f *admitFailureSessions) ListDeviceSessionHostsPage(context.Context, store.DeviceSession, int, int) ([]store.Host, error) {
	return nil, f.pageErr
}

// TestAdmitDeviceSessionFailuresAreClassified proves a fenced/ended session is
// terminal while a store failure stays retryable.
func TestAdmitDeviceSessionFailuresAreClassified(t *testing.T) {
	permit := store.DeviceSession{
		ID: "session-1", DeviceID: "device-1", CredentialHash: HashToken("permit"),
		Revision: 1, ExpiresAt: time.Now().Add(time.Minute),
	}
	for name, test := range map[string]struct {
		admitErr error
		want     error
	}{
		"ended":     {store.ErrDeviceSessionEnded, ErrUnauthorized},
		"fenced":    {store.ErrPairingFenced, ErrUnauthorized},
		"missing":   {store.ErrNotFound, ErrUnauthorized},
		"transient": {errors.New("db down"), ErrUnavailable},
	} {
		t.Run(name, func(t *testing.T) {
			service, _, _, _ := newService(t)
			service.ConfigureSessionPermits(&permitVerifierFixture{permit: permit}, freshnessFixture{fresh: true})
			service.sessions = &admitFailureSessions{lookupErr: store.ErrNotFound, admitErr: test.admitErr}
			_, err := service.AuthenticateDeviceToken(context.Background(), "session token")
			if !errors.Is(err, test.want) {
				t.Fatalf("admit failure error = %v, want %v", err, test.want)
			}
		})
	}
}

// TestAuthorityDenialAndHostScopeFailures covers the typed denial rendering and
// the Host-scope failures that must stay retryable.
func TestAuthorityDenialAndHostScopeFailures(t *testing.T) {
	if (&AuthorityDenial{}).Error() != "authority denied" {
		t.Fatal("empty denial rendering changed")
	}
	if (&AuthorityDenial{Reason: ReasonGrantRevoked}).Error() != "authority denied: "+ReasonGrantRevoked {
		t.Fatal("reasoned denial rendering changed")
	}
	service, fs, _, _ := newService(t)
	fs.enrollmentErr = errors.New("db down")
	denial := service.hostDenial(context.Background(), "host-1")
	var authority *AuthorityDenial
	if !errors.As(denial, &authority) || authority.StatusCode != 503 || authority.Reason != ReasonAuthorityUnavailable {
		t.Fatalf("enrollment read failure denial = %+v", denial)
	}

	service, _, _, _ = newService(t)
	service.sessions = &admitFailureSessions{permit: store.DeviceSession{
		ID: "session-1", DeviceID: "other-device", AuthorityRevision: "revision",
	}, activeErr: nil}
	if _, err := service.activeSession(context.Background(), Identity{DeviceID: "device-1", SessionID: "session-1"}); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("foreign active session error = %v", err)
	}
	service.cfg.SessionAuthorityRevision = "revision"
	service.sessions = &admitFailureSessions{permit: store.DeviceSession{
		ID: "session-1", DeviceID: "device-1", AuthorityRevision: "stale",
	}}
	if _, err := service.activeSession(context.Background(), Identity{DeviceID: "device-1", SessionID: "session-1"}); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("stale session revision error = %v", err)
	}
}
