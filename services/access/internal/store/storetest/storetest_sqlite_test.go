package storetest

import (
	"context"
	"testing"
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
