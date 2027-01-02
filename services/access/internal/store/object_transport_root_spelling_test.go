package store_test

import (
	"context"
	"database/sql"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

func reserveTransportPayload(t *testing.T, data *store.Store, ctx context.Context, now time.Time, reservation store.PayloadReservation) {
	t.Helper()
	if reservation.ObjectID == "" {
		reservation.ObjectID = "0123456789abcdef0123456789abcdef"
	}
	if reservation.NodeID == "" {
		reservation.NodeID, reservation.OwnerID = "access", "access"
	}
	if reservation.HostID == "" {
		reservation.HostID = "host-1"
	}
	if reservation.Purpose == "" {
		reservation.Purpose = "PAYLOAD_PURPOSE_REQUEST"
	}
	if reservation.Length == 0 {
		reservation.Length, reservation.ReservedBytes = 16, 16
	}
	if reservation.Digest == nil {
		reservation.Digest = make([]byte, 32)
	}
	if reservation.ExpiresAt.IsZero() {
		reservation.ExpiresAt = now.Add(time.Hour)
	}
	limits := store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	}
	if admission, err := data.ReservePayload(ctx, reservation, limits); err != nil || admission.Reason != "" {
		t.Fatalf("reserve retained object = %#v, err=%v", admission, err)
	}
}

// TestObjectTransportHTTPRootEquivalentSpellingAcceptedWithRetainedObjects
// proves the access-http destination comparison and persisted value use the
// canonical cleaned directory, the same cleanup the payload service applies to
// its file paths. Trailing slashes or redundant separators that name the same
// root_dir are accepted while objects are retained; a different directory, a
// backend switch or an S3 destination still fails closed.
func TestObjectTransportHTTPRootEquivalentSpellingAcceptedWithRetainedObjects(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	const oldRoot = "/var/lib/whalerein/payloads"
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, oldRoot); err != nil {
		t.Fatalf("adopt http root: %v", err)
	}
	reserveTransportPayload(t, data, ctx, now, store.PayloadReservation{})

	for _, equivalent := range []string{oldRoot + "/", "/var/lib/whalerein/payloads//./", "/var/lib/whalerein/./payloads/"} {
		if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, equivalent); err != nil {
			t.Fatalf("equivalent root_dir spelling %q rejected with retained object: %v", equivalent, err)
		}
		binding, err := data.ObjectTransport(ctx)
		if err != nil || binding.Backend != store.ObjectBackendHTTP || binding.Destination != oldRoot {
			t.Fatalf("binding after spelling %q = %#v, err=%v; want cleaned %q", equivalent, binding, err, oldRoot)
		}
	}
	// A genuinely different directory is still refused and does not rewrite
	// the binding.
	for _, different := range []string{
		"/var/lib/whalerein/payloads-new",
		"/var/lib/whalerein/payloads/../other",
		"/var/lib/whalerein",
	} {
		if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, different); !errors.Is(err, store.ErrObjectBackendMismatch) {
			t.Fatalf("different root_dir %q with retained object = %v, want ErrObjectBackendMismatch", different, err)
		}
	}
	if binding, err := data.ObjectTransport(ctx); err != nil || binding.Backend != store.ObjectBackendHTTP || binding.Destination != oldRoot {
		t.Fatalf("binding after refused changes = %#v, err=%v", binding, err)
	}
	// A backend switch remains rejected while the HTTP object is retained.
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, "bucket|endpoint|relay"); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("backend switch with retained HTTP object = %v, want ErrObjectBackendMismatch", err)
	}
}

// TestObjectTransportHTTPLegacyRawDestinationComparedCleaned covers a database
// written before the HTTP destination was canonicalized: the stored binding
// keeps its raw trailing-slash spelling, yet a restart on the same directory
// without the slash must be accepted and the binding then canonicalized.
func TestObjectTransportHTTPLegacyRawDestinationComparedCleaned(t *testing.T) {
	data, info := storetest.NewSQLite(t)
	ctx := context.Background()
	raw, err := sql.Open("sqlite", "file:"+info.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	for _, statement := range []string{
		`INSERT INTO app_settings(key,value) VALUES ('object.backend','access-http')`,
		`INSERT INTO app_settings(key,value) VALUES ('object.destination','/var/lib/whalerein/payloads/')`,
	} {
		if _, err := raw.ExecContext(ctx, statement); err != nil {
			_ = raw.Close()
			t.Fatalf("seed legacy binding: %v", err)
		}
	}
	if err := raw.Close(); err != nil {
		t.Fatalf("close raw sqlite: %v", err)
	}
	now := time.Now().UTC()
	reserveTransportPayload(t, data, ctx, now, store.PayloadReservation{})
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/whalerein/payloads"); err != nil {
		t.Fatalf("same directory as legacy raw binding rejected: %v", err)
	}
	binding, err := data.ObjectTransport(ctx)
	if err != nil || binding.Destination != "/var/lib/whalerein/payloads" {
		t.Fatalf("binding = %#v, err=%v; want canonical cleaned destination", binding, err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/whalerein/payloads-other/"); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("different root_dir after canonicalization = %v, want ErrObjectBackendMismatch", err)
	}
}

// TestObjectTransportS3DestinationStaysExact keeps S3 destination comparison
// literal: the joined bucket|endpoint|relay string is not a filesystem path and
// must not be filepath-cleaned, so a trailing-slash variant is still a change.
func TestObjectTransportS3DestinationStaysExact(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	const destination = "bucket|endpoint|relay"
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, destination); err != nil {
		t.Fatalf("adopt s3 destination: %v", err)
	}
	reserveTransportPayload(t, data, ctx, now, store.PayloadReservation{
		Backend: store.ObjectBackendS3, UploadID: "upload-1",
		UploadKey: "relay/object", Destination: destination,
	})
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, destination); err != nil {
		t.Fatalf("exact S3 destination with retained object: %v", err)
	}
	for _, different := range []string{destination + "/", "bucket|endpoint/|relay", "bucket|endpoint|relay-v2"} {
		if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, different); !errors.Is(err, store.ErrObjectBackendMismatch) {
			t.Fatalf("S3 destination %q with retained object = %v, want ErrObjectBackendMismatch", different, err)
		}
	}
	binding, err := data.ObjectTransport(ctx)
	if err != nil || binding.Backend != store.ObjectBackendS3 || binding.Destination != destination {
		t.Fatalf("binding = %#v, err=%v; want exact unchanged S3 destination", binding, err)
	}
}
