package relay

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

func scopedAttachmentObject(scope string, generation int64) store.PayloadObject {
	object := testObject()
	object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
	object.PartID = "part-1"
	object.AppSession = ""
	object.AttachmentScope = scope
	object.AttachmentFenceGeneration = generation
	return object
}

func fenceRequest(scope string) FenceRequest {
	return FenceRequest{
		RelayVersion:   Epoch,
		HostID:         "host-1",
		Scope:          scope,
		SignedAtUnixMs: testNow.UnixMilli(),
		Signature:      []byte("signed"),
	}
}

// TestAttachmentFenceRevokesScopedObjects proves a Host fence makes older
// attachment objects unreadable (fetch and verify) without touching unrelated
// scopes or objects reserved after the fence. Same-scope cleanup DELETE is
// covered by TestAttachmentFenceAllowsCleanupDelete.
func TestAttachmentFenceRevokesScopedObjects(t *testing.T) {
	backend := &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	service, authority, metadata := newBackendService(t, backend)
	metadata.grant = testGrant()
	object := scopedAttachmentObject("session-a", 0)
	unrelated := scopedAttachmentObject("session-b", 0)
	unrelated.ObjectID = "fedcba9876543210fedcba9876543210"
	metadata.objects[object.ObjectID] = object
	metadata.objects[unrelated.ObjectID] = unrelated

	read := func(candidate store.PayloadObject) error {
		result, err := service.Fetch(context.Background(), ObjectRequest{
			ObjectID: candidate.ObjectID, RelayVersion: Epoch,
			SignedAtUnixMs: testNow.UnixMilli(), Signature: []byte("signed"),
		})
		if err == nil {
			_ = result.Body.Close()
		}
		return err
	}
	if err := read(object); err != nil {
		t.Fatalf("fetch before fence = %v", err)
	}
	if err := service.Verify(context.Background(), verifyRequest(object)); err != nil {
		t.Fatalf("verify before fence = %v", err)
	}

	if err := service.Fence(context.Background(), fenceRequest("session-a")); err != nil {
		t.Fatalf("fence = %v", err)
	}
	if len(authority.purposes) == 0 || authority.purposes[len(authority.purposes)-1] != auth.RelayAuthFence {
		t.Fatalf("fence purposes = %v", authority.purposes)
	}
	if fields := authority.fields[len(authority.fields)-1]; fields.HostID != "host-1" || fields.AttachmentScope != "session-a" {
		t.Fatalf("fence signed fields = %+v", fields)
	}

	for _, tc := range []struct {
		name   string
		verify func() error
	}{
		{"fetch", func() error { return read(object) }},
		{"verify", func() error { return service.Verify(context.Background(), verifyRequest(object)) }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := tc.verify(); !errors.Is(err, ErrForbidden) {
				t.Fatalf("%s after fence = %v, want ErrForbidden", tc.name, err)
			}
		})
	}

	// A different Host conversation scope is unaffected.
	if err := read(unrelated); err != nil {
		t.Fatalf("unrelated scope fetch = %v", err)
	}

	// An object reserved after the fence records the new generation and stays
	// readable: the Host deliberately republished it.
	metadata.objects[object.ObjectID] = scopedAttachmentObject("session-a", 1)
	if err := read(object); err != nil {
		t.Fatalf("post-fence object fetch = %v", err)
	}
}

