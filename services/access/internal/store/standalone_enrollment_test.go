package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"errors"
	"fmt"
	"os"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// testHybridKey builds one 1984-byte hybrid identity whose fingerprint is the
// store-side fingerprint.
func testHybridKey(fill byte) []byte {
	key := make([]byte, identity.PublicKeySize)
	for index := range key {
		key[index] = fill
	}
	// A structurally invalid ML-DSA key is fine here: these store tests verify
	// persistence and hashing, not signature verification.
	return key
}

func digestOf(token string) []byte {
	sum := sha256.Sum256([]byte(token))
	return sum[:]
}

// standaloneEnrollmentFixtureSeq keeps fixture enrollment tokens distinct.
var standaloneEnrollmentFixtureSeq atomic.Int64

// enrollStandaloneHostFixture enrolls one Host through the production combined
// transaction. Tests must not compose a token redemption with a separate Host
// write: the exported two-call seam that allowed that was removed so the A1
// atomicity defect cannot be reintroduced by composition.
func enrollStandaloneHostFixture(t *testing.T, s *store.Store, enrollment store.StandaloneHostEnrollment) {
	t.Helper()
	ctx := context.Background()
	at := enrollment.At
	if at.IsZero() {
		at = time.Now().UTC()
	}
	seq := standaloneEnrollmentFixtureSeq.Add(1)
	tokenID := fmt.Sprintf("fixture-enrollment-%d", seq)
	hash := sha256.Sum256([]byte(tokenID))
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, tokenID, hash[:], 1, at.Add(time.Hour), at); err != nil {
		t.Fatalf("create fixture enrollment token: %v", err)
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, hash[:], at, enrollment); err != nil {
		t.Fatalf("enroll fixture host: %v", err)
	}
}

// TestStandaloneEnrollmentMigrationApplies pins migration 007: the token table,
// its expiry index and both new hosts columns exist on a fresh database.
func TestStandaloneEnrollmentMigrationApplies(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()

	for _, table := range []string{"standalone_host_enrollment_tokens"} {
		var name string
		if err := raw.QueryRow(`SELECT name FROM sqlite_master WHERE type='table' AND name=?1`, table).Scan(&name); err != nil {
			t.Fatalf("table %s missing: %v", table, err)
		}
	}
	var index string
	if err := raw.QueryRow(`SELECT name FROM sqlite_master WHERE type='index' AND name='idx_standalone_enroll_expires'`).Scan(&index); err != nil {
		t.Fatalf("expiry index missing: %v", err)
	}
	columns := map[string]bool{}
	rows, err := raw.Query(`PRAGMA table_info(hosts)`)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = rows.Close() }()
	for rows.Next() {
		var (
			cid        int
			name       string
			ctype      string
			notNull    int
			defaultV   any
			primaryKey int
		)
		if err := rows.Scan(&cid, &name, &ctype, &notNull, &defaultV, &primaryKey); err != nil {
			t.Fatal(err)
		}
		columns[name] = true
	}
	if !columns["disabled_at"] || !columns["relay_credential_hash"] {
		t.Fatalf("hosts columns = %v", columns)
	}
	// A token row and its hash round-trip through the migrated schema.
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "token-1", digestOf("secret"),
		1, time.Now().Add(time.Minute).UTC(), time.Now().UTC()); err != nil {
		t.Fatalf("create token: %v", err)
	}
}

func TestCreateStandaloneEnrollmentTokenValidatesInput(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "", digestOf("x"), 1, now, now); err == nil {
		t.Fatal("empty token id accepted")
	}
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "id", []byte{1, 2, 3}, 1, now, now); err == nil {
		t.Fatal("short hash accepted")
	}
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "id", digestOf("x"), 0, now, now); err == nil {
		t.Fatal("zero max uses accepted")
	}
}

