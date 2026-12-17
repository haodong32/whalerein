package store

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"path/filepath"
	"testing"
	"time"

	_ "modernc.org/sqlite"
)

func payloadAuthModeLimits() PayloadLimits {
	return PayloadLimits{
		MaxObjectBytes: 1024, MaxHostBytes: 1024, MaxNodeBytes: 1024,
		MaxObjects: 64, MaxActiveUploads: 64,
	}
}

func payloadAuthModeReservation(objectID, host, device string, grant, revocation, deviceRevocation, enrollment *int64, now time.Time) PayloadReservation {
	length := int64(10)
	return PayloadReservation{
		ObjectID: objectID, NodeID: "node-1", OwnerID: "node-1", HostID: host, DeviceID: device,
		Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1", MessageID: "message-" + objectID,
		Length: length, ReservedBytes: length, Digest: bytes.Repeat([]byte{7}, 32),
		ExpiresAt:                  now.Add(time.Hour),
		GrantGeneration:            grant,
		RevocationGeneration:       revocation,
		DeviceRevocationGeneration: deviceRevocation,
		EnrollmentGeneration:       enrollment,
		AttachmentScope:            "conversation-1",
	}
}

// TestReservePayloadWritesExplicitAuthMode proves every reservation insert
// records the authority shape explicitly: the session-only fallback shape is
// persisted as auth_mode = 'session', every other admission as 'grant', and an
// omitted enrollment generation becomes the explicit legacy marker instead of a
// NULL sentinel.
func TestReservePayloadWritesExplicitAuthMode(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now, _ := seedSessionOnlyWorkspace(t, db, "workspace-1", "session-host", "session-device")
	// A local grant row for the grant/paired devices: the paired case has the
	// session grant tuple but must stay a grant admission because the fallback
	// is only for reservations with no local grant row.
	seedWorkspaceGrant(t, db, "grant-host", "grant-device", "workspace-1", false)
	seedWorkspaceGrant(t, db, "paired-host", "paired-device", "workspace-1", false)

	enrollmentOne := int64(1)
	enrollmentTwo := int64(2)
	one, zero := int64(1), int64(0)
	grantTwo := int64(2)

	for _, tc := range []struct {
		name                      string
		objectID, host, device    string
		grant, revocation, devRev *int64
		enrollment                *int64
		wantMode                  string
		wantLegacy                bool
	}{
		{
			name: "session legacy generation", objectID: "session-legacy",
			host: "session-host", device: "session-device",
			grant: &one, revocation: &zero, devRev: &zero,
			wantMode: "session", wantLegacy: true,
		},
		{
			name: "session recorded generation", objectID: "session-current",
			host: "session-host", device: "session-device",
			grant: &one, revocation: &zero, devRev: &zero, enrollment: &enrollmentOne,
			wantMode: "session",
		},
		{
			name: "session superseded enrollment still admitted as session", objectID: "session-superseded",
			host: "session-host", device: "session-device",
			grant: &one, revocation: &zero, devRev: &zero, enrollment: &enrollmentTwo,
			wantMode: "session",
		},
		{
			name: "grant admission", objectID: "grant-admission",
			host: "grant-host", device: "grant-device",
			grant: &grantTwo, revocation: &zero, devRev: &zero, enrollment: &enrollmentOne,
			wantMode: "grant",
		},
		{
			name: "session tuple with local grant row", objectID: "session-tuple-paired",
			host: "paired-host", device: "paired-device",
			grant: &one, revocation: &zero, devRev: &zero, enrollment: &enrollmentOne,
			wantMode: "grant",
		},
		{
			name: "no grant stamp", objectID: "no-stamp",
			host: "session-host", device: "session-device",
			grant: nil, revocation: nil, devRev: nil,
			wantMode: "grant", wantLegacy: true,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			reservation := payloadAuthModeReservation(tc.objectID, tc.host, tc.device,
				tc.grant, tc.revocation, tc.devRev, tc.enrollment, now)
			admission, err := db.ReservePayload(ctx, reservation, payloadAuthModeLimits())
			if err != nil || admission.Reason != "" {
				t.Fatalf("reserve = %+v, err=%v", admission, err)
			}
			if admission.Object.AuthMode != tc.wantMode {
				t.Fatalf("admission auth_mode = %q, want %q", admission.Object.AuthMode, tc.wantMode)
			}
			if admission.Object.EnrollmentGenerationLegacy != tc.wantLegacy {
				t.Fatalf("admission legacy marker = %v, want %v",
					admission.Object.EnrollmentGenerationLegacy, tc.wantLegacy)
			}
			loaded, err := db.GetPayload(ctx, tc.objectID)
			if err != nil {
				t.Fatal(err)
			}
			if loaded.AuthMode != tc.wantMode || loaded.EnrollmentGenerationLegacy != tc.wantLegacy {
				t.Fatalf("stored auth_mode/legacy = %q/%v, want %q/%v",
					loaded.AuthMode, loaded.EnrollmentGenerationLegacy, tc.wantMode, tc.wantLegacy)
			}
			if tc.enrollment == nil && loaded.EnrollmentGeneration != nil {
				t.Fatalf("stored enrollment generation = %v, want nil", *loaded.EnrollmentGeneration)
			}
			if tc.enrollment != nil && (loaded.EnrollmentGeneration == nil ||
				*loaded.EnrollmentGeneration != *tc.enrollment) {
				t.Fatalf("stored enrollment generation = %v, want %v",
					loaded.EnrollmentGeneration, *tc.enrollment)
			}
		})
	}
}

