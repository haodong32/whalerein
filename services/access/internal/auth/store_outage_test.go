package auth

import (
	"context"
	"crypto/ed25519"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

// A busy, full or corrupt local store is a retryable infrastructure failure,
// not a credential refusal. Every authentication surface must preserve that
// distinction so the WebSocket adapter answers 503 (retryable) instead of
// falling through its default 401 (terminal credential rejection).
func TestAuthStoreOutageMapsToRetryableUnavailable(t *testing.T) {
	ctx := context.Background()
	outage := func(err error) error { return fmt.Errorf("sqlite: %w", err) }

	t.Run("host credential lookup", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		fs.credentialErr = outage(store.ErrUnavailable)
		if err := service.AuthenticateHost(ctx, "h1", "host-token"); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("host credential outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("host provisioning write", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		fs.credentials["h1"] = store.EnrollmentCredential{
			HostID: "h1", RelayCredentialHash: HashToken("host-secret"),
		}
		fs.ensureErr = outage(store.ErrStorageFull)
		if err := service.AuthenticateHost(ctx, "h1", "host-secret"); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("host provisioning outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("standalone device lookup", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		fs.activeErr = outage(store.ErrStorageFull)
		if _, err := service.AuthenticateDeviceToken(ctx, "device-token"); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("device lookup outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("host request key lookup", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		_, privateKey, err := ed25519.GenerateKey(nil)
		if err != nil {
			t.Fatal(err)
		}
		fs.keyErr = outage(store.ErrCorrupt)
		err = service.AuthenticateHostRequest(ctx, HostProof{
			Purpose: HostAuthInvitation, HostID: "h1", SignedAtUnixMs: service.now().UnixMilli(),
			Signature: testfixture.Sign(privateKey, []byte("proof")),
		})
		if !errors.Is(err, ErrUnavailable) {
			t.Fatalf("host request key outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("relay key lookup", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		_, privateKey, err := ed25519.GenerateKey(nil)
		if err != nil {
			t.Fatal(err)
		}
		fs.keyErr = outage(store.ErrUnavailable)
		err = service.AuthenticateRelayRequest(ctx, RelayAuthObject, RelayFields{
			RelayVersion: 5, HostID: "h1", ObjectID: strings.Repeat("ab", 16),
			SignedAtUnixMs: service.now().UnixMilli(),
		}, testfixture.Sign(privateKey, []byte("relay")))
		if !errors.Is(err, ErrUnavailable) {
			t.Fatalf("relay key outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("host proof replay guard", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		publicKey, privateKey, err := ed25519.GenerateKey(nil)
		if err != nil {
			t.Fatal(err)
		}
		fs.hosts["h1"] = store.Host{HostID: "h1"}
		if err := service.RememberHostAuthorizationKey(ctx, "h1", testfixture.PublicKey(publicKey)); err != nil {
			t.Fatal(err)
		}
		now := service.now().UnixMilli()
		signature := testfixture.Sign(privateKey, hostAuthMessage(HostAuthInvitation, "h1", "", now))
		service.store = &replayErrorStore{
			fakeStore:  fs,
			consumeErr: outage(store.ErrStorageFull),
		}
		err = service.AuthenticateHostRequest(ctx, HostProof{
			Purpose: HostAuthInvitation, HostID: "h1", SignedAtUnixMs: now, Signature: signature,
		})
		if !errors.Is(err, ErrUnavailable) {
			t.Fatalf("host replay guard outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("relay replay guard", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		publicKey, privateKey, err := ed25519.GenerateKey(nil)
		if err != nil {
			t.Fatal(err)
		}
		fs.hosts["h1"] = store.Host{HostID: "h1"}
		if err := service.RememberHostAuthorizationKey(ctx, "h1", testfixture.PublicKey(publicKey)); err != nil {
			t.Fatal(err)
		}
		fields := RelayFields{
			RelayVersion: 5, HostID: "h1", ObjectID: strings.Repeat("ab", 16),
			SignedAtUnixMs: service.now().UnixMilli(),
		}
		message, err := RelaySignedText(RelayAuthObject, fields)
		if err != nil {
			t.Fatal(err)
		}
		service.store = &replayErrorStore{
			fakeStore:  fs,
			consumeErr: outage(store.ErrUnavailable),
		}
		err = service.AuthenticateRelayRequest(ctx, RelayAuthObject, fields, testfixture.Sign(privateKey, message))
		if !errors.Is(err, ErrUnavailable) {
			t.Fatalf("relay replay guard outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("host listing", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		fs.listErr = outage(store.ErrUnavailable)
		if _, _, err := service.ListHosts(ctx, Identity{DeviceID: "d1"}, 10, 0); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("host listing outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("session host listing", func(t *testing.T) {
		service, _, _, _ := newService(t)
		service.sessions = &admitFailureSessions{activeErr: outage(store.ErrCorrupt)}
		if _, _, err := service.ListHosts(ctx, Identity{DeviceID: "d1", SessionID: "s1"}, 10, 0); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("session host listing outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("device revocation", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		fs.revokeErr = outage(store.ErrUnavailable)
		if err := service.RevokeDevice(ctx, "d1"); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("device revocation outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("readiness key write", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		publicKey, _, err := ed25519.GenerateKey(nil)
		if err != nil {
			t.Fatal(err)
		}
		fs.keyErr = outage(store.ErrStorageFull)
		if err := service.RememberHostAuthorizationKey(ctx, "h1", testfixture.PublicKey(publicKey)); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("key write outage = %v, want ErrUnavailable", err)
		}
	})

	t.Run("signature release", func(t *testing.T) {
		service, fs, _, _ := newService(t)
		_, privateKey, err := ed25519.GenerateKey(nil)
		if err != nil {
			t.Fatal(err)
		}
		service.store = &replayErrorStore{
			fakeStore:  fs,
			releaseErr: outage(store.ErrCorrupt),
		}
		if err := service.ReleaseHostSignature(ctx, HostProof{Signature: testfixture.Sign(privateKey, []byte("release"))}); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("signature release outage = %v, want ErrUnavailable", err)
		}
	})
}

// replayErrorStore models a durable replay guard whose reads/writes fail with
// a typed storage outage.
type replayErrorStore struct {
	*fakeStore
	consumeErr error
	releaseErr error
}

func (s *replayErrorStore) ConsumeHostSignature(context.Context, []byte, string, string, string, int64, time.Time) (bool, error) {
	return false, s.consumeErr
}

func (s *replayErrorStore) ReleaseHostSignature(context.Context, []byte) error {
	return s.releaseErr
}
