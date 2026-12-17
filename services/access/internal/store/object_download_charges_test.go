package store

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
)

func insertTestPayload(t *testing.T, db *Store, objectID, hostID, deviceID, state string, expiresAt time.Time) {
	t.Helper()
	if _, err := db.db.Exec(context.Background(), `INSERT INTO temporary_ciphertext_objects
		(object_id, node_id, owner_id, host_id, device_id, purpose, state,
		 reserved_bytes, length_bytes, digest, expires_at, created_at, updated_at)
		VALUES (?1, 'node-1', 'owner-1', ?2, ?3, 'PAYLOAD_PURPOSE_RESULT', ?4,
			4, 4, X'00', ?5, ?6, ?6)`,
		objectID, hostID, deviceID, state, expiresAt, time.Now().UTC()); err != nil {
		t.Fatal(err)
	}
}

func TestChargeObjectDownloadIsIdempotentInsideTheTTL(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	expires := now.Add(10 * time.Minute)

	inserted, err := db.ChargeObjectDownload(ctx, "object-1", "device-1", now, expires)
	if err != nil || !inserted {
		t.Fatalf("first charge = %v, %v", inserted, err)
	}
	// A repeated plan inside the TTL must not charge the same download twice.
	inserted, err = db.ChargeObjectDownload(ctx, "object-1", "device-1", now.Add(time.Minute), now.Add(11*time.Minute))
	if err != nil || inserted {
		t.Fatalf("repeated charge = %v, %v", inserted, err)
	}
	// A second recipient has its own charge row.
	inserted, err = db.ChargeObjectDownload(ctx, "object-1", "device-2", now, expires)
	if err != nil || !inserted {
		t.Fatalf("second device charge = %v, %v", inserted, err)
	}

	var rows int
	if err := db.db.QueryRow(ctx, `SELECT COUNT(*) FROM object_download_charges`).Scan(&rows); err != nil || rows != 2 {
		t.Fatalf("rows = %d, %v", rows, err)
	}

	// An expired row may be replaced, which charges again and refreshes its
	// expiry instead of leaving stale state behind.
	later := now.Add(11 * time.Minute)
	inserted, err = db.ChargeObjectDownload(ctx, "object-1", "device-1", later, later.Add(10*time.Minute))
	if err != nil || !inserted {
		t.Fatalf("expired replacement = %v, %v", inserted, err)
	}
	var stored int64
	if err := db.db.QueryRow(ctx,
		`SELECT expires_at FROM object_download_charges WHERE object_id='object-1' AND device_id='device-1'`).Scan(&stored); err != nil {
		t.Fatal(err)
	}
	if stored != later.Add(10*time.Minute).UnixMilli() {
		t.Fatalf("expires_at = %d", stored)
	}
	if rows := func() int {
		var count int
		if err := db.db.QueryRow(ctx, `SELECT COUNT(*) FROM object_download_charges`).Scan(&count); err != nil {
			t.Fatal(err)
		}
		return count
	}(); rows != 2 {
		t.Fatalf("rows after replacement = %d", rows)
	}
}

func TestChargeObjectDownloadRejectsMalformedInput(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC()
	for _, tc := range []struct {
		name      string
		objectID  string
		expiresAt time.Time
	}{
		{"empty object", "", now.Add(time.Minute)},
		{"zero expiry", "object-1", time.Time{}},
		{"expired expiry", "object-1", now.Add(-time.Second)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := db.ChargeObjectDownload(ctx, tc.objectID, "device-1", now, tc.expiresAt); err == nil {
				t.Fatal("malformed charge was accepted")
			}
		})
	}
	var nilStore *Store
	if _, err := nilStore.ChargeObjectDownload(ctx, "object-1", "device-1", now, now.Add(time.Minute)); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil store err = %v", err)
	}
	if _, err := nilStore.CountActiveWorkspaceObjects(ctx, "workspace-1", now); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil store count err = %v", err)
	}
	if count, err := nilStore.PruneObjectDownloadCharges(ctx, now); count != 0 || !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil store prune = %d, %v", count, err)
	}
}

func TestCountActiveWorkspaceObjectsTracksReservationLifecycle(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	seedWorkspaceGrant(t, db, "host-1", "device-1", "workspace-1", false)
	now := time.Now().UTC().Truncate(time.Millisecond)

	insertTestPayload(t, db, "object-1", "host-1", "device-1", PayloadReserved, now.Add(time.Hour))
	insertTestPayload(t, db, "object-2", "host-1", "device-1", PayloadReserved, now.Add(-time.Minute))
	insertTestPayload(t, db, "object-3", "host-2", "device-9", PayloadReserved, now.Add(time.Hour))

	count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now)
	if err != nil || count != 1 {
		t.Fatalf("count = %d, %v", count, err)
	}
	if count, err := db.CountActiveWorkspaceObjects(ctx, "", now); err != nil || count != 0 {
		t.Fatalf("empty workspace count = %d, %v", count, err)
	}

	// Finish releases the reservation slot; a later reservation can take it.
	if _, err := db.db.Exec(ctx, `UPDATE temporary_ciphertext_objects SET state='ready' WHERE object_id='object-1'`); err != nil {
		t.Fatal(err)
	}
	if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 0 {
		t.Fatalf("count after finish = %d, %v", count, err)
	}
	// Cancel is the other terminal release.
	if _, err := db.db.Exec(ctx, `UPDATE temporary_ciphertext_objects SET state='expired' WHERE object_id='object-1'`); err != nil {
		t.Fatal(err)
	}
	if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 0 {
		t.Fatalf("count after cancel = %d, %v", count, err)
	}
}

