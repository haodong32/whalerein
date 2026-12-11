// Package storetest provides an isolated node-local SQLite database for
// component tests. It is test support only and is never imported by production
// code.
package storetest

import (
	"context"
	"path/filepath"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// DB identifies one isolated node-local SQLite database.
type DB struct {
	SQLitePath string
}

// NewSQLite creates one isolated node-local SQLite database, migrates it, and
// returns the store.
func NewSQLite(t *testing.T) (*store.Store, *DB) {
	t.Helper()
	db := &DB{SQLitePath: filepath.Join(t.TempDir(), "access.db")}
	return db.Open(t), db
}

// Open opens a new store against this SQLite file and runs migrations. Each
// call creates an independent connection, which lets a test exercise Access
// restarts against the same persisted database.
func (db *DB) Open(t *testing.T) *store.Store {
	t.Helper()
	ctx := context.Background()
	instance, err := store.Open(ctx, db.SQLitePath)
	if err != nil {
		t.Fatalf("open sqlite test store: %v", err)
	}
	if err := instance.Migrate(ctx); err != nil {
		instance.Close()
		t.Fatalf("migrate sqlite test store: %v", err)
	}
	t.Cleanup(instance.Close)
	return instance
}
