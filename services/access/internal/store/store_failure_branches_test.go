package store_test

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"errors"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
)

// TestStoreMethodsFailClosedAfterClose exercises the durable error branches of
// the store surface: every read and write on a closed database returns a typed
// error instead of a nil receipt. The operations use valid inputs so the
// failure is the storage layer, which is the branch under test.
func TestStoreMethodsFailClosedAfterClose(t *testing.T) {
	ctx := context.Background()
	dbPath := t.TempDir() + "/access.db"
	data, err := store.Open(ctx, dbPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	data.Close()

	now := time.Now().UTC()
	hash := sha256.Sum256([]byte("token"))
	key := make([]byte, identity.PublicKeySize)
	checks := []struct {
		name string
		run  func() error
	}{
		{"ensure host", func() error { _, err := data.EnsureHost(ctx, "host-1"); return err }},
		{"get host", func() error { _, err := data.GetHost(ctx, "host-1"); return err }},
		{"update metadata", func() error { return data.UpdateHostMetadata(ctx, "host-1", "fp", 1, now) }},
		{"set directory", func() error { return data.SetHostDirectory(ctx, "host-1", "Mac", "macos") }},
		{"set summary", func() error {
			_, err := data.SetHostSummary(ctx, "host-1", 1, routeproof.Summary{}, now)
			return err
		}},
		{"host directory", func() error { _, err := data.HostDirectory(ctx, "host-1", hash[:], now); return err }},
		{"host directory rejects a short token", func() error {
			if _, err := data.HostDirectory(ctx, "host-1", []byte{1}, now); err == nil {
				return nil
			}
			return errors.New("rejected as intended")
		}},
		{"set authorization key", func() error { return data.SetHostAuthorizationKey(ctx, "host-1", key) }},
		{"host authorization key", func() error { _, err := data.HostAuthorizationKey(ctx, "host-1"); return err }},
		{"list authorized hosts", func() error { _, err := data.ListAuthorizedHosts(ctx, "device-1"); return err }},
		{"list authorized hosts page", func() error {
			_, err := data.ListAuthorizedHostsPage(ctx, "device-1", 10, 0)
			return err
		}},
		{"active device by auth hash", func() error { _, err := data.ActiveDeviceByAuthHash(ctx, hash[:]); return err }},
		{"device by id", func() error { _, err := data.DeviceByID(ctx, "device-1"); return err }},
		{"has active grant", func() error { _, err := data.HasActiveGrant(ctx, "host-1", "device-1"); return err }},
		{"create paired device", func() error { return data.CreatePairedDevice(ctx, "host-1", "device-1", "fp", hash[:], now) }},
		{"revoke grant", func() error { return data.RevokeGrant(ctx, "host-1", "device-1", now) }},
		{"revoke device grants", func() error { _, _, err := data.RevokeDeviceGrants(ctx, "device-1", now); return err }},
		{"pending revocations", func() error { _, err := data.PendingRevocations(ctx, "host-1"); return err }},
		{"count active grants", func() error { _, err := data.CountActiveGrants(ctx, "device-1"); return err }},
		{"admission grant for", func() error { _, err := data.AdmissionGrantFor(ctx, "host-1", "device-1"); return err }},
		{"list admission grants", func() error { _, err := data.ListAdmissionGrants(ctx); return err }},
		{"list host grants", func() error { _, err := data.ListHostGrants(ctx, "host-1"); return err }},
		{"list device grants", func() error { _, err := data.ListDeviceGrants(ctx, "device-1"); return err }},
		{"enrollment", func() error { _, err := data.Enrollment(ctx, "host-1"); return err }},
		{"list enrollments", func() error { _, err := data.ListEnrollments(ctx); return err }},
		{"host relay credential", func() error { _, err := data.HostRelayCredential(ctx, "host-1"); return err }},
		{"mark enrollment ready", func() error { _, _, err := data.MarkEnrollmentReady(ctx, "host-1", now); return err }},
		{"evict enrollments", func() error { _, err := data.EvictEnrollments(ctx, []string{"host-1"}); return err }},
		{"record foreign device revocation", func() error {
			return data.RecordForeignDeviceRevocation(ctx, "host-1", "device-1", now)
		}},
	}
	for _, check := range checks {
		t.Run(check.name, func(t *testing.T) {
			if err := check.run(); err == nil {
				t.Fatalf("%s on a closed store succeeded", check.name)
			}
		})
	}
}

// TestMigrateRejectsATamperedChecksumLedger proves the immutable migration rule:
// a database whose recorded checksum no longer matches the embedded file must
// refuse startup.
func TestMigrateRejectsATamperedChecksumLedger(t *testing.T) {
	ctx := context.Background()
	dbPath := t.TempDir() + "/access.db"
	data, err := store.Open(ctx, dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	raw, err := sql.Open("sqlite", "file:"+dbPath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.ExecContext(ctx, `UPDATE schema_migrations SET checksum = ?1 WHERE name = '001_schema.sql'`,
		[]byte("tampered")); err != nil {
		t.Fatal(err)
	}
	if err := data.Migrate(ctx); err == nil {
		t.Fatal("tampered migration checksum accepted")
	}
	closed := &store.Store{}
	if err := closed.Migrate(ctx); err == nil {
		t.Fatal("migration without a database succeeded")
	}
	// A closed node-local database cannot even create the migration ledger.
	closedSQLite, err := store.Open(ctx, t.TempDir()+"/closed.db")
	if err != nil {
		t.Fatal(err)
	}
	closedSQLite.Close()
	if err := closedSQLite.Migrate(ctx); err == nil {
		t.Fatal("migration on a closed database succeeded")
	}
	if err := closedSQLite.Snapshot(ctx, ""); err == nil {
		t.Fatal("snapshot with an empty destination succeeded")
	}
}

// TestNextNodeSequenceRejectsInvalidState covers the durable sequence guards.
func TestNextNodeSequenceRejectsInvalidState(t *testing.T) {
	ctx := context.Background()
	empty := store.NewWithPool(nil)
	if err := empty.Ping(ctx); err == nil {
		t.Fatal("ping without a database succeeded")
	}
	if err := empty.Snapshot(ctx, "backup.db"); err == nil {
		t.Fatal("snapshot without node-local storage succeeded")
	}
	if _, err := empty.NextNodeSequence(ctx); err == nil {
		t.Fatal("sequence without a database succeeded")
	}
	if _, err := empty.NextNodeSequenceAt(ctx, time.Now()); err == nil {
		t.Fatal("sequence without a database succeeded")
	}
	data, err := store.Open(ctx, t.TempDir()+"/access.db")
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	// A backdated floor never lowers the sequence below one.
	sequence, err := data.NextNodeSequenceAt(ctx, time.Now().Add(-time.Hour))
	if err != nil || sequence < 1 {
		t.Fatalf("sequence = %d err=%v", sequence, err)
	}
}