// TestRedeemAndEnrollDistinguishesTokenStates covers the exact 401/409/410
// mapping the public endpoint relies on, through the combined enrollment
// transaction that production uses.
func TestRedeemAndEnrollDistinguishesTokenStates(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	enrollment := enrollmentFixture(21)
	enrollment.At = now

	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("unknown"), now, enrollment); !errors.Is(err, store.ErrStandaloneTokenInvalid) {
		t.Fatalf("unknown token = %v", err)
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, []byte{1}, now, enrollment); !errors.Is(err, store.ErrStandaloneTokenInvalid) {
		t.Fatalf("bad hash length = %v", err)
	}

	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "expired", digestOf("expired"), 1,
		now.Add(-time.Second), now.Add(-time.Minute)); err != nil {
		t.Fatal(err)
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("expired"), now, enrollment); !errors.Is(err, store.ErrStandaloneTokenExpired) {
		t.Fatalf("expired token = %v", err)
	}

	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "single", digestOf("single"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	token, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("single"), now, enrollment)
	if err != nil {
		t.Fatalf("first redeem: %v", err)
	}
	if token.UsesRemaining != 0 || token.MaxUses != 1 || token.LastUsedAt == nil {
		t.Fatalf("redeemed token = %+v", token)
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("single"), now, enrollment); !errors.Is(err, store.ErrStandaloneTokenUsed) {
		t.Fatalf("second redeem = %v", err)
	}
}

// TestStandaloneEnrollmentUpsertsHostAndClearsDisabled covers the enrollment
// transaction write:
// the hybrid key, its classical prefix, the directory metadata, the relay
// credential hash and the cleared disabled marker all commit together.
func TestStandaloneEnrollmentUpsertsHostAndClearsDisabled(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(3)
	enrollment := store.StandaloneHostEnrollment{
		HostID:              "host-enroll",
		Fingerprint:         identity.Fingerprint(key),
		DisplayName:         "Studio Mac",
		OSFamily:            "macos",
		HybridPublicKey:     key,
		RelayCredentialHash: digestOf("relay-one"),
		At:                  now,
	}
	enrollStandaloneHostFixture(t, s, enrollment)
	credential, err := s.StandaloneHostCredential(ctx, "host-enroll")
	if err != nil {
		t.Fatalf("read credential: %v", err)
	}
	if credential.DisabledAt != nil || !bytes.Equal(credential.RelayCredentialHash, digestOf("relay-one")) {
		t.Fatalf("credential = %+v", credential)
	}
	storedKey, err := s.HostAuthorizationKey(ctx, "host-enroll")
	if err != nil || !bytes.Equal(storedKey, key) {
		t.Fatalf("authorization key err=%v", err)
	}
	hosts, err := s.ListStandaloneHosts(ctx)
	if err != nil || len(hosts) != 1 {
		t.Fatalf("hosts = %+v err=%v", hosts, err)
	}
	if hosts[0].DisplayName != "Studio Mac" || hosts[0].Fingerprint != identity.Fingerprint(key) || hosts[0].DeviceCount != 0 {
		t.Fatalf("host view = %+v", hosts[0])
	}

	// Revocation closes the whitelist for both the WS credential and the Host
	// signature key.
	if _, err := s.DisableStandaloneHost(ctx, "host-enroll", now); err != nil {
		t.Fatalf("disable host: %v", err)
	}
	credential, err = s.StandaloneHostCredential(ctx, "host-enroll")
	if err != nil || credential.DisabledAt == nil {
		t.Fatalf("disabled credential = %+v err=%v", credential, err)
	}
	if _, err := s.HostAuthorizationKey(ctx, "host-enroll"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("disabled host authorization key = %v", err)
	}

	// A fresh operator token re-enrolls the Host: new identity, new credential,
	// disabled marker cleared.
	newKey := testHybridKey(9)
	enrollment.HybridPublicKey = newKey
	enrollment.Fingerprint = identity.Fingerprint(newKey)
	enrollment.RelayCredentialHash = digestOf("relay-two")
	enrollment.DisplayName = "Renamed Mac"
	enrollStandaloneHostFixture(t, s, enrollment)
	credential, err = s.StandaloneHostCredential(ctx, "host-enroll")
	if err != nil || credential.DisabledAt != nil || !bytes.Equal(credential.RelayCredentialHash, digestOf("relay-two")) {
		t.Fatalf("re-enrolled credential = %+v err=%v", credential, err)
	}
	storedKey, err = s.HostAuthorizationKey(ctx, "host-enroll")
	if err != nil || !bytes.Equal(storedKey, newKey) {
		t.Fatalf("re-enrolled key err=%v", err)
	}
}

