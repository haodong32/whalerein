package store_test

import (
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestObjectTransportRejectsHTTPRootDirChangeWithRetainedObjects proves the
// access-http destination (the configured root_dir) is part of the durable
// binding exactly like an S3 destination: changing it while reserved, ready or
// pending-cleanup ciphertext exists is refused instead of silently orphaning
// the old root's files. A drained or fresh node may still move the root.
func TestObjectTransportRejectsHTTPRootDirChangeWithRetainedObjects(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	const (
		oldRoot = "/var/lib/whalerein/payloads-old"
		newRoot = "/var/lib/whalerein/payloads-new"
		object  = "0123456789abcdef0123456789abcdef"
	)

	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, oldRoot); err != nil {
		t.Fatalf("adopt http root: %v", err)
	}
	binding, err := data.ObjectTransport(ctx)
	if err != nil || !binding.Found || binding.Backend != store.ObjectBackendHTTP || binding.Destination != oldRoot {
		t.Fatalf("initial binding = %#v, err=%v", binding, err)
	}

	digest := make([]byte, 32)
	limits := store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	}
	admission, err := data.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: object, NodeID: "access", OwnerID: "access", HostID: "host-1",
		Purpose: "PAYLOAD_PURPOSE_REQUEST", Length: 16, ReservedBytes: 16,
		Digest: digest, ExpiresAt: now.Add(time.Hour),
	}, limits)
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve access-http object = %#v, err=%v", admission, err)
	}
	stored, err := data.GetPayload(ctx, object)
	if err != nil || stored.Backend != store.ObjectBackendHTTP || stored.Destination != "" {
		t.Fatalf("stored access-http object = %#v, err=%v", stored, err)
	}

	// A restart on the same root with retained objects is accepted.
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, oldRoot); err != nil {
		t.Fatalf("same http root with retained object: %v", err)
	}
	// Changing the root with a reserved object must fail closed.
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, newRoot); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("HTTP root_dir change with a reserved retained object = %v, want ErrObjectBackendMismatch", err)
	}
	// The refused change must not have rewritten the binding.
	if binding, err := data.ObjectTransport(ctx); err != nil || binding.Backend != store.ObjectBackendHTTP || binding.Destination != oldRoot {
		t.Fatalf("binding after refused root change = %#v, err=%v", binding, err)
	}
	// Switching backends while the HTTP object is retained is still refused.
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, "bucket|endpoint|relay"); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("backend switch with retained HTTP object = %v, want ErrObjectBackendMismatch", err)
	}

	// A ready object is retained too.
	readyAt := time.Now().UTC()
	if _, err := data.ConfirmPayloadReady(ctx, object, 16, digest, readyAt); err != nil {
		t.Fatalf("confirm ready: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, newRoot); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("HTTP root_dir change with a ready retained object = %v, want ErrObjectBackendMismatch", err)
	}

	// Expiry alone keeps the row and its charge in pending cleanup.
	if _, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{
		Backend: store.ObjectBackendHTTP, OwnerID: "access",
	}, now.Add(2*time.Hour), 10); err != nil {
		t.Fatalf("expire: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, newRoot); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("HTTP root_dir change with pending-cleanup objects = %v, want ErrObjectBackendMismatch", err)
	}

	// Only a confirmed delete drains the binding, after which the root may move.
	if _, err := data.MarkPayloadDeleted(ctx, object, now.Add(2*time.Hour)); err != nil {
		t.Fatalf("mark deleted: %v", err)
	}
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, newRoot); err != nil {
		t.Fatalf("drained HTTP root change after delete: %v", err)
	}
	if binding, err := data.ObjectTransport(ctx); err != nil || binding.Destination != newRoot {
		t.Fatalf("binding after drained root change = %#v, err=%v", binding, err)
	}
}

// TestObjectTransportHTTPRootFirstBindAndNoRetainedSwitch keeps the existing
// first-bind and zero-retained contract: a fresh node binds any root, and a
// node with only tombstones may change root or backend.
func TestObjectTransportHTTPRootFirstBindAndNoRetainedSwitch(t *testing.T) {
	data, ctx := openSQLite(t)
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/whalerein/root-a"); err != nil {
		t.Fatalf("first bind: %v", err)
	}
	// With no retained rows at all a root move is accepted.
	if err := data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/var/lib/whalerein/root-b"); err != nil {
		t.Fatalf("no-retained root change: %v", err)
	}
	// And a drained node may also switch backend.
	if err := data.BindObjectTransport(ctx, store.ObjectBackendS3, "bucket|endpoint|relay"); err != nil {
		t.Fatalf("no-retained backend change: %v", err)
	}
}