// legacyPayloadStalePredicateSQL is the pre-004 stale-sweep predicate kept
// verbatim from the dirty worktree state that migration 004 replaced, i.e. the
// F41/F53 fix from task-28/task-44 rather than the older committed HEAD
// predicate. The state it captures has two rules that matter for equivalence:
// the session fallback matched the hardcoded (1,0,0) grant tuple, and an omitted
// enrollment generation was inferred from NULL while matching only the
// standalone generation (0) or the initial managed enrollment (1) in BOTH the
// session and the grant-authority branch (task-44 item 2 deliberately narrowed
// the HEAD "NULL matches any generation" rule so a superseded enrollment fences
// a legacy reservation). The migration test evaluates this against the migrated
// database to prove the explicit columns classify every row exactly as before.
const legacyPayloadStalePredicateSQL = `o.grant_generation IS NULL
	OR (NOT EXISTS (
		SELECT 1 FROM grant_authority g JOIN devices d ON d.device_id = g.device_id
		WHERE g.host_id = o.host_id AND g.device_id = o.device_id AND g.active
		  AND g.grant_generation = o.grant_generation
		  AND g.revocation_generation = o.revocation_generation
		  AND d.revocation_generation = o.device_revocation_generation
		  AND (g.enrollment_generation = o.enrollment_generation
		       OR (o.enrollment_generation IS NULL AND g.enrollment_generation IN (0, 1))))
		AND NOT (
			o.grant_generation = 1
			AND o.revocation_generation = 0
			AND o.device_revocation_generation = 0
			AND NOT EXISTS (SELECT 1 FROM grants sg
				WHERE sg.host_id = o.host_id AND sg.device_id = o.device_id)
			AND EXISTS (
				SELECT 1 FROM external_enrollments e
				JOIN device_sessions s ON s.workspace_id = e.workspace_id
				WHERE e.host_id = o.host_id AND e.state = 'enrollment_ready'
				  AND e.disabled_at IS NULL
				  AND s.device_id = o.device_id
				  AND (o.app_session_id = '' OR s.session_id = o.app_session_id)
				  AND NOT s.revoked AND s.expires_at > (unixepoch()*1000)
				  AND (e.generation = o.enrollment_generation
				       OR (o.enrollment_generation IS NULL AND e.generation IN (0, 1)))
				  AND NOT EXISTS (SELECT 1 FROM external_device_revocations rv
				      WHERE rv.host_id = e.host_id AND rv.device_id = o.device_id
				        AND (rv.generation = 0 OR rv.generation = e.generation)))))`

