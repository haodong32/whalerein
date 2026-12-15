package store

import (
	"context"
	"path/filepath"
	"testing"
)

// A BLOB default must be an empty blob, not the two-byte text "\x".
func TestSQLiteSchemaUsesEmptyBlobDefaults(t *testing.T) {
	ctx := context.Background()
	data, err := Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := data.db.Exec(ctx, `INSERT INTO requests (request_id, host_id, device_id, kind, status, expires_at)
		VALUES ('r', 'h', 'd', 1, 'pending', 0)`); err != nil {
		t.Fatal(err)
	}
	var digestType, bodyType, referenceType string
	var digestLen, bodyLen, referenceLen int
	if err := data.db.QueryRow(ctx, `SELECT typeof(payload_digest), length(payload_digest),
		typeof(request_body), length(request_body), typeof(body_reference), length(body_reference)
		FROM requests WHERE request_id='r'`).Scan(
		&digestType, &digestLen, &bodyType, &bodyLen, &referenceType, &referenceLen); err != nil {
		t.Fatal(err)
	}
	if digestType != "blob" || digestLen != 0 || bodyType != "blob" || bodyLen != 0 || referenceType != "blob" || referenceLen != 0 {
		t.Fatalf("blob defaults = %s(%d), %s(%d), %s(%d)", digestType, digestLen, bodyType, bodyLen, referenceType, referenceLen)
	}
}

// SQLite's max() returns NULL if any argument is NULL, unlike Postgres
// GREATEST. The result-update path guards each time argument with COALESCE.
func TestSQLiteMaxIgnoresNullsOnlyWithCoalesce(t *testing.T) {
	ctx := context.Background()
	data, err := Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	var guarded, unguarded *int64
	if err := data.db.QueryRow(ctx, `SELECT max(7, COALESCE(NULL, 0), COALESCE(CAST(NULL AS INTEGER), 0))`).Scan(&guarded); err != nil {
		t.Fatal(err)
	}
	if err := data.db.QueryRow(ctx, `SELECT max(7, NULL, NULL)`).Scan(&unguarded); err != nil {
		t.Fatal(err)
	}
	if guarded == nil || *guarded != 7 {
		t.Fatalf("guarded max = %v", guarded)
	}
	if unguarded != nil {
		t.Fatalf("unguarded max unexpectedly non-NULL: %v", *unguarded)
	}
}