func TestStandaloneEnrollmentValidatesHostMetadata(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(1)
	cases := []struct {
		name   string
		mutate func(*store.StandaloneHostEnrollment)
	}{
		{"missing host id", func(e *store.StandaloneHostEnrollment) { e.HostID = "" }},
		{"short hybrid key", func(e *store.StandaloneHostEnrollment) { e.HybridPublicKey = key[:10] }},
		{"short relay hash", func(e *store.StandaloneHostEnrollment) { e.RelayCredentialHash = []byte{1} }},
		{"control characters", func(e *store.StandaloneHostEnrollment) { e.DisplayName = "bad\x00name" }},
		{"oversized os family", func(e *store.StandaloneHostEnrollment) { e.OSFamily = "0123456789abcdefg" }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			enrollment := store.StandaloneHostEnrollment{
				HostID: "host-validate", Fingerprint: identity.Fingerprint(key),
				DisplayName: "Mac", OSFamily: "macos", HybridPublicKey: key,
				RelayCredentialHash: digestOf("relay"), At: now,
			}
			tc.mutate(&enrollment)
			if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, make([]byte, sha256.Size), now, enrollment); err == nil {
				t.Fatal("invalid enrollment accepted")
			}
		})
	}
	if _, err := s.StandaloneHostCredential(ctx, ""); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("empty host credential = %v", err)
	}
	if _, err := s.StandaloneHostCredential(ctx, "missing"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("missing host credential = %v", err)
	}
}

func TestDisableStandaloneHostIsIdempotentAndEnableRestores(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(2)
	enrollStandaloneHostFixture(t, s, store.StandaloneHostEnrollment{
		HostID: "host-toggle", Fingerprint: identity.Fingerprint(key), DisplayName: "Mac",
		OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: digestOf("relay"), At: now,
	})
	first, err := s.DisableStandaloneHost(ctx, "host-toggle", now)
	if err != nil {
		t.Fatal(err)
	}
	second, err := s.DisableStandaloneHost(ctx, "host-toggle", now.Add(time.Hour))
	if err != nil {
		t.Fatalf("idempotent revoke: %v", err)
	}
	if !first.Equal(second) {
		t.Fatalf("revoke moved the disabled timestamp: %v != %v", first, second)
	}
	if _, err := s.DisableStandaloneHost(ctx, "missing", now); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("revoke missing host = %v", err)
	}
	if err := s.EnableStandaloneHost(ctx, "host-toggle"); err != nil {
		t.Fatalf("enable host: %v", err)
	}
	credential, err := s.StandaloneHostCredential(ctx, "host-toggle")
	if err != nil || credential.DisabledAt != nil {
		t.Fatalf("enabled credential = %+v err=%v", credential, err)
	}
	if err := s.EnableStandaloneHost(ctx, "missing"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("enable missing host = %v", err)
	}
	if count, err := s.StandaloneHostCount(ctx); err != nil || count != 1 {
		t.Fatalf("host count = %d err=%v", count, err)
	}
}