// seedPre004PayloadDB builds a node database at the pre-004 schema revision and
// seeds one payload reservation per authority shape plus the enrollment, Device
// session, grant and tombstone rows the sweep predicates read.
func seedPre004PayloadDB(t *testing.T, ctx context.Context, path string, now time.Time) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := raw.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	for _, name := range []string{
		"001_schema.sql",
		"002_grant_authority_foreign_tombstone.sql",
		"003_requests_enrollment_generation.sql",
	} {
		rawSQL, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + name)
		if err != nil {
			t.Fatalf("read pre-004 migration %s: %v", name, err)
		}
		if _, err := raw.ExecContext(ctx, string(rawSQL)); err != nil {
			t.Fatalf("apply pre-004 migration %s: %v", name, err)
		}
	}
	if _, err := raw.ExecContext(ctx, `CREATE TABLE schema_migrations (
		name TEXT PRIMARY KEY, checksum BLOB NOT NULL, applied_at INTEGER NOT NULL DEFAULT (unixepoch()*1000))`); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{
		"001_schema.sql",
		"002_grant_authority_foreign_tombstone.sql",
		"003_requests_enrollment_generation.sql",
	} {
		rawSQL, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + name)
		if err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256(rawSQL)
		if _, err := raw.ExecContext(ctx,
			`INSERT INTO schema_migrations(name, checksum) VALUES (?1, ?2)`, name, sum[:]); err != nil {
			t.Fatal(err)
		}
	}

	exec := func(query string, args ...any) {
		t.Helper()
		if _, err := raw.ExecContext(ctx, query, args...); err != nil {
			t.Fatalf("seed %q: %v", query, err)
		}
	}
	expiresAt := now.Add(time.Hour).UnixMilli()
	for _, enrollment := range []struct {
		host, generation string
	}{{"h-grant", "1"}, {"h-grant2", "2"}, {"h-sess", "1"}, {"h-sup", "2"}, {"h-paired", "1"}, {"h-zero", "0"}} {
		exec(`INSERT INTO external_enrollments
			(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
			 host_pq_public_key, relay_credential_hash, operation_id, state)
			VALUES (?1, 'ws', '1', ?2, X'', X'', X'', ?3, 'enrollment_ready')`,
			enrollment.host, enrollment.generation, "op-"+enrollment.host)
	}
	for i, device := range []string{"d-grant", "d-grant2", "d-paired", "d-sess", "d-sup", "d-revoked", "d-tomb", "d-zero"} {
		exec(`INSERT INTO devices (device_id, revocation_generation) VALUES (?1, 0)`, device)
		exec(`INSERT INTO device_sessions
			(session_id, workspace_id, region_id, device_id, key_fingerprint, authority_revision,
			 credential_hash, revision, expires_at, revoked)
			VALUES (?1, 'ws', 'region', ?2, 'fp', 'auth', ?3, 1, ?4, ?5)`,
			"session-"+device, device, bytes.Repeat([]byte{byte(i + 1)}, 32), expiresAt, 0)
	}
	// The revoked-session and tombstoned shapes need their own authority state.
	exec(`UPDATE device_sessions SET revoked = 1 WHERE device_id = 'd-revoked'`)
	exec(`INSERT INTO external_device_revocations (host_id, device_id, revoked_at, generation)
		VALUES ('h-sess', 'd-tomb', ?1, 0)`, now.UnixMilli())
	exec(`INSERT INTO grants (host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES ('h-grant', 'd-grant', 2, 0, 1)`)
	exec(`INSERT INTO grants (host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES ('h-grant2', 'd-grant2', 2, 0, 2)`)
	exec(`INSERT INTO grants (host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES ('h-paired', 'd-paired', 5, 0, 1)`)

	insertPayload := func(id, host, device string, grant, revocation, deviceRevocation, enrollment any) {
		t.Helper()
		exec(`INSERT INTO temporary_ciphertext_objects
			(object_id, node_id, owner_id, host_id, device_id, purpose, state,
			 reserved_bytes, length_bytes, digest, expires_at, created_at, updated_at,
			 grant_generation, revocation_generation, device_revocation_generation, enrollment_generation)
			VALUES (?1, 'node-1', 'node-1', ?2, ?3, 'PAYLOAD_PURPOSE_ATTACHMENT_PART', 'reserved',
			 10, 10, X'00', ?4, ?5, ?5, ?6, ?7, ?8, ?9)`,
			id, host, device, expiresAt, now.UnixMilli(), grant, revocation, deviceRevocation, enrollment)
	}
	insertPayload("obj-grant-active", "h-grant", "d-grant", 2, 0, 0, 1)
	insertPayload("obj-grant-legacy-enrollment", "h-grant", "d-grant", 2, 0, 0, nil)
	insertPayload("obj-grant-legacy-current-authority", "h-grant2", "d-grant2", 2, 0, 0, nil)
	insertPayload("obj-grant-current-authority", "h-grant2", "d-grant2", 2, 0, 0, 2)
	insertPayload("obj-session", "h-sess", "d-sess", 1, 0, 0, 1)
	insertPayload("obj-session-legacy", "h-sess", "d-sess", 1, 0, 0, nil)
	insertPayload("obj-session-enrollment-2", "h-sup", "d-sup", 1, 0, 0, 2)
	insertPayload("obj-session-old-enrollment", "h-sup", "d-sup", 1, 0, 0, 1)
	insertPayload("obj-session-legacy-superseded", "h-sup", "d-sup", 1, 0, 0, nil)
	insertPayload("obj-session-legacy-zero", "h-zero", "d-zero", 1, 0, 0, nil)
	insertPayload("obj-fallback-blocked-by-grant", "h-paired", "d-paired", 1, 0, 0, 1)
	insertPayload("obj-no-grant-stamp", "h-sess", "d-sess", nil, nil, nil, 1)
	insertPayload("obj-revoked-session", "h-sess", "d-revoked", 1, 0, 0, 1)
	insertPayload("obj-tombstoned", "h-sess", "d-tomb", 1, 0, 0, 1)
}

