package store

import (
	"context"
	"errors"
	"testing"
	"time"
)

func insertTestPayload(t *testing.T, db *Store, objectID, hostID, deviceID, state string, expiresAt time.Time) {
	t.Helper()
	if _, err := db.db.Exec(context.Background(), `INSERT INTO temporary_ciphertext_objects
		(object_id, node_id, owner_id, host_id, device_id, purpose, state,
		 reserved_bytes, length_bytes, digest, expires_at, created_at, updated_at)
		VALUES ($1, 'node-1', 'owner-1', $2, $3, 'PAYLOAD_PURPOSE_RESULT', $4,
			4, 4, X'00', $5, $6, $6)`,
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
