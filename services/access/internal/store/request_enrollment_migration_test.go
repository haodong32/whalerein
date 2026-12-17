package store

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"path/filepath"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	_ "modernc.org/sqlite"
)

// TestMigration003AppliesToExisting001Schema covers a node that already
// applied the 001 schema and ledger before the enrollment-generation column
// existed. The new migration must add the column without changing the old
// checksum, and a request row created under 001 must still scan as a stamp
// whose enrollment generation is the legacy zero value.
func TestMigration003AppliesToExisting001Schema(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "legacy.db")
	schema001, err := sqliteMigrationFS.ReadFile("migrations_sqlite/001_schema.sql")
	if err != nil {
		t.Fatal(err)
	}
	migration003, err := sqliteMigrationFS.ReadFile("migrations_sqlite/003_requests_enrollment_generation.sql")
	if err != nil {
		t.Fatalf("003 migration is not embedded: %v", err)
	}
	migration004, err := sqliteMigrationFS.ReadFile("migrations_sqlite/004_payload_auth_mode.sql")
	if err != nil {
		t.Fatalf("004 migration is not embedded: %v", err)
	}

	raw, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := raw.ExecContext(ctx, string(schema001)); err != nil {
		_ = raw.Close()
		t.Fatalf("apply 001 schema: %v", err)
	}
	sum001 := sha256.Sum256(schema001)
	if _, err := raw.ExecContext(ctx, `CREATE TABLE schema_migrations (
		name TEXT PRIMARY KEY, checksum BLOB NOT NULL, applied_at INTEGER NOT NULL DEFAULT (unixepoch()*1000))`); err != nil {
		_ = raw.Close()
		t.Fatal(err)
	}
	if _, err := raw.ExecContext(ctx, `INSERT INTO schema_migrations(name, checksum) VALUES ('001_schema.sql', ?1)`, sum001[:]); err != nil {
		_ = raw.Close()
		t.Fatal(err)
	}
	now := time.Now().UTC().Truncate(time.Millisecond)
	if _, err := raw.ExecContext(ctx, `
		INSERT INTO requests (request_id, host_id, device_id, command_id, payload_digest, kind,
			protocol_version, status, expires_at, forward_state, forward_after,
			grant_generation, revocation_generation, device_revocation_generation, result_limit_bytes)
		VALUES ('legacy-request', 'host', 'device', 'command', ?1, ?2, 1, 'received',
			?3, 'pending', ?4, 7, 3, 2, 1048576)`,
		[]byte("digest"), int32(whalereinv1.RequestKind_REQUEST_KIND_COMMAND),
		now.Add(time.Hour).UnixMilli(), now.UnixMilli()); err != nil {
		_ = raw.Close()
		t.Fatal(err)
	}
	if err := raw.Close(); err != nil {
		t.Fatal(err)
	}

	data, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatalf("apply migration to existing 001 ledger: %v", err)
	}

	var columns int
	if err := data.db.QueryRow(ctx, `SELECT count(*) FROM pragma_table_info('requests') WHERE name = 'enrollment_generation'`).Scan(&columns); err != nil {
		t.Fatal(err)
	}
	if columns != 1 {
		t.Fatalf("requests.enrollment_generation columns = %d, want 1", columns)
	}
	for _, column := range []string{"auth_mode", "enrollment_generation_legacy"} {
		if err := data.db.QueryRow(ctx, `SELECT count(*) FROM pragma_table_info('temporary_ciphertext_objects') WHERE name = ?1`,
			column).Scan(&columns); err != nil {
			t.Fatal(err)
		}
		if columns != 1 {
			t.Fatalf("temporary_ciphertext_objects.%s columns = %d, want 1", column, columns)
		}
	}
	for name, rawSQL := range map[string][]byte{
		"001_schema.sql":                         schema001,
		"003_requests_enrollment_generation.sql": migration003,
		"004_payload_auth_mode.sql":              migration004,
	} {
		var applied []byte
		if err := data.db.QueryRow(ctx, `SELECT checksum FROM schema_migrations WHERE name = ?1`, name).Scan(&applied); err != nil {
			t.Fatalf("ledger row %s: %v", name, err)
		}
		want := sha256.Sum256(rawSQL)
		if !bytes.Equal(applied, want[:]) {
			t.Fatalf("ledger checksum for %s does not match the embedded migration", name)
		}
	}
	// Re-running migrations must be a checksum-verified no-op.
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatalf("second migration pass: %v", err)
	}

	loaded, err := data.GetRequest(ctx, "legacy-request")
	if err != nil {
		t.Fatalf("read legacy request: %v", err)
	}
	if loaded.Stamp == nil {
		t.Fatal("legacy row lost its grant stamp")
	}
	if loaded.Stamp.GrantGeneration != 7 || loaded.Stamp.RevocationGeneration != 3 ||
		loaded.Stamp.DeviceRevocationGeneration != 2 || loaded.Stamp.ResultLimitBytes != 1048576 {
		t.Fatalf("legacy stamp changed: %+v", loaded.Stamp)
	}
	if loaded.Stamp.EnrollmentGeneration != 0 {
		t.Fatalf("legacy enrollment generation = %d, want 0", loaded.Stamp.EnrollmentGeneration)
	}
	claimed, err := data.ClaimDueRequests(ctx, now, 10, time.Minute)
	if err != nil || len(claimed) != 1 {
		t.Fatalf("claim legacy row = %d rows, err=%v", len(claimed), err)
	}
	if claimed[0].Stamp == nil || claimed[0].Stamp.EnrollmentGeneration != 0 ||
		claimed[0].Stamp.GrantGeneration != 7 {
		t.Fatalf("claimed legacy stamp = %+v", claimed[0].Stamp)
	}
}