// TestListStandaloneDevicesReportsGrantState covers the admin device list: one
// row per Host-scoped grant, revoked reflected from the grant row.
func TestListStandaloneDevicesReportsGrantState(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(4)
	for _, hostID := range []string{"host-a", "host-b"} {
		enrollStandaloneHostFixture(t, s, store.StandaloneHostEnrollment{
			HostID: hostID, Fingerprint: identity.Fingerprint(key), DisplayName: hostID,
			OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: digestOf("relay-" + hostID), At: now,
		})
	}
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(`INSERT INTO grants(host_id, device_id, created_at, updated_at, revoked_at)
		VALUES ('host-a','device-1',?1,?1,NULL), ('host-a','device-2',?1,?1,?1), ('host-b','device-3',?1,?1,NULL)`,
		now.UnixMilli()); err != nil {
		t.Fatal(err)
	}
	devices, err := s.ListStandaloneDevices(ctx, "host-a")
	if err != nil {
		t.Fatalf("list devices: %v", err)
	}
	if len(devices) != 2 || devices[0].DeviceID != "device-1" || devices[0].Revoked ||
		devices[1].DeviceID != "device-2" || !devices[1].Revoked {
		t.Fatalf("host-a devices = %+v", devices)
	}
	all, err := s.ListStandaloneDevices(ctx, "")
	if err != nil || len(all) != 3 {
		t.Fatalf("all devices = %+v err=%v", all, err)
	}
	hosts, err := s.ListStandaloneHosts(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if len(hosts) != 2 || hosts[0].DeviceCount != 1 || hosts[1].DeviceCount != 1 {
		t.Fatalf("host device counts = %+v", hosts)
	}
}

// The admin host view reports "active" grants. Migration 010 made a
// generation-0 grant inactive while its Host is disabled (the grant row stays
// unrevoked so a same-key re-enrollment can restore it), so the raw
// "revoked_at IS NULL" count no longer matches the canonical grant_authority
// rule and reports devices as active on a revoked Host.
func TestListStandaloneHostsCountsActiveGrantsOnly(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(11)
	for _, hostID := range []string{"host-disabled", "host-active"} {
		enrollStandaloneHostFixture(t, s, store.StandaloneHostEnrollment{
			HostID: hostID, Fingerprint: identity.Fingerprint(key), DisplayName: hostID,
			OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: digestOf("relay-" + hostID), At: now,
		})
	}
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(`INSERT INTO devices (device_id) VALUES ('device-1'), ('device-2');
		INSERT INTO grants(host_id, device_id, created_at, updated_at, revoked_at)
		VALUES ('host-disabled','device-1',?1,?1,NULL), ('host-active','device-2',?1,?1,NULL)`, now.UnixMilli()); err != nil {
		t.Fatal(err)
	}
	counts := func() map[string]int {
		t.Helper()
		hosts, err := s.ListStandaloneHosts(ctx)
		if err != nil {
			t.Fatalf("list standalone hosts: %v", err)
		}
		out := make(map[string]int, len(hosts))
		for _, host := range hosts {
			out[host.HostID] = host.DeviceCount
		}
		return out
	}
	if _, err := s.DisableStandaloneHost(ctx, "host-disabled", now); err != nil {
		t.Fatalf("disable host: %v", err)
	}
	if got := counts(); got["host-disabled"] != 0 || got["host-active"] != 1 {
		t.Fatalf("device counts after host disable = %v, want host-disabled=0 host-active=1", got)
	}
	// Same-key re-enrollment restores the Host and its preserved grant.
	enrollStandaloneHostFixture(t, s, store.StandaloneHostEnrollment{
		HostID: "host-disabled", Fingerprint: identity.Fingerprint(key), DisplayName: "host-disabled",
		OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: digestOf("relay-restored"), At: now.Add(time.Minute),
	})
	if got := counts(); got["host-disabled"] != 1 || got["host-active"] != 1 {
		t.Fatalf("device counts after same-key re-enrollment = %v, want both 1", got)
	}
}

// TestStandaloneEnrollmentTokenIsStoredOnlyAsAHash is the AC-14 at-rest proof:
// the raw enrollment token never appears in the SQLite database or its WAL.
func TestStandaloneEnrollmentTokenIsStoredOnlyAsAHash(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const rawToken = "synthetic-raw-enrollment-token-not-a-real-secret"
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "at-rest", digestOf(rawToken), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	for _, suffix := range []string{"", "-wal"} {
		content, err := os.ReadFile(db.SQLitePath + suffix)
		if err != nil {
			if suffix != "" && os.IsNotExist(err) {
				continue
			}
			t.Fatalf("read database%s: %v", suffix, err)
		}
		if bytes.Contains(content, []byte(rawToken)) {
			t.Fatalf("raw enrollment token found in the database%s", suffix)
		}
	}
}

// enrollmentFixture builds one valid Host enrollment for the combined
// redemption-plus-enrollment transaction.
func enrollmentFixture(fill byte) store.StandaloneHostEnrollment {
	key := testHybridKey(fill)
	return store.StandaloneHostEnrollment{
		HostID:              "host-combined",
		Fingerprint:         identity.Fingerprint(key),
		DisplayName:         "Studio Mac",
		OSFamily:            "macos",
		HybridPublicKey:     key,
		RelayCredentialHash: digestOf("relay-combined"),
	}
}

// failingHostInsertForStore installs a trigger that aborts every hosts write so
// the Host half of the enrollment transaction fails after the token use was
// consumed in the same transaction.
func failingHostInsertForStore(t *testing.T, dbPath string, install bool) {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+dbPath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	statement := `DROP TRIGGER IF EXISTS fail_host_enroll`
	if install {
		statement = `CREATE TRIGGER fail_host_enroll BEFORE INSERT ON hosts
			BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END`
	}
	if _, err := raw.ExecContext(context.Background(), statement); err != nil {
		t.Fatalf("fault injection: %v", err)
	}
}

// TestRedeemAndEnrollCommitsTokenAndHostTogether proves the successful combined
// path: one use is consumed and the Host row with its pinned credential exists
// after the same call.
func TestRedeemAndEnrollCommitsTokenAndHostTogether(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "combined", digestOf("combined"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	enrollment := enrollmentFixture(3)
	enrollment.At = now
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("combined"), now, enrollment); err != nil {
		t.Fatalf("combined enrollment: %v", err)
	}
	if _, err := s.StandaloneHostCredential(ctx, "host-combined"); err != nil {
		t.Fatalf("enrolled host missing: %v", err)
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("combined"), now, enrollment); !errors.Is(err, store.ErrStandaloneTokenUsed) {
		t.Fatalf("second use = %v, want token_used", err)
	}
}

// TestRedeemAndEnrollRollsBackTheTokenWhenTheHostWriteFails is the retryability
// proof at the store boundary: a failure of the Host write rolls back the token
// use, so the same operator code still enrolls the Host on the retry.
func TestRedeemAndEnrollRollsBackTheTokenWhenTheHostWriteFails(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "rollback", digestOf("rollback"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	enrollment := enrollmentFixture(5)
	enrollment.At = now
	failingHostInsertForStore(t, db.SQLitePath, true)
	_, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("rollback"), now, enrollment)
	if err == nil {
		t.Fatal("injected Host write failure was ignored")
	}
	// The failure is a transient storage error, not a token state: the public
	// endpoint maps token sentinels to terminal 401/409/410 answers.
	for _, terminal := range []error{store.ErrStandaloneTokenInvalid, store.ErrStandaloneTokenUsed, store.ErrStandaloneTokenExpired} {
		if errors.Is(err, terminal) {
			t.Fatalf("injected Host write failure was classified as %v: %v", terminal, err)
		}
	}
	// The rollback must not leave a partially enrolled Host behind.
	if _, hostErr := s.StandaloneHostCredential(ctx, "host-combined"); !errors.Is(hostErr, store.ErrNotFound) {
		t.Fatalf("failed enrollment left a Host row: %v", hostErr)
	}
	failingHostInsertForStore(t, db.SQLitePath, false)
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("rollback"), now, enrollment); err != nil {
		t.Fatalf("retry after a failed Host write = %v, want the code still redeemable", err)
	}
}

