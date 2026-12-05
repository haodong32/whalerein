package relay

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/store"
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
// attachment objects unreadable without touching unrelated scopes or objects
// reserved after the fence.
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
		{"delete", func() error {
			_, err := service.Delete(context.Background(), ObjectRequest{
				ObjectID: object.ObjectID, RelayVersion: Epoch,
				SignedAtUnixMs: testNow.UnixMilli(), Signature: []byte("signed"),
			})
			return err
		}},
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
