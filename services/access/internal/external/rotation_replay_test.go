package external_test

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/revocations"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestRevocationOverlapReplayDoesNotRevokeANewGrantAfterRotationClear covers
// the interaction between the revocation client's overlap re-read and Client
// key rotation. The log keeps device_revoked followed by device_cleared in the
// overlap window. After the rotation the installation re-pairs and obtains a
// new live grant; the next sync re-reads the old pair, and replaying the old
// device_revoked entry must not revoke that new grant.
func TestRevocationOverlapReplayDoesNotRevokeANewGrantAfterRotationClear(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-rotation", "device"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-rotation", now)
	if err := data.CreatePairedDevice(ctx, host, device, "fingerprint-old", bytes.Repeat([]byte{8}, 32), now); err != nil {
		t.Fatalf("create old-key grant: %v", err)
	}

	enforcer := &lostAckEnforcer{data: data, sqlitePath: db.SQLitePath}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.DeviceGrants, deps.DeviceEnforcer = data, enforcer
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}

	entries := []map[string]any{
		{
			"seq": 1, "kind": "device_revoked", "targetId": device,
			"payload": map[string]any{"workspaceId": workspace, "hostId": host, "deviceId": device},
		},
		{
			"seq": 2, "kind": "device_cleared", "targetId": device, "minRevision": 2,
			"payload": map[string]any{"workspaceId": workspace, "hostId": host, "deviceId": device},
		},
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/revocations" {
			http.NotFound(w, r)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": entries, "next": 2})
	}))
	defer server.Close()
	client, err := revocations.New(ctx, revocations.Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now },
	}, data, nil, nil)
	if err != nil {
		t.Fatalf("revocation client: %v", err)
	}
	client.SetCommandApplier(service, nil)
	if err := client.Sync(ctx); err != nil {
		t.Fatalf("first sync: %v", err)
	}
	if revoked, err := grantRevoked(ctx, db.SQLitePath, host, device); err != nil || !revoked {
		t.Fatalf("old-key grant after first sync = revoked=%v err=%v, want revoked", revoked, err)
	}

	// Rotation completes and the new key re-pairs, installing a fresh live
	// grant. The old device_revoked/device_cleared entries remain inside the
	// overlap window and will be re-read by the next sync.
	if err := data.CreatePairedDevice(ctx, host, device, "fingerprint-new", bytes.Repeat([]byte{9}, 32), now.Add(time.Second)); err != nil {
		t.Fatalf("create new-key grant: %v", err)
	}
	if revoked, err := grantRevoked(ctx, db.SQLitePath, host, device); err != nil || revoked {
		t.Fatalf("new-key grant before second sync = revoked=%v err=%v, want active", revoked, err)
	}

	restarted, err := revocations.New(ctx, revocations.Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now },
	}, data, nil, nil)
	if err != nil {
		t.Fatalf("restarted revocation client: %v", err)
	}
	restarted.SetCommandApplier(service, nil)
	if err := restarted.Sync(ctx); err != nil {
		t.Fatalf("overlap sync: %v", err)
	}
	if revoked, err := grantRevoked(ctx, db.SQLitePath, host, device); err != nil || revoked {
		t.Fatalf("overlap replay revoked the new grant: revoked=%v err=%v", revoked, err)
	}
	rotated, err := data.DeviceByID(ctx, device)
	if err != nil {
		t.Fatalf("load rotated device: %v", err)
	}
	if rotated.PublicKeyFingerprint != "fingerprint-new" {
		t.Fatalf("overlap replay rewrote the rotated fingerprint to %q", rotated.PublicKeyFingerprint)
	}
}

// TestRevocationOverlapReplayDoesNotRemoveAReAddedHost covers the same overlap
// rule for host_removed: once an old removal is applied and the Host is
// re-added under a higher generation, re-reading the old entry must not run
// the removal again against the new enrollment (which would fail the page and
// stall the cursor).
func TestRevocationOverlapReplayDoesNotRemoveAReAddedHost(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-readd"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)

	deps := externalDependencies(external.Trust{}, data, "")
	deps.HostEnforcer = acceptEnforcer{}
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	entries := []map[string]any{
		{
			"seq": 1, "kind": "host_removed", "targetId": host,
			"payload": map[string]any{
				"operationId": "rm-op-1",
				"target": map[string]any{
					"workspace_id":            workspace,
					"host_id":                 host,
					"enrollment_operation_id": "enroll-original",
					"enrollment_revision":     "1",
				},
			},
		},
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/revocations" {
			http.NotFound(w, r)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": entries, "next": 1})
	}))
	defer server.Close()
	client, err := revocations.New(ctx, revocations.Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now },
	}, data, nil, nil)
	if err != nil {
		t.Fatalf("revocation client: %v", err)
	}
	client.SetCommandApplier(service, nil)
	if err := client.Sync(ctx); err != nil {
		t.Fatalf("first sync: %v", err)
	}
	removed, err := data.Enrollment(ctx, host)
	if err != nil || removed.DisabledAt == nil {
		t.Fatalf("original Host after removal = %+v err=%v, want disabled", removed, err)
	}

	// A fresh authorization with a higher revision re-adds the same Host.
	readd := store.ExternalOperation{
		OperationID: "enroll-readd", AuthorizationID: "auth-enroll-readd",
		Purpose: external.PurposeHostEnrollment, WorkspaceID: workspace, RegionID: "region",
		HostID: host, PayloadDigest: []byte{2}, EnrollmentRevision: "2",
		State: "operation_committed",
	}
	if _, _, _, err := data.EnrollHost(ctx, readd, store.ExternalEnrollment{
		HostID: host, WorkspaceID: workspace, EnrollmentRevision: "2",
		State:                "enrollment_pending",
		HostSigningPublicKey: bytes.Repeat([]byte{3}, 32),
		HostPqPublicKey:      bytes.Repeat([]byte{1}, 32),
	}); err != nil {
		t.Fatalf("re-add Host: %v", err)
	}
	if _, advanced, err := data.MarkEnrollmentReady(ctx, host, now.Add(time.Second)); err != nil || !advanced {
		t.Fatalf("mark re-added Host ready = advanced=%v err=%v", advanced, err)
	}

	restarted, err := revocations.New(ctx, revocations.Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now },
	}, data, nil, nil)
	if err != nil {
		t.Fatalf("restarted revocation client: %v", err)
	}
	restarted.SetCommandApplier(service, nil)
	if err := restarted.Sync(ctx); err != nil {
		t.Fatalf("overlap sync after re-add: %v", err)
	}
	current, err := data.Enrollment(ctx, host)
	if err != nil || current.DisabledAt != nil || current.EnrollmentRevision != "2" ||
		current.State != "enrollment_ready" {
		t.Fatalf("overlap replay changed the re-added Host: %+v err=%v", current, err)
	}
}
