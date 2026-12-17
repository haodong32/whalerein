package external

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// admissionErrStore fails the permit lookup or admission write with a chosen
// error while still answering Host scope reads.
type admissionErrStore struct {
	lookupErr error
	admitErr  error
	hosts     map[string]bool
}

func (s *admissionErrStore) AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error {
	return s.admitErr
}
func (s *admissionErrStore) RevokeDeviceSession(context.Context, string, int64) error { return nil }
func (s *admissionErrStore) DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error) {
	return store.DeviceSession{}, s.lookupErr
}
func (s *admissionErrStore) DeviceSessionPairingStatus(context.Context, store.DeviceSession, string, string) (string, error) {
	return "pending", nil
}
func (s *admissionErrStore) DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error) {
	return s.hosts, nil
}

type admissionCase struct {
	name string
	run  func(*Service, string) error
}

// admissionEndpointCases builds the three permit-bearing endpoints that share
// AdmitSessionPermit directly. Authorization payloads pass their initial shape
// validation so the admission result is what the caller observes.
func admissionEndpointCases(sessionID, deviceID, hostID string, now time.Time) []admissionCase {
	proof := &whalereinv1.SessionProof{
		SessionId: sessionID, HostId: hostID, DeviceId: deviceID, ChannelId: "channel-1",
		TranscriptHash: make([]byte, 32),
		IssuedAtUnixMs: now.Add(-time.Second).UnixMilli(), ExpiresAtUnixMs: now.Add(30 * time.Second).UnixMilli(),
		Signature: make([]byte, 64),
	}
	authority := &whalereinv1.ScopedAuthority{
		HostId: hostID, DeviceId: deviceID, SessionId: sessionID,
		SessionProofPublicKey: make([]byte, 32),
		IssuedAtUnixMs:        now.Add(-time.Second).UnixMilli(),
		ExpiresAtUnixMs:       now.Add(time.Minute).UnixMilli(),
	}
	return []admissionCase{
		{name: "RegisterSessionProof", run: func(s *Service, bearer string) error {
			return s.RegisterSessionProof(context.Background(), sessionID, bearer, proof)
		}},
		{name: "RelayAuthority", run: func(s *Service, bearer string) error {
			return s.RelayAuthority(context.Background(), bearer, authority)
		}},
		{name: "DeviceSessionPairingStatus", run: func(s *Service, bearer string) error {
			_, err := s.DeviceSessionPairingStatus(context.Background(), bearer, hostID, "claim-1")
			return err
		}},
	}
}

// pairingAdmissionFixture builds a PairDevice call whose signed pairing scope
// matches the signed session permit so the admission outcome is the only
// interesting result.
func pairingAdmissionFixture(t *testing.T, store DeviceSessionStore) (*Service, context.Context, *whalereinv1.ExternalAuthorization, *whalereinv1.PairingClaimRequest) {
	t.Helper()
	const sessionID, deviceID = "pair-session", "pair-device"
	h := newHarness(t)
	h.service.trust.SessionEnvironment, h.service.trust.SessionAuthorityRevision = "staging", "rev-1"
	configureDeviceSessions(h.service, store, &sessionEnforcerFixture{}, true)
	h.service.ConfigureRevocationFreshness(staticFreshness(true))
	req := h.request(t)
	deviceKey := make([]byte, identity.PublicKeySize)
	deviceKey[0] = 3
	token, _ := signedSessionPermit(t, h.signer, h.service.trust, signedSessionPermitClaims{
		SessionID: sessionID, DeviceID: deviceID, WorkspaceID: req.Authorization.WorkspaceId,
		RegionID: h.service.trust.Region, Revision: "1",
		ExpiresAt: issued.Add(4 * time.Minute), DeviceKey: deviceKey,
	})
	pairAuth := proto.Clone(req.Authorization).(*whalereinv1.ExternalAuthorization)
	pairAuth.Purpose, pairAuth.AuthorizationId, pairAuth.OperationId = PurposeDevicePairing, "pair-auth", "pair-op"
	pairAuth.EnrollmentRevision, pairAuth.Precondition, pairAuth.DeviceId = "1", sessionID, deviceID
	pairAuth.DevicePublicKeys = [][]byte{deviceKey}
	pairAuth = h.signer.authorize(t, pairAuth)
	claim := &whalereinv1.PairingClaimRequest{ClaimId: pairAuth.OperationId, DeviceId: deviceID}
	return h.service, WithDeviceSessionCredential(context.Background(), token), pairAuth, claim
}