func stalePayloadIDSet(t *testing.T, objects []PayloadObject) map[string]bool {
	t.Helper()
	ids := make(map[string]bool, len(objects))
	for _, object := range objects {
		ids[object.ObjectID] = true
	}
	return ids
}

// TestMigration004BackfillsExplicitPayloadAuthority applies migration 004 to a
// node database created before it existed and proves two things: the backfill
// stores the explicit auth_mode/legacy marker for every historical shape, and
// the rewritten stale sweep classifies exactly the same rows as the pre-004
// predicate it replaced.
func TestMigration004BackfillsExplicitPayloadAuthority(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	path := filepath.Join(t.TempDir(), "pre-004.db")
	seedPre004PayloadDB(t, ctx, path, now)

	data, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatalf("apply migration 004: %v", err)
	}

	migration004, err := sqliteMigrationFS.ReadFile("migrations_sqlite/004_payload_auth_mode.sql")
	if err != nil {
		t.Fatal(err)
	}
	var applied []byte
	if err := data.db.QueryRow(ctx,
		`SELECT checksum FROM schema_migrations WHERE name = '004_payload_auth_mode.sql'`).Scan(&applied); err != nil {
		t.Fatalf("004 ledger row: %v", err)
	}
	wantChecksum := sha256.Sum256(migration004)
	if !bytes.Equal(applied, wantChecksum[:]) {
		t.Fatal("004 ledger checksum does not match the embedded migration")
	}

	for objectID, want := range map[string]struct {
		mode   string
		legacy int64
	}{
		"obj-grant-active":                   {"grant", 0},
		"obj-grant-legacy-enrollment":        {"grant", 1},
		"obj-grant-legacy-current-authority": {"grant", 1},
		"obj-grant-current-authority":        {"grant", 0},
		"obj-session":                        {"session", 0},
		"obj-session-legacy":                 {"session", 1},
		"obj-session-enrollment-2":           {"session", 0},
		"obj-session-old-enrollment":         {"session", 0},
		"obj-session-legacy-superseded":      {"session", 1},
		"obj-session-legacy-zero":            {"session", 1},
		"obj-fallback-blocked-by-grant":      {"grant", 0},
		"obj-no-grant-stamp":                 {"grant", 0},
		"obj-revoked-session":                {"session", 0},
		"obj-tombstoned":                     {"session", 0},
	} {
		var mode string
		var legacy int64
		if err := data.db.QueryRow(ctx,
			`SELECT auth_mode, enrollment_generation_legacy
			 FROM temporary_ciphertext_objects WHERE object_id = ?1`, objectID).Scan(&mode, &legacy); err != nil {
			t.Fatalf("read backfilled row %s: %v", objectID, err)
		}
		if mode != want.mode || legacy != want.legacy {
			t.Fatalf("backfilled %s = %q/%d, want %q/%d", objectID, mode, legacy, want.mode, want.legacy)
		}
	}

	wantStale := map[string]bool{
		"obj-session-old-enrollment":         true,
		"obj-session-legacy-superseded":      true,
		"obj-fallback-blocked-by-grant":      true,
		"obj-no-grant-stamp":                 true,
		"obj-revoked-session":                true,
		"obj-tombstoned":                     true,
		"obj-grant-legacy-current-authority": true,
	}
	rows, err := data.db.Query(ctx, `
		SELECT o.object_id FROM temporary_ciphertext_objects o
		WHERE o.state IN ('reserved', 'ready') AND (`+legacyPayloadStalePredicateSQL+`)`)
	if err != nil {
		t.Fatal(err)
	}
	legacyStale := map[string]bool{}
	for rows.Next() {
		var objectID string
		if err := rows.Scan(&objectID); err != nil {
			rows.Close()
			t.Fatal(err)
		}
		legacyStale[objectID] = true
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	if len(legacyStale) != len(wantStale) {
		t.Fatalf("pre-004 predicate stale set = %v, want %v", legacyStale, wantStale)
	}
	for objectID := range wantStale {
		if !legacyStale[objectID] {
			t.Fatalf("pre-004 predicate did not classify %s stale; got %v", objectID, legacyStale)
		}
	}

	objects, err := data.StalePayloadScopes(ctx, 64)
	if err != nil {
		t.Fatal(err)
	}
	explicitStale := stalePayloadIDSet(t, objects)
	if len(explicitStale) != len(legacyStale) {
		t.Fatalf("explicit stale sweep = %v, pre-004 predicate = %v", explicitStale, legacyStale)
	}
	for objectID := range legacyStale {
		if !explicitStale[objectID] {
			t.Fatalf("explicit stale sweep diverged: %s not stale, got %v", objectID, explicitStale)
		}
	}

	// The migration is ledger-recorded, so a second pass is a verified no-op.
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatalf("second migration pass: %v", err)
	}
}

