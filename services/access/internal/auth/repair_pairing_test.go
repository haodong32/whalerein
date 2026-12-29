package auth

import (
	"context"
	"io"
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/enforce"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// testAdmissionStore adapts the auth store fake to admission.Store so this
// test can exercise the real admission service and enforcer together.
type testAdmissionStore struct{ *fakeStore }

func (s testAdmissionStore) ListAdmissionGrants(context.Context) ([]store.AdmissionGrant, error) {
	out := make([]store.AdmissionGrant, 0, len(s.grants))
	for key, active := range s.grants {
		parts := strings.Split(key, "|")
		if len(parts) != 2 {
			continue
		}
		out = append(out, store.AdmissionGrant{
			HostID: parts[0], DeviceID: parts[1], Active: active, GrantGeneration: 1,
		})
	}
	return out, nil
}

// emptyEnforceRegistry is a live transport with no connections.
type emptyEnforceRegistry struct{}

func (emptyEnforceRegistry) LiveRefs(func(ws.Principal) bool) []ws.Ref { return nil }
func (emptyEnforceRegistry) KickRefs(func(ws.Principal) bool, int, string) []ws.Ref {
	return nil
}
func (emptyEnforceRegistry) KickRef(ref ws.Ref) bool { return false }
func (emptyEnforceRegistry) DropHostScope(func(ws.Principal) bool, string) int {
	return 0
}
func (emptyEnforceRegistry) DropDeviceScope(func(ws.Principal) bool, string) int {
	return 0
}

// A completed device-wide revocation must not leave an unmatched in-memory
// device fence. The durable grant rows are revoked, and a later confirmed
// pairing for the same device ID (a repair) must be admitted; otherwise the
// pairing is durably committed but every retry reports the host unavailable
// until Access restarts.
func TestRepairPairingAfterDeviceWideRevocationIsAdmitted(t *testing.T) {
	fs := newFakeStore()
	fs.devices["d1"] = store.Device{DeviceID: "d1"}
	fs.hosts["h1"] = store.Host{HostID: "h1"}
	fs.grants[grantKey("h1", "d1")] = true
	wrapped := testAdmissionStore{fakeStore: fs}
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	admissionService, err := admission.New(admission.Dependencies{Store: wrapped, Logger: logger})
	if err != nil {
		t.Fatal(err)
	}
	enforcer := enforce.New(admissionService)
	enforcer.SetRegistry(emptyEnforceRegistry{})
	service, err := New(Dependencies{
		Store: wrapped, Admission: admissionService, Enforcer: enforcer,
		Presence: &fakePresence{online: map[string]bool{}}, Transport: &fakeTransport{},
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

	if err := service.RevokeDevice(context.Background(), "d1"); err != nil {
		t.Fatalf("revoke device: %v", err)
	}

	// A confirmed repair pairing commits a new active grant for the same
	// device ID after the device-wide revocation completed.
	fs.grants[grantKey("h1", "d1")] = true
	if err := enforcer.ApplyPairing(context.Background(), "h1", "d1"); err != nil {
		t.Fatalf("confirmed repair pairing was refused after a completed device revocation: %v", err)
	}
	if allowed, err := admissionService.Authorize(context.Background(), "h1", "d1"); err != nil || !allowed {
		t.Fatalf("re-paired device not authorized: allowed=%v err=%v", allowed, err)
	}
}
