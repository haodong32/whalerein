package store

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
	"time"

	_ "modernc.org/sqlite"
)

// migrationTestColumns counts the named columns in a table on the live store.
func migrationTestColumns(t *testing.T, data *Store, table string, columns ...string) int {
	t.Helper()
	count := 0
	for _, column := range columns {
		var present int
		if err := data.db.QueryRow(context.Background(),
			`SELECT count(*) FROM pragma_table_info('`+table+`') WHERE name = ?1`, column).Scan(&present); err != nil {
			t.Fatalf("inspect column %s.%s: %v", table, column, err)
		}
		count += present
	}
	return count
}

func migrationTestLedger(t *testing.T, data *Store, name string) int {
	t.Helper()
	var count int
	if err := data.db.QueryRow(context.Background(),
		`SELECT count(*) FROM schema_migrations WHERE name = ?1`, name).Scan(&count); err != nil {
		t.Fatalf("inspect migration ledger %s: %v", name, err)
	}
	return count
}

// migrationTestExecRaw opens an independent plain SQLite connection so a test
// can inject a deterministic failure (a trigger) at the exact migration
// boundary, or build the schema a crashing older node would have left behind.
func migrationTestExecRaw(t *testing.T, path string, statements ...string) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	defer func() {
		if err := raw.Close(); err != nil {
			t.Fatalf("close raw sqlite: %v", err)
		}
	}()
	for _, statement := range statements {
		if _, err := raw.ExecContext(context.Background(), statement); err != nil {
			t.Fatalf("raw sqlite statement %.60q: %v", statement, err)
		}
	}
}

func migrationTestSQL(t *testing.T, name string) string {
	t.Helper()
	raw, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + name)
	if err != nil {
		t.Fatalf("read migration %s: %v", name, err)
	}
	return string(raw)
}

// TestFailedMigrationIsAtomic proves that a failure while applying a
// multi-statement migration (or while recording its ledger row) leaves neither
// the migration's schema effects nor a ledger row behind, and that a restart
// after the failure clears applies the migration cleanly. Deterministic
// triggers simulate a crash/error exactly between statements or between the
// migration and its ledger insert.
func TestFailedMigrationIsAtomic(t *testing.T) {
	for _, tc := range []struct {
		name    string
		trigger string
	}{
		{
			name: "ledger insert failure",
			// Fails after the whole migration would have committed under the
			// old runner, leaving schema ahead of the ledger.
			trigger: `CREATE TRIGGER inject_ledger_failure BEFORE INSERT ON schema_migrations
				WHEN NEW.name = '004_payload_auth_mode.sql'
				BEGIN SELECT RAISE(ABORT, 'injected migration ledger failure'); END`,
		},
		{
			name: "mid-migration statement failure",
			// Fails after 004's two ALTER TABLE statements would have committed
			// individually under the old non-transactional runner.
			trigger: `CREATE TRIGGER inject_backfill_failure BEFORE UPDATE OF auth_mode
				ON temporary_ciphertext_objects
				BEGIN SELECT RAISE(ABORT, 'injected migration backfill failure'); END`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			now := time.Now().UTC().Truncate(time.Millisecond)
			path := filepath.Join(t.TempDir(), "atomic.db")
			seedPre004PayloadDB(t, ctx, path, now)
			migrationTestExecRaw(t, path, tc.trigger)

			data, err := Open(ctx, path)
			if err != nil {
				t.Fatalf("open store: %v", err)
			}
			migrateErr := data.MigrateSQLite(ctx)
			columns := migrationTestColumns(t, data, "temporary_ciphertext_objects",
				"auth_mode", "enrollment_generation_legacy")
			ledger := migrationTestLedger(t, data, "004_payload_auth_mode.sql")
			data.Close()
			if migrateErr == nil {
				t.Fatal("migration reported success despite the injected failure")
			}
			if !strings.Contains(migrateErr.Error(), "004_payload_auth_mode.sql") {
				t.Fatalf("migration error does not name the failed migration: %v", migrateErr)
			}
			if columns != 0 {
				t.Fatalf("failed migration left %d of 2 new columns applied; want a full rollback", columns)
			}
			if ledger != 0 {
				t.Fatalf("failed migration recorded %d ledger rows; want 0", ledger)
			}

			// Restart with the fault cleared: the migration must now apply.
			dropTrigger := "DROP TRIGGER inject_ledger_failure"
			if strings.Contains(tc.trigger, "inject_backfill_failure") {
				dropTrigger = "DROP TRIGGER inject_backfill_failure"
			}
			migrationTestExecRaw(t, path, dropTrigger)
			reopened, err := Open(ctx, path)
			if err != nil {
				t.Fatalf("reopen store: %v", err)
			}
			defer reopened.Close()
			if err := reopened.MigrateSQLite(ctx); err != nil {
				t.Fatalf("restart after a rolled-back migration: %v", err)
			}
			if got := migrationTestColumns(t, reopened, "temporary_ciphertext_objects",
				"auth_mode", "enrollment_generation_legacy"); got != 2 {
				t.Fatalf("columns after restart = %d, want 2", got)
			}
			if got := migrationTestLedger(t, reopened, "004_payload_auth_mode.sql"); got != 1 {
				t.Fatalf("ledger rows after restart = %d, want 1", got)
			}
			var mode string
			var legacy int64
			if err := reopened.db.QueryRow(ctx,
				`SELECT auth_mode, enrollment_generation_legacy FROM temporary_ciphertext_objects
				 WHERE object_id = 'obj-session-legacy'`).Scan(&mode, &legacy); err != nil {
				t.Fatalf("read backfilled session row: %v", err)
			}
			if mode != "session" || legacy != 1 {
				t.Fatalf("backfilled obj-session-legacy = %q/%d, want session/1", mode, legacy)
			}
		})
	}
}