// newRealAttachmentFenceService builds the relay service over the real SQLite
// store and local payload backend so cleanup tests prove the object state
// transition, not only an injected backend call count.
func newRealAttachmentFenceService(t *testing.T) (*Service, *store.Store) {
	t.Helper()
	ctx := context.Background()
	db, _ := storetest.NewSQLite(t)
	if _, err := db.EnsureHost(ctx, "host-1"); err != nil {
		t.Fatal(err)
	}
	if err := db.CreatePairedDevice(ctx, "host-1", "device-1", "fp", []byte("auth-device-1"), time.Now().UTC()); err != nil {
		t.Fatal(err)
	}
	storage, err := payload.New(payload.Dependencies{Store: db, Config: payload.Config{
		Enabled: true, RootDir: t.TempDir(), NodeID: "node-1",
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4, FreeSpaceReserveBytes: 1,
		Retention: time.Hour, CleanupInterval: time.Minute, CleanupBatch: 10,
		UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
	}})
	if err != nil {
		t.Fatal(err)
	}
	service, err := New(Dependencies{
		Auth: &fakeAuth{}, Store: db, Payloads: storage,
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: time.Hour,
			UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, db
}

// reserveScopedAttachment reserves one attachment under scope and, when
// makeReady is true, uploads and finishes it. The returned request is the
// Host-authorized DELETE/GET envelope for that object.
func reserveScopedAttachment(t *testing.T, service *Service, scope string, makeReady bool) ObjectRequest {
	t.Helper()
	ctx := context.Background()
	body := []byte("ciphertext-body")
	digest := sha256.Sum256(body)
	signedAt := time.Now().UnixMilli()
	reservation, err := service.Reserve(ctx, ReserveRequest{
		RelayVersion: Epoch, HostID: "host-1", DeviceID: "device-1",
		ChannelID:       "channel-1",
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART,
		PartID:          "part-1",
		AttachmentScope: scope,
		CiphertextBytes: uint64(len(body)), SHA256: digest[:],
		ExpiresAtUnixMs: time.Now().Add(5 * time.Minute).UnixMilli(),
		SignedAtUnixMs:  signedAt, Signature: []byte("signed"),
	})
	if err != nil {
		t.Fatalf("reserve attachment: %v", err)
	}
	request := ObjectRequest{
		ObjectID: reservation.ObjectID, RelayVersion: Epoch,
		SignedAtUnixMs: signedAt, Signature: []byte("signed"),
	}
	if !makeReady {
		return request
	}
	target, err := service.PrepareUpload(ctx, UploadRequest{
		ObjectRequest: request, ContentLength: int64(len(body)), HasContentLength: true,
	})
	if err != nil {
		t.Fatalf("prepare attachment upload: %v", err)
	}
	if err := service.Upload(ctx, target, bytes.NewReader(body)); err != nil {
		t.Fatalf("upload attachment: %v", err)
	}
	if _, err := service.Finish(ctx, FinishRequest{
		ObjectRequest: request, CiphertextBytes: uint64(len(body)), SHA256: digest[:],
	}); err != nil {
		t.Fatalf("finish attachment: %v", err)
	}
	return request
}

// TestAttachmentFenceAllowsCleanupDelete proves a same-scope DELETE still
// releases a reserved or ready attachment object after the Host fenced its
// conversation scope, while fetch and verify remain forbidden. The fence
// protects reads/verification, not cleanup: no object contents are returned and
// the same Host authority, expiry tolerance and backend checks still apply.
func TestAttachmentFenceAllowsCleanupDelete(t *testing.T) {
	for _, tc := range []struct {
		name      string
		makeReady bool
	}{
		{name: "reserved", makeReady: false},
		{name: "ready", makeReady: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			service, db := newRealAttachmentFenceService(t)
			const scope = "session-a"
			request := reserveScopedAttachment(t, service, scope, tc.makeReady)
			if err := service.Fence(ctx, FenceRequest{
				RelayVersion: Epoch, HostID: "host-1", Scope: scope,
				SignedAtUnixMs: time.Now().UnixMilli(), Signature: []byte("signed"),
			}); err != nil {
				t.Fatalf("fence: %v", err)
			}
			// The fence still rejects read and verify operations on this object.
			if _, err := service.Fetch(ctx, request); !errors.Is(err, ErrForbidden) {
				t.Fatalf("fetch after fence = %v, want ErrForbidden", err)
			}
			if err := service.Verify(ctx, request); !errors.Is(err, ErrForbidden) {
				t.Fatalf("verify after fence = %v, want ErrForbidden", err)
			}
			// Cleanup DELETE remains available and releases the reservation/ready
			// object so cleanup, not the retention timer, reclaims it.
			deleted, err := service.Delete(ctx, request)
			if err != nil {
				t.Fatalf("delete after fence = %v, want success", err)
			}
			if !deleted.Cancelled {
				t.Fatal("delete after fence did not cancel a live object")
			}
			stored, err := db.GetPayload(ctx, request.ObjectID)
			if err != nil {
				t.Fatalf("read deleted attachment: %v", err)
			}
			if stored.State != store.PayloadExpired {
				t.Fatalf("state after delete = %q, want %q", stored.State, store.PayloadExpired)
			}
			// A repeated same-scope delete stays idempotent.
			deleted, err = service.Delete(ctx, request)
			if err != nil || deleted.Cancelled {
				t.Fatalf("repeated delete after fence = %+v err=%v, want idempotent no-op", deleted, err)
			}
		})
	}
}

// TestAttachmentFenceAllowsReservationAfterFence proves a new reservation reads
// the current generation rather than zero, so it is not immediately fenced.
func TestAttachmentFenceAllowsReservationAfterFence(t *testing.T) {
	service, _, metadata, payloads := newTestService(t, true)
	metadata.grant = testGrant()
	if err := service.Fence(context.Background(), fenceRequest("session-a")); err != nil {
		t.Fatal(err)
	}
	request := validReserveRequest()
	request.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART
	request.PartID = "part-1"
	request.AttachmentScope = "session-a"
	if _, err := service.Reserve(context.Background(), request); err != nil {
		t.Fatalf("reserve after fence = %v", err)
	}
	if len(payloads.reserved) != 1 {
		t.Fatal("reserve was not admitted")
	}
	input := payloads.reserved[0]
	if input.AttachmentScope != "session-a" || input.AttachmentFenceGeneration != 1 {
		t.Fatalf("reserved scope/generation = %q/%d, want session-a/1", input.AttachmentScope, input.AttachmentFenceGeneration)
	}
}

// TestAttachmentFenceRejectsBadRequests proves the fence route validates its
// scope and requires a Host relay signature before writing a generation.
func TestAttachmentFenceRejectsBadRequests(t *testing.T) {
	service, authority, _, payloads := newTestService(t, true)

	unsigned := fenceRequest("session-a")
	unsigned.Signature = nil
	if err := service.Fence(context.Background(), unsigned); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unsigned fence = %v, want ErrUnauthorized", err)
	}

	authority.proofErr = auth.ErrUnauthorized
	if err := service.Fence(context.Background(), fenceRequest("session-a")); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("bad signature fence = %v, want ErrUnauthorized", err)
	}
	authority.proofErr = nil

	for _, tc := range []struct {
		name   string
		mutate func(*FenceRequest)
	}{
		{"empty scope", func(r *FenceRequest) { r.Scope = "" }},
		{"separator scope", func(r *FenceRequest) { r.Scope = "a|b" }},
		{"control scope", func(r *FenceRequest) { r.Scope = "a\nb" }},
		{"long scope", func(r *FenceRequest) { r.Scope = strings.Repeat("s", 257) }},
		{"bad host", func(r *FenceRequest) { r.HostID = "" }},
		{"bad epoch", func(r *FenceRequest) { r.RelayVersion = 5 }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := fenceRequest("session-a")
			tc.mutate(&request)
			if err := service.Fence(context.Background(), request); !errors.Is(err, ErrInvalid) && !errors.Is(err, ErrEpoch) {
				t.Fatalf("fence = %v", err)
			}
		})
	}

	// A non-attachment reservation cannot carry an attachment scope.
	request := validReserveRequest()
	request.AttachmentScope = "session-a"
	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrInvalid) {
		t.Fatalf("scoped non-attachment reserve = %v, want ErrInvalid", err)
	}
	if len(payloads.reserved) != 0 {
		t.Fatal("invalid scoped reservation reached storage")
	}

	// A disabled directory keeps the route but refuses the operation.
	disabled, err := New(Dependencies{Config: Config{Enabled: false}})
	if err != nil {
		t.Fatal(err)
	}
	if err := disabled.Fence(context.Background(), fenceRequest("session-a")); !errors.Is(err, ErrDisabled) {
		t.Fatalf("disabled fence = %v, want ErrDisabled", err)
	}
}

var _ = time.Second