// TestRedeemAndEnrollValidatesBeforeSpendingTheToken proves a rejected durable
// field never consumes the code, matching the public endpoint's 400 contract.
func TestRedeemAndEnrollValidatesBeforeSpendingTheToken(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "validate", digestOf("validate"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	enrollment := enrollmentFixture(7)
	enrollment.At = now
	invalid := enrollment
	invalid.DisplayName = "bad\x00name"
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("validate"), now, invalid); err == nil {
		t.Fatal("invalid directory metadata accepted")
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, []byte{1, 2, 3}, now, enrollment); !errors.Is(err, store.ErrStandaloneTokenInvalid) {
		t.Fatalf("short token hash = %v, want token_invalid", err)
	}
	if _, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("validate"), now, enrollment); err != nil {
		t.Fatalf("code spent on a rejected submission: %v", err)
	}
}

// TestRedeemAndEnrollIsAtomicUnderConcurrency proves concurrent submissions
// with a single-use code still produce exactly one Host and one success.
func TestRedeemAndEnrollIsAtomicUnderConcurrency(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "combined-race", digestOf("combined-race"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	const attempts = 8
	var (
		wg      sync.WaitGroup
		mu      sync.Mutex
		okCount int
		used    int
		other   []error
	)
	start := make(chan struct{})
	for index := 0; index < attempts; index++ {
		wg.Add(1)
		go func(index int) {
			defer wg.Done()
			<-start
			enrollment := enrollmentFixture(byte(index + 11))
			enrollment.HostID = "host-race"
			enrollment.At = now
			_, err := s.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, digestOf("combined-race"), now, enrollment)
			mu.Lock()
			defer mu.Unlock()
			switch {
			case err == nil:
				okCount++
			case errors.Is(err, store.ErrStandaloneTokenUsed):
				used++
			default:
				other = append(other, err)
			}
		}(index)
	}
	close(start)
	wg.Wait()
	if len(other) > 0 {
		t.Fatalf("unexpected errors: %v", other)
	}
	if okCount != 1 || used != attempts-1 {
		t.Fatalf("successes=%d used=%d", okCount, used)
	}
	hosts, err := s.ListStandaloneHosts(ctx)
	if err != nil || len(hosts) != 1 || hosts[0].HostID != "host-race" {
		t.Fatalf("hosts = %+v err=%v", hosts, err)
	}
}