// A transient local storage failure during permit admission is retryable
// infrastructure, not an authorization decision. Every external admission
// endpoint must report it as ErrEnforcementUnavailable (HTTP 503) rather than
// 403/500.
func TestAdmissionEndpointsClassifyStoreFailuresAsEnforcementUnavailable(t *testing.T) {
	now := time.Unix(1_800_000_000, 0).UTC()
	trust, signer := relayTestTrust(t, now)
	const sessionID, deviceID, hostID = "session-store", "device-store", "host-1"
	token, _ := signedSessionPermit(t, signer, trust, signedSessionPermitClaims{
		SessionID: sessionID, DeviceID: deviceID, Revision: "1",
		IssuedAt: now.Add(-time.Second), ExpiresAt: now.Add(time.Minute),
	})
	endpoints := admissionEndpointCases(sessionID, deviceID, hostID, now)

	for _, failure := range []struct {
		name   string
		lookup error
		admit  error
	}{
		{"lookup unavailable", store.ErrUnavailable, nil},
		{"admit unavailable", store.ErrNotFound, store.ErrUnavailable},
		{"lookup storage full", store.ErrStorageFull, nil},
		{"admit corrupt", store.ErrNotFound, store.ErrCorrupt},
	} {
		t.Run(failure.name, func(t *testing.T) {
			for _, endpoint := range endpoints {
				t.Run(endpoint.name, func(t *testing.T) {
					service := &Service{
						trust: trust, now: func() time.Time { return now },
						deviceSessions: &admissionErrStore{
							lookupErr: failure.lookup, admitErr: failure.admit,
							hosts: map[string]bool{hostID: true},
						},
						hostClientProbe: &relayProbe{},
					}
					if err := endpoint.run(service, token); !errors.Is(err, ErrEnforcementUnavailable) {
						t.Fatalf("%s error = %v, want ErrEnforcementUnavailable", endpoint.name, err)
					}
				})
			}
			t.Run("PairDevice", func(t *testing.T) {
				service, ctx, pairAuth, claim := pairingAdmissionFixture(t, &admissionErrStore{
					lookupErr: failure.lookup, admitErr: failure.admit,
					hosts: map[string]bool{"host-1": true},
				})
				if _, err := service.PairDevice(ctx, pairAuth, claim); !errors.Is(err, ErrEnforcementUnavailable) {
					t.Fatalf("PairDevice error = %v, want ErrEnforcementUnavailable", err)
				}
			})
		})
	}
}

// A permit signed by an untrusted key (or otherwise failing current trust)
// remains a terminal authorization mismatch for every endpoint.
func TestAdmissionEndpointsKeepForeignPermitAsAuthorizationMismatch(t *testing.T) {
	now := time.Unix(1_800_000_000, 0).UTC()
	trust, _ := relayTestTrust(t, now)
	const sessionID, deviceID, hostID = "session-store", "device-store", "host-1"
	foreignSigner := newIssuer(t, "foreign-key", now.Add(-time.Hour), now.Add(time.Hour))
	foreignToken, _ := signedSessionPermit(t, foreignSigner, trust, signedSessionPermitClaims{
		SessionID: sessionID, DeviceID: deviceID, Revision: "1",
		IssuedAt: now.Add(-time.Second), ExpiresAt: now.Add(time.Minute),
	})
	for _, endpoint := range admissionEndpointCases(sessionID, deviceID, hostID, now) {
		t.Run(endpoint.name, func(t *testing.T) {
			service := &Service{
				trust: trust, now: func() time.Time { return now },
				deviceSessions:  &admissionErrStore{lookupErr: store.ErrUnavailable, hosts: map[string]bool{hostID: true}},
				hostClientProbe: &relayProbe{},
			}
			if err := endpoint.run(service, foreignToken); !errors.Is(err, ErrAuthorizationMismatch) {
				t.Fatalf("%s error = %v, want ErrAuthorizationMismatch", endpoint.name, err)
			}
		})
	}
	t.Run("PairDevice", func(t *testing.T) {
		service, _, pairAuth, claim := pairingAdmissionFixture(t, &admissionErrStore{lookupErr: store.ErrNotFound})
		ctx := WithDeviceSessionCredential(context.Background(), foreignToken)
		if _, err := service.PairDevice(ctx, pairAuth, claim); !errors.Is(err, ErrAuthorizationMismatch) {
			t.Fatalf("PairDevice error = %v, want ErrAuthorizationMismatch", err)
		}
	})
}
