package store

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"path/filepath"
	"testing"
	"time"
)

// seedLegacyLedger creates the pre-transactional ledger with the given
// already-recorded migrations. The current runner's 001/002/003 files are
// applied by the caller as raw SQL because older nodes had no atomic runner.
func seedLegacyLedger(t *testing.T, path string, names ...string) {
	t.Helper()
	ctx := context.Background()
	raw, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := raw.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	if _, err := raw.ExecContext(ctx, `CREATE TABLE schema_migrations (
		name TEXT PRIMARY KEY, checksum BLOB NOT NULL, applied_at INTEGER NOT NULL DEFAULT (unixepoch()*1000))`); err != nil {
		t.Fatal(err)
	}
	for _, name := range names {
		rawSQL, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + name)
		if err != nil {
			t.Fatalf("read migration %s: %v", name, err)
		}
		sum := sha256.Sum256(rawSQL)
		if _, err := raw.ExecContext(ctx,
			`INSERT INTO schema_migrations(name, checksum) VALUES (?1, ?2)`, name, sum[:]); err != nil {
			t.Fatal(err)
		}
	}
}

func execLegacySQL(t *testing.T, path, statement string) {
	t.Helper()
	ctx := context.Background()
	raw, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := raw.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	if _, err := raw.ExecContext(ctx, statement); err != nil {
		t.Fatalf("apply legacy partial statement: %v", err)
	}
}

// TestLegacyPartialMigrations003And004AreRepaired covers the pre-transactional
// migration runner: a node could commit an ALTER TABLE or one of 004's
// backfills before its schema_migrations row. The documented upgrade contract
// recognises those states and finishes the missing pieces idempotently in the
// same transaction as the ledger row, instead of failing on a duplicate column
// and forcing every Device to re-pair.
func TestLegacyPartialMigrations003And004AreRepaired(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)

	t.Run("partial-003-column-without-ledger", func(t *testing.T) {
		path := filepath.Join(t.TempDir(), "partial-003.db")
		for _, name := range []string{
			"001_schema.sql",
			"002_grant_authority_foreign_tombstone.sql",
			"003_requests_enrollment_generation.sql",
		} {
			rawSQL, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + name)
			if err != nil {
				t.Fatal(err)
			}
			execLegacySQL(t, path, string(rawSQL))
		}
		seedLegacyLedger(t, path,
			"001_schema.sql",
			"002_grant_authority_foreign_tombstone.sql",
		)

		data, err := Open(ctx, path)
		if err != nil {
			t.Fatal(err)
		}
		defer data.Close()
		if err := data.MigrateSQLite(ctx); err != nil {
			t.Fatalf("repair legacy partial 003: %v", err)
		}

		var columns int
		if err := data.db.QueryRow(ctx,
			`SELECT count(*) FROM pragma_table_info('requests') WHERE name = 'enrollment_generation'`).Scan(&columns); err != nil {
			t.Fatal(err)
		}
		if columns != 1 {
			t.Fatalf("requests.enrollment_generation columns = %d, want 1", columns)
		}
		migration003, err := sqliteMigrationFS.ReadFile("migrations_sqlite/003_requests_enrollment_generation.sql")
		if err != nil {
			t.Fatal(err)
		}
		want := sha256.Sum256(migration003)
		var applied []byte
		if err := data.db.QueryRow(ctx,
			`SELECT checksum FROM schema_migrations WHERE name = '003_requests_enrollment_generation.sql'`).Scan(&applied); err != nil {
			t.Fatalf("003 ledger row after repair: %v", err)
		}
		if !bytes.Equal(applied, want[:]) {
			t.Fatal("repaired 003 ledger checksum does not match the embedded migration")
		}
		// The repaired database is stable across a second startup.
		if err := data.MigrateSQLite(ctx); err != nil {
			t.Fatalf("second migration pass after repair: %v", err)
		}
	})

	for _, state := range []struct {
		name     string
		partials []string
	}{
		{
			name: "partial-004-only-auth-mode-column",
			partials: []string{
				`ALTER TABLE temporary_ciphertext_objects
				    ADD COLUMN auth_mode TEXT NOT NULL DEFAULT 'grant'
				    CHECK (auth_mode IN ('grant', 'session'))`,
			},
		},
		{
			name: "partial-004-both-columns-without-backfills",
			partials: []string{
				`ALTER TABLE temporary_ciphertext_objects
				    ADD COLUMN auth_mode TEXT NOT NULL DEFAULT 'grant'
				    CHECK (auth_mode IN ('grant', 'session'))`,
				`ALTER TABLE temporary_ciphertext_objects
				    ADD COLUMN enrollment_generation_legacy INTEGER NOT NULL DEFAULT 0
				    CHECK (enrollment_generation_legacy IN (0, 1))`,
			},
		},
	} {
		t.Run(state.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "partial-004.db")
			seedPre004PayloadDB(t, ctx, path, now)
			for _, statement := range state.partials {
				execLegacySQL(t, path, statement)
			}

			data, err := Open(ctx, path)
			if err != nil {
				t.Fatal(err)
			}
			defer data.Close()
			if err := data.MigrateSQLite(ctx); err != nil {
				t.Fatalf("repair legacy partial 004: %v", err)
			}

			for _, column := range []string{"auth_mode", "enrollment_generation_legacy"} {
				var columns int
				if err := data.db.QueryRow(ctx,
					`SELECT count(*) FROM pragma_table_info('temporary_ciphertext_objects') WHERE name = ?1`,
					column).Scan(&columns); err != nil {
					t.Fatal(err)
				}
				if columns != 1 {
					t.Fatalf("temporary_ciphertext_objects.%s columns = %d, want 1", column, columns)
				}
			}
			for objectID, want := range map[string]struct {
				mode   string
				legacy int64
			}{
				"obj-grant-active":            {"grant", 0},
				"obj-grant-legacy-enrollment": {"grant", 1},
				"obj-session":                 {"session", 0},
				"obj-session-legacy":          {"session", 1},
			} {
				var mode string
				var legacy int64
				if err := data.db.QueryRow(ctx,
					`SELECT auth_mode, enrollment_generation_legacy
					 FROM temporary_ciphertext_objects WHERE object_id = ?1`, objectID).Scan(&mode, &legacy); err != nil {
					t.Fatalf("read repaired row %s: %v", objectID, err)
				}
				if mode != want.mode || legacy != want.legacy {
					t.Fatalf("repaired %s = %q/%d, want %q/%d", objectID, mode, legacy, want.mode, want.legacy)
				}
			}
			migration004, err := sqliteMigrationFS.ReadFile("migrations_sqlite/004_payload_auth_mode.sql")
			if err != nil {
				t.Fatal(err)
			}
			want := sha256.Sum256(migration004)
			var applied []byte
			if err := data.db.QueryRow(ctx,
				`SELECT checksum FROM schema_migrations WHERE name = '004_payload_auth_mode.sql'`).Scan(&applied); err != nil {
				t.Fatalf("004 ledger row after repair: %v", err)
			}
			if !bytes.Equal(applied, want[:]) {
				t.Fatal("repaired 004 ledger checksum does not match the embedded migration")
			}
			if err := data.MigrateSQLite(ctx); err != nil {
				t.Fatalf("second migration pass after repair: %v", err)
			}
		})
	}
}