func TestStandaloneHostDisableAndKeyRotationFenceDeviceGrantsAndTokenCleanup(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(5)
	enrollment := store.StandaloneHostEnrollment{
		HostID:              "host-fence",
		Fingerprint:         identity.Fingerprint(key),
		DisplayName:         "Fence Mac",
		OSFamily:            "macos",
		HybridPublicKey:     key,
		RelayCredentialHash: digestOf("relay-fence-1"),
		At:                  now,
	}
	enrollStandaloneHostFixture(t, s, enrollment)
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(
		`INSERT INTO devices (device_id) VALUES ('device-1');
		 INSERT INTO grants (host_id, device_id, enrollment_generation) VALUES ('host-fence', 'device-1', 0)`); err != nil {
		t.Fatal(err)
	}

	grant, err := s.AdmissionGrantFor(ctx, "host-fence", "device-1")
	if err != nil || !grant.Active {
		t.Fatalf("active standalone grant = %+v err=%v", grant, err)
	}

	// Disabling the Standalone Host must immediately mark its generation-0
	// Device grants inactive in grant_authority.
	if _, err := s.DisableStandaloneHost(ctx, "host-fence", now); err != nil {
		t.Fatal(err)
	}
	grant, err = s.AdmissionGrantFor(ctx, "host-fence", "device-1")
	if err != nil || grant.Active {
		t.Fatalf("grant remained active after Standalone Host disable: %+v err=%v", grant, err)
	}

	// Same-key re-enrollment restores the Host and preserves existing grants.
	enrollment.RelayCredentialHash = digestOf("relay-fence-2")
	enrollStandaloneHostFixture(t, s, enrollment)
	grant, err = s.AdmissionGrantFor(ctx, "host-fence", "device-1")
	if err != nil || !grant.Active {
		t.Fatalf("same-key re-enrollment did not restore grant: %+v err=%v", grant, err)
	}

	// Key-rotating re-enrollment revokes prior Device grants paired to the old key.
	rotatedKey := testHybridKey(21)
	enrollment.HybridPublicKey = rotatedKey
	enrollment.Fingerprint = identity.Fingerprint(rotatedKey)
	enrollment.RelayCredentialHash = digestOf("relay-fence-3")
	enrollStandaloneHostFixture(t, s, enrollment)
	grant, err = s.AdmissionGrantFor(ctx, "host-fence", "device-1")
	if err != nil || grant.Active {
		t.Fatalf("key-rotating re-enrollment left old Device grant active: %+v err=%v", grant, err)
	}

	// Expired enrollment tokens are purged by DeleteExpiredStandaloneEnrollmentTokens.
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "expired-tok", digestOf("expired-tok"), 1,
		now.Add(-2*time.Hour), now.Add(-3*time.Hour)); err != nil {
		t.Fatal(err)
	}
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "fresh-tok", digestOf("fresh-tok"), 1,
		now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	deleted, err := s.DeleteExpiredStandaloneEnrollmentTokens(ctx, now.Add(-time.Hour))
	if err != nil || deleted < 1 {
		t.Fatalf("deleted=%d err=%v", deleted, err)
	}
}
