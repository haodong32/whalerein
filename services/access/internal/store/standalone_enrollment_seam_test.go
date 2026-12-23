package store_test

import (
	"context"
	"crypto/sha256"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// TestStandaloneEnrollmentMethodsFailClosedWithoutADatabase proves every new
// Standalone enrollment/admin store method returns a typed error instead of
// panicking when the store has no database pool. The startup wiring probes the
// Host count before any listener opens, so a nil-safe store is required.
func TestStandaloneEnrollmentMethodsFailClosedWithoutADatabase(t *testing.T) {
	s := store.NewWithPool(nil)
	ctx := context.Background()
	now := time.Now().UTC()
	hash := sha256.Sum256([]byte("token"))
	key := make([]byte, identity.PublicKeySize)

	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "id", hash[:], 1, now, now); err == nil {
		t.Fatal("create token on a store without a database succeeded")
	}
	if _, err := s.RedeemStandaloneEnrollmentToken(ctx, hash[:], now); err == nil {
		t.Fatal("redeem on a store without a database succeeded")
	}
	if err := s.EnrollStandaloneHost(ctx, store.StandaloneHostEnrollment{
		HostID: "host-1", Fingerprint: identity.Fingerprint(key), DisplayName: "Mac",
		OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: hash[:], At: now,
	}); err == nil {
		t.Fatal("enroll host on a store without a database succeeded")
	}
	if _, err := s.ListStandaloneHosts(ctx); err == nil {
		t.Fatal("list hosts on a store without a database succeeded")
	}
	if _, err := s.StandaloneHostCount(ctx); err == nil {
		t.Fatal("host count on a store without a database succeeded")
	}
	if _, err := s.StandaloneHostCredential(ctx, "host-1"); err == nil {
		t.Fatal("host credential on a store without a database succeeded")
	}
	if _, err := s.ListStandaloneDevices(ctx, ""); err == nil {
		t.Fatal("list devices on a store without a database succeeded")
	}
	if _, err := s.DisableStandaloneHost(ctx, "host-1", now); err == nil {
		t.Fatal("disable host on a store without a database succeeded")
	}
	if err := s.EnableStandaloneHost(ctx, "host-1"); err == nil {
		t.Fatal("enable host on a store without a database succeeded")
	}
}