// TestRequestEnrollmentGenerationRoundTripAcrossReopen persists a command
// stamp, reopens the SQLite node through a fresh connection and checks that
// both direct reads and the due-claim update path retain the enrollment
// generation. Clearing the column then models a pre-migration legacy row,
// which must still scan with enrollment generation zero.
func TestRequestEnrollmentGenerationRoundTripAcrossReopen(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	now := time.Now().UTC().Truncate(time.Millisecond)
	data, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	if err := data.MigrateSQLite(ctx); err != nil {
		data.Close()
		t.Fatal(err)
	}
	row := Request{
		RequestID: "r-enrollment", HostID: "host", DeviceID: "device", CommandID: "command",
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, ProtocolVersion: 1, RelayVersion: 6,
		Status: whalereinv1.OnlineStatus_received, PayloadDigest: []byte("digest"),
		ExpiresAt: now.Add(time.Hour), ForwardState: ForwardPending, ForwardAfter: now,
		Stamp: &GrantStamp{
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
			EnrollmentGeneration: 42, ResultLimitBytes: 1 << 20,
		},
	}
	outcome, err := data.CreateRequest(ctx, row)
	if err != nil || !outcome.Created {
		data.Close()
		t.Fatalf("create: %+v err=%v", outcome, err)
	}
	if outcome.Request.Stamp == nil || outcome.Request.Stamp.EnrollmentGeneration != 42 {
		data.Close()
		t.Fatalf("returned stamp = %+v", outcome.Request.Stamp)
	}
	data.Close()

	reopened, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	if err := reopened.MigrateSQLite(ctx); err != nil {
		t.Fatal(err)
	}
	loaded, err := reopened.GetRequest(ctx, "r-enrollment")
	if err != nil {
		t.Fatal(err)
	}
	if loaded.Stamp == nil || loaded.Stamp.GrantGeneration != 7 || loaded.Stamp.RevocationGeneration != 3 ||
		loaded.Stamp.DeviceRevocationGeneration != 2 || loaded.Stamp.EnrollmentGeneration != 42 ||
		loaded.Stamp.ResultLimitBytes != 1<<20 {
		t.Fatalf("reopened stamp = %+v", loaded.Stamp)
	}
	claimed, err := reopened.ClaimDueRequests(ctx, now, 10, time.Minute)
	if err != nil || len(claimed) != 1 {
		t.Fatalf("claim = %d rows, err=%v", len(claimed), err)
	}
	if claimed[0].Stamp == nil || claimed[0].Stamp.EnrollmentGeneration != 42 {
		t.Fatalf("claimed stamp = %+v", claimed[0].Stamp)
	}

	if _, err := reopened.db.Exec(ctx, `UPDATE requests SET enrollment_generation = NULL WHERE request_id = 'r-enrollment'`); err != nil {
		t.Fatal(err)
	}
	legacy, err := reopened.GetRequest(ctx, "r-enrollment")
	if err != nil {
		t.Fatal(err)
	}
	if legacy.Stamp == nil || legacy.Stamp.GrantGeneration != 7 || legacy.Stamp.RevocationGeneration != 3 ||
		legacy.Stamp.DeviceRevocationGeneration != 2 || legacy.Stamp.ResultLimitBytes != 1<<20 {
		t.Fatalf("legacy stamp lost historical fields: %+v", legacy.Stamp)
	}
	if legacy.Stamp.EnrollmentGeneration != 0 {
		t.Fatalf("legacy enrollment generation = %d, want 0", legacy.Stamp.EnrollmentGeneration)
	}
}
