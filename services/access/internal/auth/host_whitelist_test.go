package auth

import (
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// newWhitelistService builds a service in the Standalone whitelist mode used in
// production (RequireHostWhitelist = mode == standalone).
func newWhitelistService(t *testing.T) (*Service, *fakeStore) {
	t.Helper()
	service, fs, _, _, _, _ := newServiceWithFakes(t)
	service.cfg.RequireHostWhitelist = true
	return service, fs
}

func relayHash(credential string) []byte {
	sum := sha256.Sum256([]byte(credential))
	return sum[:]
}

// TestStandaloneHostWhitelistFailsClosed is the AC-15 unit proof: unknown Host,
// disabled Host and a mismatched credential are all indistinguishable 401s, and
// the gate never auto-creates a Host row.
func TestStandaloneHostWhitelistFailsClosed(t *testing.T) {
	ctx := context.Background()
	service, fs := newWhitelistService(t)

	if err := service.AuthenticateHost(ctx, "unknown-host", "credential"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unknown host = %v", err)
	}
	if fs.ensureCalls != 0 {
		t.Fatalf("unknown host was auto-created (%d calls)", fs.ensureCalls)
	}

	disabledAt := time.Now().Add(-time.Minute)
	fs.standalone["host-disabled"] = store.StandaloneHostCredential{
		HostID: "host-disabled", RelayCredentialHash: relayHash("credential"), DisabledAt: &disabledAt,
	}
	if err := service.AuthenticateHost(ctx, "host-disabled", "credential"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("disabled host = %v", err)
	}

	fs.standalone["host-active"] = store.StandaloneHostCredential{
		HostID: "host-active", RelayCredentialHash: relayHash("right-credential"),
	}
	if err := service.AuthenticateHost(ctx, "host-active", "wrong-credential"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("wrong credential = %v", err)
	}
	fs.standalone["host-nohash"] = store.StandaloneHostCredential{HostID: "host-nohash"}
	if err := service.AuthenticateHost(ctx, "host-nohash", "credential"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("host without a pinned credential = %v", err)
	}
	// A short stored hash can never match the 32-byte presented hash.
	fs.standalone["host-short"] = store.StandaloneHostCredential{
		HostID: "host-short", RelayCredentialHash: []byte{1, 2, 3},
	}
	if err := service.AuthenticateHost(ctx, "host-short", "credential"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("short stored hash = %v", err)
	}
	if fs.ensureCalls != 0 {
		t.Fatalf("whitelist path called EnsureHost (%d calls)", fs.ensureCalls)
	}

	if err := service.AuthenticateHost(ctx, "host-active", "right-credential"); err != nil {
		t.Fatalf("valid whitelisted host = %v", err)
	}
	if fs.ensureCalls != 0 {
		t.Fatalf("valid whitelist path called EnsureHost (%d calls)", fs.ensureCalls)
	}
}

// TestStandaloneHostWhitelistStoreFailureFailsClosed proves a store error never
// authenticates a Host and never falls through to the provisioning token.
func TestStandaloneHostWhitelistStoreFailureFailsClosed(t *testing.T) {
	service, fs := newWhitelistService(t)
	fs.standaloneErr = errors.New("database gone")
	if err := service.AuthenticateHost(context.Background(), "host-1", "host-token"); err == nil {
		t.Fatal("store failure admitted a Host")
	}
}

// TestProvisioningTokenIsNotAcceptedInWhitelistMode pins the removal of the
// legacy shared-token fallback: the deployment provisioning token is not a
// Standalone Host credential.
func TestProvisioningTokenIsNotAcceptedInWhitelistMode(t *testing.T) {
	service, fs := newWhitelistService(t)
	service.cfg.HostProvisioningToken = "host-token"
	fs.standalone["host-1"] = store.StandaloneHostCredential{
		HostID: "host-1", RelayCredentialHash: relayHash("per-host-credential"),
	}
	if err := service.AuthenticateHost(context.Background(), "host-1", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("provisioning token accepted in whitelist mode: %v", err)
	}
	if err := service.AuthenticateHost(context.Background(), "host-1", "per-host-credential"); err != nil {
		t.Fatalf("per-host credential rejected: %v", err)
	}
}

// TestExternalEnrollmentPathIsUnchanged proves the managed branch keeps its own
// semantics when the whitelist flag is off.
func TestExternalEnrollmentPathIsUnchanged(t *testing.T) {
	service, fs, _, _, _, _ := newServiceWithFakes(t)
	service.cfg.RequireHostEnrollment = true
	ctx := context.Background()
	// HostRelayCredential returns ErrNotFound from the fake; the external branch
	// must reject instead of accepting the provisioning token.
	fs.credentials = map[string]store.EnrollmentCredential{}
	if err := service.AuthenticateHost(ctx, "host-1", "host-token"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("external unknown enrollment = %v", err)
	}
	// The legacy standalone shared-token branch still exists for a deployment
	// that did not opt into per-Host enrollment (covered by existing tests, and
	// left byte-for-byte unchanged).
	service.cfg.RequireHostEnrollment = false
	service.cfg.RequireHostWhitelist = false
	if err := service.AuthenticateHost(ctx, "host-legacy", "host-token"); err != nil {
		t.Fatalf("legacy standalone token = %v", err)
	}
	if fs.ensureCalls == 0 {
		t.Fatal("legacy standalone branch no longer provisions the Host row")
	}
}
