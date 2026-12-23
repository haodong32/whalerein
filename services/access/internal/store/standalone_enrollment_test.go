package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"errors"
	"os"
	"sync"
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

// TestStandaloneEnrollmentMigrationApplies pins migration 006: the token table,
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

// TestRedeemStandaloneEnrollmentTokenDistinguishesStates covers the exact
// 401/409/410 mapping the public endpoint relies on.
func TestRedeemStandaloneEnrollmentTokenDistinguishesStates(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()

	if _, err := s.RedeemStandaloneEnrollmentToken(ctx, digestOf("unknown"), now); !errors.Is(err, store.ErrStandaloneTokenInvalid) {
		t.Fatalf("unknown token = %v", err)
	}
	if _, err := s.RedeemStandaloneEnrollmentToken(ctx, []byte{1}, now); !errors.Is(err, store.ErrStandaloneTokenInvalid) {
		t.Fatalf("bad hash length = %v", err)
	}

	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "expired", digestOf("expired"), 1,
		now.Add(-time.Second), now.Add(-time.Minute)); err != nil {
		t.Fatal(err)
	}
	if _, err := s.RedeemStandaloneEnrollmentToken(ctx, digestOf("expired"), now); !errors.Is(err, store.ErrStandaloneTokenExpired) {
		t.Fatalf("expired token = %v", err)
	}

	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "single", digestOf("single"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	token, err := s.RedeemStandaloneEnrollmentToken(ctx, digestOf("single"), now)
	if err != nil {
		t.Fatalf("first redeem: %v", err)
	}
	if token.UsesRemaining != 0 || token.MaxUses != 1 || token.LastUsedAt == nil {
		t.Fatalf("redeemed token = %+v", token)
	}
	if _, err := s.RedeemStandaloneEnrollmentToken(ctx, digestOf("single"), now); !errors.Is(err, store.ErrStandaloneTokenUsed) {
		t.Fatalf("second redeem = %v", err)
	}
}

// TestStandaloneEnrollmentRedemptionIsAtomicUnderConcurrency is the AC-14
// double-spend proof: ten parallel redemptions of a --uses 1 token produce one
// success and nine token_used errors.
func TestStandaloneEnrollmentRedemptionIsAtomicUnderConcurrency(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.CreateStandaloneEnrollmentToken(ctx, "race", digestOf("race"), 1,
		now.Add(time.Minute), now); err != nil {
		t.Fatal(err)
	}
	const attempts = 10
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
		go func() {
			defer wg.Done()
			<-start
			_, err := s.RedeemStandaloneEnrollmentToken(ctx, digestOf("race"), now)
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
		}()
	}
	close(start)
	wg.Wait()
	if len(other) > 0 {
		t.Fatalf("unexpected errors: %v", other)
	}
	if okCount != 1 || used != attempts-1 {
		t.Fatalf("successes=%d used=%d", okCount, used)
	}
}

// TestEnrollStandaloneHostUpsertsAndClearsDisabled covers the enrollment write:
// the hybrid key, its classical prefix, the directory metadata, the relay
// credential hash and the cleared disabled marker all commit together.
func TestEnrollStandaloneHostUpsertsAndClearsDisabled(t *testing.T) {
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
	if err := s.EnrollStandaloneHost(ctx, enrollment); err != nil {
		t.Fatalf("enroll host: %v", err)
	}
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
	if err := s.EnrollStandaloneHost(ctx, enrollment); err != nil {
		t.Fatalf("re-enroll host: %v", err)
	}
	credential, err = s.StandaloneHostCredential(ctx, "host-enroll")
	if err != nil || credential.DisabledAt != nil || !bytes.Equal(credential.RelayCredentialHash, digestOf("relay-two")) {
		t.Fatalf("re-enrolled credential = %+v err=%v", credential, err)
	}
	storedKey, err = s.HostAuthorizationKey(ctx, "host-enroll")
	if err != nil || !bytes.Equal(storedKey, newKey) {
		t.Fatalf("re-enrolled key err=%v", err)
	}
}

func TestEnrollStandaloneHostValidatesInput(t *testing.T) {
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
			if err := s.EnrollStandaloneHost(ctx, enrollment); err == nil {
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
	if err := s.EnrollStandaloneHost(ctx, store.StandaloneHostEnrollment{
		HostID: "host-toggle", Fingerprint: identity.Fingerprint(key), DisplayName: "Mac",
		OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: digestOf("relay"), At: now,
	}); err != nil {
		t.Fatal(err)
	}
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
		if err := s.EnrollStandaloneHost(ctx, store.StandaloneHostEnrollment{
			HostID: hostID, Fingerprint: identity.Fingerprint(key), DisplayName: hostID,
			OSFamily: "macos", HybridPublicKey: key, RelayCredentialHash: digestOf("relay-" + hostID), At: now,
		}); err != nil {
			t.Fatal(err)
		}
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
