package storetest

import (
	"context"
	"database/sql"
	"path/filepath"
	"testing"

	_ "modernc.org/sqlite"
)

func TestNewSQLiteAndReopen(t *testing.T) {
	s, db := NewSQLite(t)
	if db.SQLitePath == "" {
		t.Fatal("expected SQLitePath to be set")
	}
	if err := s.Ping(context.Background()); err != nil {
		t.Fatalf("ping initial store: %v", err)
	}
	reopened := db.Open(t)
	if err := reopened.Ping(context.Background()); err != nil {
		t.Fatalf("ping reopened store: %v", err)
	}
}

func TestOpenSQLiteErrors(t *testing.T) {
	ctx := context.Background()
	if _, err := openSQLite(ctx, ""); err == nil {
		t.Fatal("expected empty path to fail open")
	}
	badSchema := filepath.Join(t.TempDir(), "bad-schema.db")
	conn, err := sql.Open("sqlite", badSchema)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := conn.ExecContext(ctx, `CREATE TABLE schema_migrations(name TEXT PRIMARY KEY, checksum BLOB NOT NULL); INSERT INTO schema_migrations(name, checksum) VALUES('001_schema.sql', X'00');`); err != nil {
		_ = conn.Close()
		t.Fatal(err)
	}
	if err := conn.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := openSQLite(ctx, badSchema); err == nil {
		t.Fatal("expected mismatched migration ledger to fail migrate")
	}
}
