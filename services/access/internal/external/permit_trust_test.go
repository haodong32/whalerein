package external

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// trustCacheStore is a minimal digest-keyed device_sessions cache. It follows
// the SQL visibility rules (expiry and revoked rows are invisible) and counts
// admission writes so a cache hit can be checked not to rewrite the row.
type trustCacheStore struct {
	session store.DeviceSession
	have    bool
	revoked bool
	admits  int
}

func (s *trustCacheStore) AdmitDeviceSession(_ context.Context, permission store.DeviceSession, now time.Time) error {
	if !permission.ExpiresAt.After(now) || permission.Revision <= 0 || len(permission.CredentialHash) != 32 {
		return store.ErrNotFound
	}
	if s.have {
		current := s.session
		if s.revoked ||
			current.WorkspaceID != permission.WorkspaceID || current.RegionID != permission.RegionID ||
			current.DeviceID != permission.DeviceID || current.KeyFingerprint != permission.KeyFingerprint {
			return store.ErrPairingFenced
		}
		if current.Revision > permission.Revision ||
			(current.Revision == permission.Revision &&
				(!current.ExpiresAt.Equal(permission.ExpiresAt) || current.AuthorityRevision != permission.AuthorityRevision)) {
			return store.ErrPairingFenced
		}
	}
	s.session, s.have = permission, true
	s.admits++
	return nil
}

func (s *trustCacheStore) RevokeDeviceSession(context.Context, string, int64) error {
	s.revoked = true
	return nil
}

func (s *trustCacheStore) DeviceSessionByCredential(_ context.Context, digest []byte, now time.Time) (store.DeviceSession, error) {
	if !s.have || s.revoked || !s.session.ExpiresAt.After(now) || !bytes.Equal(s.session.CredentialHash, digest) {
		return store.DeviceSession{}, store.ErrNotFound
	}
	return s.session, nil
}

func (s *trustCacheStore) DeviceSessionPairingStatus(context.Context, store.DeviceSession, string, string) (string, error) {
	return "terminal", nil
}

func (s *trustCacheStore) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return map[string]bool{"host-1": true}, nil
}

// A cached admission may reuse the stored row but must not skip verification
// against the trust currently configured on this node: removing a pinned key,
// changing the environment or region, or advancing/emptying the serving
// authority revision must invalidate the presented permit immediately.
func TestAdmitSessionPermitCacheHitRevalidatesCurrentTrust(t *testing.T) {
	signer := newIssuer(t, "trust-key", issued.Add(-time.Hour), issued.Add(time.Hour))
	trust := trustFor(signer)
	trust.SessionEnvironment, trust.SessionAuthorityRevision = "staging", "rev-1"
	deviceKey := make([]byte, identity.PublicKeySize)
	deviceKey[0] = 5
	token, row := signedSessionPermit(t, signer, trust, signedSessionPermitClaims{
		SessionID: "trust-session", DeviceID: "trust-device", Revision: "1",
		ExpiresAt: issued.Add(4 * time.Minute), DeviceKey: deviceKey,
	})
	cache := &trustCacheStore{}
	service := &Service{trust: trust, now: func() time.Time { return issued }, deviceSessions: cache}
	if _, err := service.AdmitSessionPermit(context.Background(), token); err != nil {
		t.Fatalf("baseline admission: %v", err)
	}
	// A normal cache hit still reuses the stored row without another write.
	got, err := service.AdmitSessionPermit(context.Background(), token)
	if err != nil || got.ID != row.ID || got.DeviceID != row.DeviceID || cache.admits != 1 {
		t.Fatalf("normal cache hit = %+v, err=%v, admits=%d", got, err, cache.admits)
	}

	for _, tc := range []struct {
		name   string
		mutate func(*Trust)
	}{
		{"pinned signing key removed", func(tr *Trust) { tr.Keys = nil }},
		{"environment changed", func(tr *Trust) { tr.SessionEnvironment = "production" }},
		{"region changed", func(tr *Trust) { tr.Region = "other-region" }},
		{"authority revision changed", func(tr *Trust) { tr.SessionAuthorityRevision = "rev-2" }},
		{"authority revision empty", func(tr *Trust) { tr.SessionAuthorityRevision = "" }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			reconfigured := trust
			reconfigured.Keys = append([]VerificationKey(nil), trust.Keys...)
			tc.mutate(&reconfigured)
			reconfiguredService := &Service{
				trust: reconfigured, now: func() time.Time { return issued }, deviceSessions: cache,
			}
			if perm, err := reconfiguredService.AdmitSessionPermit(context.Background(), token); !errors.Is(err, ErrAuthorizationMismatch) {
				t.Fatalf("stale cached permit admitted after %s: perm=%+v err=%v", tc.name, perm, err)
			}
			// A cold cache under the same changed trust also refuses it; the
			// cached path must not be weaker than cold admission.
			cold := &Service{
				trust: reconfigured, now: func() time.Time { return issued }, deviceSessions: &trustCacheStore{},
			}
			if _, err := cold.AdmitSessionPermit(context.Background(), token); !errors.Is(err, ErrAuthorizationMismatch) {
				t.Fatalf("cold admission after %s = %v, want mismatch", tc.name, err)
			}
		})
	}
}

// A cache row whose claims do not match the permit that was just verified is
// inconsistent state: fail closed instead of returning the cached scope.
func TestAdmitSessionPermitRejectsCachedRowThatDiffersFromVerifiedPermit(t *testing.T) {
	signer := newIssuer(t, "trust-key", issued.Add(-time.Hour), issued.Add(time.Hour))
	trust := trustFor(signer)
	trust.SessionEnvironment, trust.SessionAuthorityRevision = "staging", "rev-1"
	deviceKey := make([]byte, identity.PublicKeySize)
	deviceKey[0] = 5
	token, row := signedSessionPermit(t, signer, trust, signedSessionPermitClaims{
		SessionID: "trust-session", DeviceID: "trust-device", Revision: "1",
		ExpiresAt: issued.Add(4 * time.Minute), DeviceKey: deviceKey,
	})
	for _, tc := range []struct {
		name   string
		mutate func(*store.DeviceSession)
	}{
		{"session id", func(s *store.DeviceSession) { s.ID = "other-session" }},
		{"device id", func(s *store.DeviceSession) { s.DeviceID = "other-device" }},
		{"workspace", func(s *store.DeviceSession) { s.WorkspaceID = "other-workspace" }},
		{"region", func(s *store.DeviceSession) { s.RegionID = "other-region" }},
		{"device key fingerprint", func(s *store.DeviceSession) { s.KeyFingerprint = "other-key" }},
		{"authority revision", func(s *store.DeviceSession) { s.AuthorityRevision = "stale-rev" }},
		{"proof key", func(s *store.DeviceSession) { s.ProofPublicKey = append([]byte{9}, make([]byte, 31)...) }},
		{"permission revision", func(s *store.DeviceSession) { s.Revision = row.Revision + 1 }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cached := row
			cached.ProofPublicKey = append([]byte(nil), row.ProofPublicKey...)
			cached.CredentialHash = append([]byte(nil), row.CredentialHash...)
			tc.mutate(&cached)
			cache := &trustCacheStore{session: cached, have: true}
			service := &Service{trust: trust, now: func() time.Time { return issued }, deviceSessions: cache}
			if _, err := service.AdmitSessionPermit(context.Background(), token); !errors.Is(err, ErrAuthorizationMismatch) {
				t.Fatalf("inconsistent cached row accepted: %v", err)
			}
		})
	}
}
