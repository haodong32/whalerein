package store

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"path/filepath"
	"testing"
	"time"

	_ "modernc.org/sqlite"
)

// TestRevocationSyncLatchSurvivesFreshnessInvalidation proves the durable
// "ever synced" latch that disambiguates cursor 0: a complete sync of an empty
// log sets it even though the cursor stays 0, and clearing freshness after a
// compaction gap must not clear it (otherwise the next poll would treat the
// gapped node as brand new and bootstrap past the gap).
func TestRevocationSyncLatchSurvivesFreshnessInvalidation(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "latch.db")
	data, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatal(err)
	}
	if ever, err := data.RevocationEverSynced(ctx); err != nil || ever {
		t.Fatalf("fresh database latch = %v err=%v, want false", ever, err)
	}
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.AdvanceRevocationCursor(ctx, 0, now); err != nil {
		t.Fatal(err)
	}
	if ever, err := data.RevocationEverSynced(ctx); err != nil || !ever {
		t.Fatalf("latch after empty-log sync = %v err=%v, want true", ever, err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 0 || !syncedAt.Equal(now) {
		t.Fatalf("empty-log cursor = %d at %v err=%v", seq, syncedAt, err)
	}
	if err := data.InvalidateRevocationFreshness(ctx); err != nil {
		t.Fatal(err)
	}
	if ever, err := data.RevocationEverSynced(ctx); err != nil || !ever {
		t.Fatalf("latch after freshness invalidation = %v err=%v, want true", ever, err)
	}
	if _, syncedAt, err := data.RevocationCursor(ctx); err != nil || syncedAt.UnixMilli() != 0 {
		t.Fatalf("freshness after invalidation = %v err=%v, want cleared", syncedAt, err)
	}
}

// seedPre009RevocationDB builds a node database at the pre-009 schema revision
// with one chosen revocation cursor row.
func seedPre009RevocationDB(t *testing.T, ctx context.Context, path string, seq int64, syncedAt time.Time) {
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
	names := []string{
		"001_schema.sql",
		"002_grant_authority_foreign_tombstone.sql",
		"003_requests_enrollment_generation.sql",
		"004_payload_auth_mode.sql",
		"005_foreign_host_removals.sql",
		"006_device_key_fences.sql",
		"007_standalone_host_enrollment.sql",
		"008_pairing_cleanup_indexes.sql",
	}
	for _, name := range names {
		rawSQL, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + name)
		if err != nil {
			t.Fatalf("read pre-009 migration %s: %v", name, err)
		}
		if _, err := raw.ExecContext(ctx, string(rawSQL)); err != nil {
			t.Fatalf("apply pre-009 migration %s: %v", name, err)
		}
	}
	if _, err := raw.ExecContext(ctx, `CREATE TABLE schema_migrations (
		name TEXT PRIMARY KEY, checksum BLOB NOT NULL, applied_at INTEGER NOT NULL DEFAULT (unixepoch()*1000))`); err != nil {
		t.Fatal(err)
	}
	for _, name := range names {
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
	syncedAtMs := syncedAt.UTC().UnixMilli()
	if syncedAt.IsZero() {
		syncedAtMs = 0
	}
	if _, err := raw.ExecContext(ctx,
		`UPDATE revocation_cursor SET seq=?1, synced_at_unix_ms=?2 WHERE id=1`,
		seq, syncedAtMs); err != nil {
		t.Fatal(err)
	}
}

// TestMigration009BackfillsTheSyncLatch proves an existing node upgrades in
// place: any database that had already proven a cursor current (including the
// empty cursor 0 with a timestamp) is latched as synced, while a genuinely
// untouched database remains a fresh bootstrap candidate.
func TestMigration009BackfillsTheSyncLatch(t *testing.T) {
	ctx := context.Background()
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	for _, test := range []struct {
		name     string
		seq      int64
		syncedAt time.Time
		want     bool
	}{
		{"previously synced empty cursor", 0, now, true},
		{"non-zero cursor", 7, now, true},
		{"never synced", 0, time.Time{}, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "upgrade.db")
			seedPre009RevocationDB(t, ctx, path, test.seq, test.syncedAt)
			data, err := Open(ctx, path)
			if err != nil {
				t.Fatal(err)
			}
			defer data.Close()
			if err := data.MigrateSQLite(ctx); err != nil {
				t.Fatalf("upgrade migration: %v", err)
			}
			if got := migrationTestColumns(t, data, "revocation_cursor", "ever_synced"); got != 1 {
				t.Fatalf("revocation_cursor.ever_synced columns = %d, want 1", got)
			}
			if ever, err := data.RevocationEverSynced(ctx); err != nil || ever != test.want {
				t.Fatalf("backfilled latch = %v err=%v, want %v", ever, err, test.want)
			}
			// The upgrade keeps the cursor and timestamp it had.
			wantSyncedMs := test.syncedAt.UnixMilli()
			if test.syncedAt.IsZero() {
				wantSyncedMs = 0
			}
			seq, syncedAt, err := data.RevocationCursor(ctx)
			if err != nil || seq != test.seq || syncedAt.UnixMilli() != wantSyncedMs {
				t.Fatalf("cursor after upgrade = %d at %v err=%v, want %d at %d ms",
					seq, syncedAt, err, test.seq, wantSyncedMs)
			}
		})
	}
}