// seedGrantAuthorityRow inserts one ready Host enrollment at
// currentEnrollment, its Device row and a local grant recorded for
// grantEnrollment. The stale sweep's grant branch matches a reservation only
// when grant_authority is active and the recorded enrollment generation agrees.
func seedGrantAuthorityRow(t *testing.T, db *Store, host, device string, currentEnrollment, grantEnrollment, grantGeneration int64, revokedAt any) {
	t.Helper()
	ctx := context.Background()
	if _, err := db.db.Exec(ctx, `INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
		 host_pq_public_key, relay_credential_hash, operation_id, state)
		VALUES (?1, 'workspace-1', '1', ?2, X'', X'', X'', ?3, 'enrollment_ready')`,
		host, currentEnrollment, "op-"+host); err != nil {
		t.Fatal(err)
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO devices (device_id, revocation_generation) VALUES (?1, 0)`, device); err != nil {
		t.Fatal(err)
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation, revoked_at)
		VALUES (?1, ?2, ?3, 0, ?4, ?5)`,
		host, device, grantGeneration, grantEnrollment, revokedAt); err != nil {
		t.Fatal(err)
	}
}

func stalePayloadIDsFromStore(t *testing.T, db *Store, ctx context.Context) map[string]bool {
	t.Helper()
	objects, err := db.StalePayloadScopes(ctx, 64)
	if err != nil {
		t.Fatal(err)
	}
	return stalePayloadIDSet(t, objects)
}