// seedSessionOnlyWorkspace creates a migrated Host that is authorized only by
// a live managed Device session: a ready enrollment exists, but no local grant
// row does.
func seedSessionOnlyWorkspace(t *testing.T, db *Store, workspace, host, device string) (time.Time, DeviceSession) {
	t.Helper()
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	if _, err := db.EnsureHost(ctx, host); err != nil {
		t.Fatal(err)
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
		 host_pq_public_key, relay_credential_hash, operation_id, state)
		VALUES (?1, ?2, '1', 1, X'', X'', X'', ?3, 'enrollment_ready')`,
		host, workspace, "op-"+host); err != nil {
		t.Fatal(err)
	}
	session := DeviceSession{
		ID: "session-" + device, WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Minute),
	}
	if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatal(err)
	}
	return now, session
}

// reserveSessionOnlyObject writes one session-authorized attachment reservation:
// grant fields (1,0,0), empty app_session_id, and a legacy omitted enrollment
// generation. New relay reservations also record the admission grant's
// enrollment generation; the legacy shape must keep counting for the initial
// managed enrollment.
func reserveSessionOnlyObject(t *testing.T, db *Store, ctx context.Context, now time.Time, objectID, host, device string) {
	t.Helper()
	length := int64(10)
	gen, rev, devRev := int64(1), int64(0), int64(0)
	admission, err := db.ReservePayload(ctx, PayloadReservation{
		ObjectID: objectID, NodeID: "node-1", OwnerID: "node-1", HostID: host, DeviceID: device,
		Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1", MessageID: "message-" + objectID,
		Length: length, ReservedBytes: length, Digest: bytes.Repeat([]byte{7}, 32),
		ExpiresAt:       now.Add(time.Hour),
		GrantGeneration: &gen, RevocationGeneration: &rev, DeviceRevocationGeneration: &devRev,
		AttachmentScope: "conversation-1",
	}, PayloadLimits{
		MaxObjectBytes: 1024, MaxHostBytes: 1024, MaxNodeBytes: 1024,
		MaxObjects: 8, MaxActiveUploads: 8,
	})
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve %s = %+v, err=%v", objectID, admission, err)
	}
}

func TestCountActiveWorkspaceObjectsIncludesSessionOnlyReservations(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now, session := seedSessionOnlyWorkspace(t, db, "workspace-1", "session-host", "session-device")
	seedWorkspaceGrant(t, db, "grant-host", "grant-device", "workspace-1", false)
	insertTestPayload(t, db, "grant-object", "grant-host", "grant-device", PayloadReserved, now.Add(time.Hour))
	reserveSessionOnlyObject(t, db, ctx, now, "session-object", "session-host", "session-device")

	if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 2 {
		t.Fatalf("count = %d, err=%v, want 2 (grant + session reservation)", count, err)
	}
	// A second live session for the same Device must not double-count the same
	// session-only object.
	second := session
	second.ID = "session-second"
	second.CredentialHash = bytes.Repeat([]byte{10}, 32)
	if err := db.AdmitDeviceSession(ctx, second, now); err != nil {
		t.Fatal(err)
	}
	if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 2 {
		t.Fatalf("count with two live sessions = %d, err=%v, want 2", count, err)
	}
	// Cancel releases the session-only reservation slot.
	if _, err := db.db.Exec(ctx, `UPDATE temporary_ciphertext_objects SET state='expired' WHERE object_id='session-object'`); err != nil {
		t.Fatal(err)
	}
	if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 1 {
		t.Fatalf("count after session object cancel = %d, err=%v, want 1", count, err)
	}
	// Finish releases the grant-based reservation slot.
	if _, err := db.db.Exec(ctx, `UPDATE temporary_ciphertext_objects SET state='ready' WHERE object_id='grant-object'`); err != nil {
		t.Fatal(err)
	}
	if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 0 {
		t.Fatalf("count after grant object finish = %d, err=%v, want 0", count, err)
	}
}

func TestCountActiveWorkspaceObjectsReleasesSessionObjectOnExpiryOrSessionLoss(t *testing.T) {
	for _, tc := range []struct {
		name   string
		expire func(t *testing.T, db *Store, ctx context.Context, now time.Time, session DeviceSession)
	}{
		{
			name: "object expired",
			expire: func(t *testing.T, db *Store, ctx context.Context, now time.Time, _ DeviceSession) {
				if _, err := db.db.Exec(ctx, `UPDATE temporary_ciphertext_objects SET expires_at=?2 WHERE object_id=?1`,
					"session-object", now.Add(-time.Second)); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "session expired",
			expire: func(t *testing.T, db *Store, ctx context.Context, now time.Time, session DeviceSession) {
				if _, err := db.db.Exec(ctx, `UPDATE device_sessions SET expires_at=?2 WHERE session_id=?1`,
					session.ID, now.Add(-time.Second)); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "session revoked",
			expire: func(t *testing.T, db *Store, ctx context.Context, _ time.Time, session DeviceSession) {
				if err := db.RevokeDeviceSession(ctx, session.ID, session.Revision+1); err != nil {
					t.Fatal(err)
				}
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			db := openWorkspaceStore(t)
			ctx := context.Background()
			now, session := seedSessionOnlyWorkspace(t, db, "workspace-1", "session-host", "session-device")
			reserveSessionOnlyObject(t, db, ctx, now, "session-object", "session-host", "session-device")
			if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 1 {
				t.Fatalf("initial count = %d, err=%v, want 1", count, err)
			}
			tc.expire(t, db, ctx, now, session)
			if count, err := db.CountActiveWorkspaceObjects(ctx, "workspace-1", now); err != nil || count != 0 {
				t.Fatalf("count after %s = %d, err=%v, want 0", tc.name, count, err)
			}
		})
	}
}

const insertTestChargeSQL = `INSERT INTO object_download_charges (object_id, device_id, expires_at) VALUES (?1, ?2, ?3)`

func insertTestCharge(t *testing.T, db *Store, objectID, deviceID string, expiresAt time.Time) {
	t.Helper()
	if _, err := db.db.Exec(context.Background(), insertTestChargeSQL, objectID, deviceID, expiresAt); err != nil {
		t.Fatal(err)
	}
}

func TestPruneObjectDownloadChargesDeletesOnlyExpiredRows(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)

	if count, err := db.PruneObjectDownloadCharges(ctx, now); count != 0 || err != nil {
		t.Fatalf("empty store prune = %d, %v", count, err)
	}

	insertTestCharge(t, db, "object-expired", "device-1", now.Add(-time.Minute))
	insertTestCharge(t, db, "object-boundary", "device-1", now)
	insertTestCharge(t, db, "object-live", "device-1", now.Add(time.Minute))

	// The cutoff is inclusive: the row expiring exactly at now is removed,
	// while a row with any remaining TTL still suppresses a new charge.
	count, err := db.PruneObjectDownloadCharges(ctx, now)
	if err != nil || count != 2 {
		t.Fatalf("prune = %d, %v", count, err)
	}
	var stored string
	if err := db.db.QueryRow(ctx, `SELECT object_id FROM object_download_charges`).Scan(&stored); err != nil {
		t.Fatal(err)
	}
	if stored != "object-live" {
		t.Fatalf("surviving charge = %q", stored)
	}

	// The same cutoff is a no-op: idempotent for a retried cleanup tick.
	count, err = db.PruneObjectDownloadCharges(ctx, now)
	if err != nil || count != 0 {
		t.Fatalf("second prune = %d, %v", count, err)
	}
	if err := db.db.QueryRow(ctx, `SELECT object_id FROM object_download_charges`).Scan(&stored); err != nil || stored != "object-live" {
		t.Fatalf("surviving charge after replay = %q, %v", stored, err)
	}
}

func TestPruneObjectDownloadChargesDeletesOneBoundedBatch(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)

	tx, err := db.db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for index := 0; index < ObjectDownloadChargePruneBatch+1; index++ {
		if _, err := tx.Exec(ctx, insertTestChargeSQL, fmt.Sprintf("object-%04d", index), "device-1", now.Add(-time.Minute)); err != nil {
			t.Fatal(err)
		}
	}
	if err := tx.Commit(ctx); err != nil {
		t.Fatal(err)
	}

	count, err := db.PruneObjectDownloadCharges(ctx, now)
	if err != nil || count != ObjectDownloadChargePruneBatch {
		t.Fatalf("first prune = %d, %v", count, err)
	}
	count, err = db.PruneObjectDownloadCharges(ctx, now)
	if err != nil || count != 1 {
		t.Fatalf("second prune = %d, %v", count, err)
	}
	if count, err := db.PruneObjectDownloadCharges(ctx, now); err != nil || count != 0 {
		t.Fatalf("drained prune = %d, %v", count, err)
	}
}

func TestPruneObjectDownloadChargesPropagatesStorageFailure(t *testing.T) {
	db := &fakeDB{t: t, execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
		return pgconn.CommandTag{}, errStoreUnit
	}}
	count, err := newStore(db).PruneObjectDownloadCharges(context.Background(), time.Now())
	if count != 0 || !errors.Is(err, errStoreUnit) {
		t.Fatalf("prune = %d, %v", count, err)
	}
}
