package store_test

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A retained outcome written before binding proof existed can never be
// confirmed (missing protocol version and public key). Observing it returns
// ErrConflict, which must stay a per-row result: one unverifiable legacy row
// may not abort the whole pairing retention pass and wedge every later row.
func TestLegacyUnverifiableOutcomeDoesNotWedgeRetentionCleanup(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)

	raw, err := sql.Open("sqlite", db.SQLitePath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()

	hash := bytes.Repeat([]byte{0x21}, 32)
	digest := bytes.Repeat([]byte{0x22}, 32)
	if _, err := raw.ExecContext(ctx, `INSERT INTO pairing_tokens (token_hash, host_id, expires_at, created_at, updated_at)
		VALUES (?1, 'host-legacy', ?2, ?2, ?2)`, hash, now.Add(-time.Hour).UnixMilli()); err != nil {
		t.Fatal(err)
	}
	if _, err := raw.ExecContext(ctx, `INSERT INTO pairing_operations
		(claim_id, token_hash, host_id, device_id, hello_hash, hello_response, expires_at)
		VALUES ('claim-legacy', ?1, 'host-legacy', 'device-legacy', ?2, X'00', ?3)`,
		hash, digest, now.Add(-time.Hour).UnixMilli()); err != nil {
		t.Fatal(err)
	}
	if _, err := raw.ExecContext(ctx, `INSERT INTO pairing_outcomes
		(claim_id, token_hash, host_id, device_id, finish_hash, grant_generation, auth_hash, commit_request_id)
		VALUES ('claim-legacy', ?1, 'host-legacy', 'device-legacy', ?2, 1, ?3, 'request-legacy')`,
		hash, digest, digest); err != nil {
		t.Fatal(err)
	}
	if _, err := raw.ExecContext(ctx, `INSERT INTO requests
		(request_id, host_id, device_id, kind, status, request_body, result_body, expires_at)
		VALUES ('request-legacy', 'host-legacy', 'device-legacy', 5, 'succeeded', X'0102', X'0304', ?1)`,
		now.Add(-time.Minute).UnixMilli()); err != nil {
		t.Fatal(err)
	}

	if _, err := s.DeleteExpiredPairingTokens(ctx, now); err != nil {
		t.Fatalf("pairing retention wedged by unverifiable legacy outcome: %v", err)
	}
	if _, err := s.PairingOperation(ctx, "claim-legacy"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("expired operation after retention = %v, want ErrNotFound", err)
	}
	if _, err := s.ClearExpiredBodies(ctx, now); err != nil {
		t.Fatalf("request body cleanup wedged by unverifiable legacy outcome: %v", err)
	}
	var requestBody, resultBody, cleared int
	if err := raw.QueryRowContext(ctx, `SELECT length(request_body), length(result_body), bodies_cleared FROM requests WHERE request_id='request-legacy'`).
		Scan(&requestBody, &resultBody, &cleared); err != nil {
		t.Fatal(err)
	}
	if requestBody != 0 || resultBody != 0 || cleared != 1 {
		t.Fatalf("expired request bodies = %d/%d cleared=%d, want 0/0/1", requestBody, resultBody, cleared)
	}
	// Skipping observation must not fabricate a confirmation for the row.
	var confirmed, verified int
	if err := raw.QueryRowContext(ctx, `SELECT host_confirmed, host_confirmation_verified FROM pairing_outcomes WHERE claim_id='claim-legacy'`).
		Scan(&confirmed, &verified); err != nil {
		t.Fatal(err)
	}
	if confirmed != 0 || verified != 0 {
		t.Fatalf("unverifiable outcome flags = confirmed:%d verified:%d, want 0/0", confirmed, verified)
	}
}