// TestStalePayloadScopesKeepsLegacyEnrollmentGrantRule pins the pre-004 F53
// grant-authority rule that migration 004 only encodes explicitly, it does not
// change: an omitted enrollment generation matches only the standalone
// generation (0) or the initial managed enrollment (1). A legacy reservation
// therefore becomes stale once its Host is at managed generation 2 even though
// the current grant is active. The older committed HEAD predicate's
// "NULL matches any generation" rule did not, and restoring it would reopen F53
// (a superseded enrollment extending legacy authority).
func TestStalePayloadScopesKeepsLegacyEnrollmentGrantRule(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)

	// Current managed enrollment 2 with a matching active grant.
	seedGrantAuthorityRow(t, db, "h-current", "d-current", 2, 2, 2, nil)
	// Initial managed enrollment 1 with a matching active grant.
	seedGrantAuthorityRow(t, db, "h-initial", "d-initial", 1, 1, 2, nil)
	// The grant was recorded for the superseded generation 1 while the Host is
	// now enrolled at generation 2, so grant_authority is inactive.
	seedGrantAuthorityRow(t, db, "h-old", "d-old", 2, 1, 2, nil)
	// Dead grant at the current generation.
	seedGrantAuthorityRow(t, db, "h-revoked", "d-revoked", 2, 2, 2, now.UnixMilli())

	two, zero := int64(2), int64(0)
	enrollmentTwo := int64(2)
	for _, tc := range []struct {
		objectID, host, device string
		enrollment             *int64
	}{
		{"legacy-current-authority", "h-current", "d-current", nil},
		{"recorded-current-authority", "h-current", "d-current", &enrollmentTwo},
		{"legacy-initial-authority", "h-initial", "d-initial", nil},
		{"legacy-superseded-authority", "h-old", "d-old", nil},
		{"recorded-superseded-authority", "h-old", "d-old", &enrollmentTwo},
		{"recorded-revoked-authority", "h-revoked", "d-revoked", &enrollmentTwo},
	} {
		admission, err := db.ReservePayload(ctx,
			payloadAuthModeReservation(tc.objectID, tc.host, tc.device, &two, &zero, &zero, tc.enrollment, now),
			payloadAuthModeLimits())
		if err != nil || admission.Reason != "" {
			t.Fatalf("reserve %s = %+v, err=%v", tc.objectID, admission, err)
		}
	}

	stale := stalePayloadIDsFromStore(t, db, ctx)
	for _, objectID := range []string{
		"legacy-current-authority",
		"legacy-superseded-authority",
		"recorded-superseded-authority",
		"recorded-revoked-authority",
	} {
		if !stale[objectID] {
			t.Fatalf("%s was not classified stale; stale set = %v", objectID, stale)
		}
	}
	for _, objectID := range []string{"recorded-current-authority", "legacy-initial-authority"} {
		if stale[objectID] {
			t.Fatalf("%s was classified stale; stale set = %v", objectID, stale)
		}
	}
}

// TestStalePayloadScopesKeepsSessionAuthorizedAttachmentAndEventRows pins the
// F41 fix that migration 004 preserves: session-only attachment/event
// reservations deliberately store an empty app_session_id. The older committed
// HEAD sweep required `app_session_id <> ”` and therefore classified live
// session-authorized attachment/event objects as stale; the worktree fix (and
// the shared explicit fallback) protects them while their Device session lives
// and fences them once it is revoked.
func TestStalePayloadScopesKeepsSessionAuthorizedAttachmentAndEventRows(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now, session := seedSessionOnlyWorkspace(t, db, "workspace-1", "session-host", "session-device")
	one, zero := int64(1), int64(0)
	enrollmentOne := int64(1)
	reserve := func(objectID, purpose string, enrollment *int64) {
		t.Helper()
		length := int64(10)
		admission, err := db.ReservePayload(ctx, PayloadReservation{
			ObjectID: objectID, NodeID: "node-1", OwnerID: "node-1",
			HostID: "session-host", DeviceID: "session-device",
			Purpose: purpose, PartID: "part-1", MessageID: "message-" + objectID,
			Length: length, ReservedBytes: length, Digest: bytes.Repeat([]byte{7}, 32),
			ExpiresAt:                  now.Add(time.Hour),
			GrantGeneration:            &one,
			RevocationGeneration:       &zero,
			DeviceRevocationGeneration: &zero,
			EnrollmentGeneration:       enrollment,
		}, payloadAuthModeLimits())
		if err != nil || admission.Reason != "" {
			t.Fatalf("reserve %s = %+v, err=%v", objectID, admission, err)
		}
	}
	reserve("attachment-legacy", "PAYLOAD_PURPOSE_ATTACHMENT_PART", nil)
	reserve("attachment-current", "PAYLOAD_PURPOSE_ATTACHMENT_PART", &enrollmentOne)
	reserve("event-current", "PAYLOAD_PURPOSE_EVENT", &enrollmentOne)

	objectIDs := []string{"attachment-legacy", "attachment-current", "event-current"}
	stale := stalePayloadIDsFromStore(t, db, ctx)
	for _, objectID := range objectIDs {
		if stale[objectID] {
			t.Fatalf("live session-authorized %s was classified stale; stale set = %v", objectID, stale)
		}
	}

	if err := db.RevokeDeviceSession(ctx, session.ID, session.Revision+1); err != nil {
		t.Fatal(err)
	}
	stale = stalePayloadIDsFromStore(t, db, ctx)
	for _, objectID := range objectIDs {
		if !stale[objectID] {
			t.Fatalf("%s was not fenced after its session was revoked; stale set = %v", objectID, stale)
		}
	}
}
