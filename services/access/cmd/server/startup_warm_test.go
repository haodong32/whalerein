package main

import (
	"database/sql"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// seedSessionOnlyPair writes a ready external enrollment and a live Device
// Session with no grants row: a migrated/session-only pair that only the
// AdmissionGrantFor fallback authorizes.
func seedSessionOnlyPair(t *testing.T, db *storetest.DB, hostID, deviceID string) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(`
		INSERT INTO external_enrollments
			(host_id, workspace_id, enrollment_revision, host_signing_public_key,
			 host_pq_public_key, relay_credential_hash, operation_id, state, generation)
		VALUES (?1, 'workspace-session', '1', X'0102', X'0304', X'0506', ?2, 'enrollment_ready', 1)`,
		hostID, "op-"+hostID); err != nil {
		t.Fatalf("seed session-only enrollment %s: %v", hostID, err)
	}
	credentialHash := make([]byte, 32)
	for i := range credentialHash {
		credentialHash[i] = byte(0x60 + i)
	}
	if _, err := raw.Exec(`
		INSERT INTO device_sessions
			(session_id, workspace_id, region_id, device_id, key_fingerprint, authority_revision,
			 credential_hash, revision, expires_at, revoked)
		VALUES (?1, 'workspace-session', 'region', ?2, 'fingerprint', 'authority', ?3, 1, ?4, 0)`,
		"session-"+deviceID, deviceID, credentialHash, time.Now().UTC().Add(time.Hour).UnixMilli()); err != nil {
		t.Fatalf("seed session-only device session %s: %v", deviceID, err)
	}
}

// TestServerStartupWarmsAdmissionCache proves the production Access startup
// loads durable grants (including migrated/session-only fallback rows) into the
// admission cache before serving, instead of leaving the realtime Check path
// cold until the first reconnect or request.
func TestServerStartupWarmsAdmissionCache(t *testing.T) {
	_, db := storetest.NewSQLite(t)
	seedReadyEnrollment(t, db, "host-grant", "1", 1)
	seedPairingGrant(t, db, "host-grant", "dev-grant", 1)
	seedSessionOnlyPair(t, db, "host-session", "dev-session")

	cfg := standaloneServerConfig(t)
	cfg.DatabasePath = db.SQLitePath
	server := startAccessServer(t, cfg, defaultStartupStoreOps())

	warmLine := ""
	for _, line := range strings.Split(server.logs.String(), "\n") {
		if strings.Contains(line, "admission cache warmed") {
			warmLine = line
		}
	}
	if warmLine == "" {
		t.Fatalf("Access startup did not warm the admission cache; logs:\n%s", server.logs.String())
	}
	if !strings.Contains(warmLine, "grants=2") {
		t.Fatalf("admission warm log = %q, want grants=2 (explicit grant + session-only fallback)", warmLine)
	}
}
