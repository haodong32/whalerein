package standalone

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"errors"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

// enrollmentRawDB opens a second connection to the same node-local database so a
// test can install SQL fault injection (a failing trigger) around one statement
// of the production call. Access owns the schema; this only injects the storage
// failure the Persistence contract calls retryable (a busy or failing disk).
func enrollmentRawDB(t *testing.T, path string) *sql.DB {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+path+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = raw.Close() })
	return raw
}

// failingHostInsert installs (or removes) a trigger that aborts every hosts row
// write, simulating one transient storage failure of the enrollment Host write.
func failingHostInsert(t *testing.T, raw *sql.DB, install bool) {
	t.Helper()
	statement := `DROP TRIGGER IF EXISTS fail_host_enroll`
	if install {
		statement = `CREATE TRIGGER fail_host_enroll BEFORE INSERT ON hosts
			BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END`
	}
	if _, err := raw.ExecContext(context.Background(), statement); err != nil {
		t.Fatalf("fault injection: %v", err)
	}
}

// TestEnrollmentRetryAfterTransientHostWriteFailureKeepsTheCode is the
// retry-after-transient-failure journey for Standalone enrollment. The operator
// mints one single-use code; the Hub submits it, the node consumes the code and
// then the Host row write fails (a documented retryable busy/full-disk
// condition); the Hub retries the exact same submission. The retry must enroll
// the Host, because consuming the one-time code must commit together with the
// Host row that the code pays for.
func TestEnrollmentRetryAfterTransientHostWriteFailureKeepsTheCode(t *testing.T) {
	realStore, rawDB := storetest.NewSQLite(t)
	raw := enrollmentRawDB(t, rawDB.SQLitePath)
	now := time.Now().UTC()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	key := testfixture.PublicKey(public)
	fingerprint := identity.Fingerprint(key)
	service, err := NewEnrollment(EnrollmentDeps{
		Store: realStore, PublicURL: "https://access.example.com",
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	token, err := service.CreateToken(ctx, 1, time.Minute)
	if err != nil {
		t.Fatalf("create token: %v", err)
	}
	keyB64 := base64.StdEncoding.EncodeToString(key)
	signedAt := now.UnixMilli()
	message := EnrollMessage(service.AccessOrigin(), "host-atomic", fingerprint, keyB64, signedAt)
	request := EnrollRequest{
		Token: token.Token, HostID: "host-atomic", DisplayName: "Studio Mac", OSFamily: "macos",
		HybridPublicKey: keyB64, Fingerprint: fingerprint, SignedAtUnixMs: signedAt,
		Signature: base64.StdEncoding.EncodeToString(testfixture.Sign(private, message)),
	}

	failingHostInsert(t, raw, true)
	_, err = service.Enroll(ctx, "10.0.0.1", request)
	if err == nil {
		t.Fatal("the injected Host write failure was ignored")
	}
	// A transient storage failure must stay retryable for the Hub: a token-state
	// answer would be terminal (401/409/410) and abandon the code instead of
	// retrying the same submission.
	for _, terminal := range []error{ErrTokenInvalid, ErrTokenUsed, ErrTokenExpired} {
		if errors.Is(err, terminal) {
			t.Fatalf("transient Host write failure was classified as %v: %v", terminal, err)
		}
	}
	// The failed attempt must not leave a partially enrolled Host behind.
	if _, hostErr := realStore.StandaloneHostCredential(ctx, "host-atomic"); !errors.Is(hostErr, store.ErrNotFound) {
		t.Fatalf("failed enrollment left a Host row: %v", hostErr)
	}
	failingHostInsert(t, raw, false)

	response, err := service.Enroll(ctx, "10.0.0.1", request)
	if err != nil {
		t.Fatalf("retry after a transient Host write failure = %v, want success: the one-time code was spent before the Host row was written", err)
	}
	if response.HostID != "host-atomic" || response.RelayCredential == "" {
		t.Fatalf("retry response = %+v", response)
	}
	credential, err := realStore.StandaloneHostCredential(ctx, "host-atomic")
	if err != nil {
		t.Fatalf("read enrolled credential: %v", err)
	}
	relayHash := sha256.Sum256([]byte(response.RelayCredential))
	if credential.DisabledAt != nil || len(credential.RelayCredentialHash) != sha256.Size ||
		string(credential.RelayCredentialHash) != string(relayHash[:]) {
		t.Fatalf("credential = %+v", credential)
	}
}
