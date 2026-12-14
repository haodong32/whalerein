package store_test

import (
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestObjectTransportBindingRetainsModeAndDestination proves the deployment
// mode is durable and cannot be reinterpreted while object state exists.
func TestObjectTransportBindingRetainsModeAndDestination(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	if binding, err := data.ObjectTransport(ctx); err != nil || binding.Found {
		t.Fatalf("fresh binding = %#v, %v", binding, err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/payloads"); err != nil {
		t.Fatalf("adopt http: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/payloads"); err != nil {
		t.Fatalf("idempotent http: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, "bucket|endpoint|relay"); err != nil {
		t.Fatalf("drained mode change: %v", err)
	}
	binding, err := data.ObjectTransport(ctx)
	if err != nil || !binding.Found || binding.Backend != store.ObjectBackendS3 || binding.Destination != "bucket|endpoint|relay" {
		t.Fatalf("binding = %#v, %v", binding, err)
	}

	digest := make([]byte, 32)
	reservation := store.PayloadReservation{
		ObjectID: "0123456789abcdef0123456789abcdef", NodeID: "node", OwnerID: "node",
		HostID: "host", Purpose: "PAYLOAD_PURPOSE_REQUEST", Length: 5, ReservedBytes: 5,
		Digest: digest, ExpiresAt: now.Add(time.Hour), Backend: store.ObjectBackendS3,
		UploadID: "upload-1", UploadKey: "relay/object", Destination: "bucket|endpoint|relay",
	}
	limits := store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	}
	admission, err := data.ReservePayload(ctx, reservation, limits)
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve = %#v, %v", admission, err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/payloads"); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("live mode change error = %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, "other|endpoint|relay"); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("live destination change error = %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, "bucket|endpoint|relay"); err != nil {
		t.Fatalf("same binding with retained object: %v", err)
	}

	// Expiry alone keeps the charge; only a confirmed delete drains it.
	if _, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, OwnerID: "node", Destination: "bucket|endpoint|relay"}, now.Add(2*time.Hour), 10); err != nil {
		t.Fatalf("expire: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/payloads"); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("pending-cleanup change error = %v", err)
	}
	if _, err := data.MarkPayloadDeleted(ctx, reservation.ObjectID, now.Add(2*time.Hour)); err != nil {
		t.Fatalf("mark deleted: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/payloads"); err != nil {
		t.Fatalf("drained mode change after delete: %v", err)
	}
}

// TestObjectTransportRejectsUnknownBackend keeps a typo from reaching startup.
func TestObjectTransportRejectsUnknownBackend(t *testing.T) {
	data, ctx := openSQLite(t)
	if err := data.BindObjectTransport(ctx, "s4", "x"); err == nil {
		t.Fatal("unknown backend accepted")
	}
}
