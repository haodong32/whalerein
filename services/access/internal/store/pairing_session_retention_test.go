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

// Retention cleanup removes expired pairing operations and tokens, but a
// pairing_device_sessions row is the only durable record binding a claim to the
// App session and Device key that created it. Deleting it would turn a known
// expired operation (terminal) into an unknown 404, so cleanup must keep the
// row and the status read must keep returning terminal.
func TestPairingRetentionKeepsKnownDeviceSessionOperationTerminal(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-session-retention", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-session-retention", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-retention", now)
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{7}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, _ := boundCloudOperation(t, s, hash, workspace, host, device, "1", "claim-retention", session.ID, generationFenceAuthority, now)

	// Expire only the pairing_session binding; the real clock cannot be moved.
	raw, err := sql.Open("sqlite", db.SQLitePath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.ExecContext(ctx, `UPDATE pairing_device_sessions SET expires_at = 0 WHERE claim_id = ?1`, op.ClaimID); err != nil {
		t.Fatal(err)
	}

	cutoff := now.Add(2 * time.Hour)
	if _, err := s.DeleteExpiredPairingTokens(ctx, cutoff); err != nil {
		t.Fatalf("pairing retention: %v", err)
	}

	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	outcome, err := s.DeviceSessionPairingOutcome(scoped, session, host, op.ClaimID)
	if err != nil || outcome.State != "terminal" || outcome.GrantID != "" {
		t.Fatalf("known expired pairing = %+v err=%v, want terminal", outcome, err)
	}
	if _, err := s.DeviceSessionPairingOutcome(scoped, session, host, "claim-unknown"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("unknown pairing = err=%v, want ErrNotFound", err)
	}
	// The same pass still drained the expired operation row.
	if _, err := s.PairingOperation(ctx, op.ClaimID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("expired operation after retention = err=%v, want ErrNotFound", err)
	}
}