// TestMigrationReplayIsChecksumStable is a small guard that the embedded
// migration files were not edited to make them re-runnable: the ledger
// checksums recorded for a fresh database must still match the shipped files.
func TestMigrationReplayIsChecksumStable(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "checksums.db")
	data, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatalf("migrate: %v", err)
	}
	entries, err := sqliteMigrationFS.ReadDir("migrations_sqlite")
	if err != nil {
		t.Fatal(err)
	}
	count := 0
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasSuffix(entry.Name(), ".sql") {
			continue
		}
		raw, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + entry.Name())
		if err != nil {
			t.Fatal(err)
		}
		want := sha256.Sum256(raw)
		var applied []byte
		if err := data.db.QueryRow(ctx,
			`SELECT checksum FROM schema_migrations WHERE name = ?1`, entry.Name()).Scan(&applied); err != nil {
			t.Fatalf("ledger row for %s: %v", entry.Name(), err)
		}
		if fmt.Sprintf("%x", applied) != fmt.Sprintf("%x", want[:]) {
			t.Fatalf("ledger checksum for %s does not match the shipped file", entry.Name())
		}
		count++
	}
	if count == 0 {
		t.Fatal("no migrations were applied")
	}
}

// The baseline schema's connection PRAGMAs must be separated from the
// transactional body without touching the file bytes, while ordinary
// migrations pass through unchanged. Comments before a non-PRAGMA statement
// stay in the body.
func TestSplitMigrationPreamble(t *testing.T) {
	schema001 := migrationTestSQL(t, "001_schema.sql")
	pragmas, body := splitMigrationPreamble(schema001)
	if !strings.Contains(pragmas, "PRAGMA foreign_keys = ON;") ||
		!strings.Contains(pragmas, "PRAGMA journal_mode = WAL;") ||
		!strings.Contains(pragmas, "PRAGMA synchronous = FULL;") {
		t.Fatalf("baseline preamble = %q, want all three connection pragmas", pragmas)
	}
	if strings.Contains(pragmas, "CREATE TABLE") {
		t.Fatalf("preamble swallowed schema DDL: %q", pragmas)
	}
	if strings.Contains(body, "PRAGMA ") {
		t.Fatalf("transactional body still contains a pragma: %.120q", body)
	}
	if !strings.HasPrefix(strings.TrimSpace(body), "CREATE TABLE IF NOT EXISTS app_settings") {
		t.Fatalf("transactional body starts at %.80q, want the app_settings table", strings.TrimSpace(body))
	}
	for _, name := range []string{
		"002_grant_authority_foreign_tombstone.sql",
		"003_requests_enrollment_generation.sql",
		"004_payload_auth_mode.sql",
		"005_foreign_host_removals.sql",
		"006_device_key_fences.sql",
		"007_standalone_host_enrollment.sql",
		"008_pairing_cleanup_indexes.sql",
		"009_revocation_sync_latch.sql",
		"010_standalone_grant_authority_disabled_host.sql",
	} {
		raw := migrationTestSQL(t, name)
		gotPragmas, gotBody := splitMigrationPreamble(raw)
		if gotPragmas != "" || gotBody != raw {
			t.Fatalf("migration %s was split: pragmas=%q bodyChanged=%v", name, gotPragmas, gotBody != raw)
		}
	}
	commented := "-- note\nCREATE TABLE x(y);"
	if gotPragmas, gotBody := splitMigrationPreamble(commented); gotPragmas != "" || gotBody != commented {
		t.Fatalf("commented non-pragma migration was changed: pragmas=%q body=%q", gotPragmas, gotBody)
	}
}

// A database that a newer Access binary migrated in place must not be opened
// silently by an older binary. The architecture contract promises that an
// unknown newer migration prevents startup with an actionable error; silently
// ignoring it would run older code against a schema it does not know.
func TestMigrateRefusesUnknownNewerMigration(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "future-migration.db")
	data, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	if err := data.MigrateSQLite(ctx); err != nil {
		data.Close()
		t.Fatalf("migrate current schema: %v", err)
	}
	data.Close()
	// A newer binary applied a schema migration this build does not embed (the
	// synthetic 099 stands in for any future migration) and recorded it. Opening
	// the node must refuse instead of running old code against a newer schema.
	migrationTestExecRaw(t, path,
		`INSERT INTO schema_migrations(name, checksum) VALUES ('099_future_schema.sql', X'0102')`)

	older, err := Open(ctx, path)
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer older.Close()
	err = older.MigrateSQLite(ctx)
	if err == nil {
		t.Fatal("unknown newer migration was silently accepted")
	}
	if !strings.Contains(err.Error(), "099_future_schema.sql") {
		t.Fatalf("unknown-migration error does not name the migration: %v", err)
	}
	if !strings.Contains(err.Error(), "unknown newer migration") || !strings.Contains(err.Error(), "docs/deploy.md") {
		t.Fatalf("unknown-migration error is not actionable: %v", err)
	}
	var rows int
	if err := older.db.QueryRow(ctx, `SELECT count(*) FROM schema_migrations WHERE name = '099_future_schema.sql'`).Scan(&rows); err != nil {
		t.Fatalf("inspect unknown ledger row: %v", err)
	}
	if rows != 1 {
		t.Fatalf("refused startup modified the newer migration ledger row: count=%d", rows)
	}
}
