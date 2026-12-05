package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestAttachmentPartUsesOwnerScopeInBothModes is the representative shared
// fixture for a non-conversation attachment. Both backends admit one bounded
// part under the owning Host/Device scope, return the opaque owner, and apply
// the same local bounds; nothing in this path opens a Watch, creates a
// conversation queue entry or publishes a required notice.
func TestAttachmentPartUsesOwnerScopeInBothModes(t *testing.T) {
	for _, mode := range []BackendMode{BackendAccessHTTP, BackendS3} {
		t.Run(string(mode), func(t *testing.T) {
			service, authority, metadata := newBackendService(t, &fakeBackend{mode: mode})
			metadata.grant = testGrant()
			authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

			request := validReserveRequest()
			request.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART
			request.PartID = "attachment-part-1"
			request.CiphertextBytes = 4
			if mode == BackendS3 {
				request.PartIntents = []PartIntent{{Number: 1, Bytes: 4, MD5: partMD5(7)}}
			}
			reservation, err := service.Reserve(context.Background(), request)
			if err != nil {
				t.Fatal(err)
			}
			if reservation.OwnerNodeID != "owner-1" || reservation.ExpiresAtUnixMs == 0 {
				t.Fatalf("reservation = %+v", reservation)
			}
			if mode == BackendAccessHTTP && reservation.UploadPath == "" {
				t.Fatal("http attachment reservation has no upload path")
			}
			if mode == BackendS3 && (reservation.UploadPath != "" || len(reservation.Parts) != 1) {
				t.Fatalf("s3 attachment reservation = %+v", reservation)
			}

			// A foreign owner path is denied before any storage work.
			foreign := request
			foreign.OwnerNode = "another-owner"
			if _, err := service.Reserve(context.Background(), foreign); !errors.Is(err, ErrWrongOwner) {
				t.Fatalf("foreign owner = %v", err)
			}
			// A part without its opaque occurrence identity is invalid.
			missing := request
			missing.PartID = ""
			if _, err := service.Reserve(context.Background(), missing); !errors.Is(err, ErrInvalid) {
				t.Fatalf("missing part id = %v", err)
			}
			// The host quota bound still applies to attachment parts.
			metadata.grant = store.AdmissionGrant{}
			if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrForbidden) {
				t.Fatalf("inactive grant = %v", err)
			}
		})
	}
}

// TestAttachmentPartExpiryUsesParentDeadline proves retention is the resource
// deadline, not a longer local default.
func TestAttachmentPartExpiryUsesParentDeadline(t *testing.T) {
	service, _, metadata := newBackendService(t, &fakeBackend{mode: BackendS3})
	metadata.grant = testGrant()
	request := validReserveRequest()
	request.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART
	request.PartID = "attachment-part-1"
	request.PartIntents = []PartIntent{{Number: 1, Bytes: 4, MD5: partMD5(1)}}
	request.ExpiresAtUnixMs = testNow.Add(30 * time.Second).UnixMilli()
	reservation, err := service.Reserve(context.Background(), request)
	if err != nil {
		t.Fatal(err)
	}
	if reservation.ExpiresAtUnixMs != request.ExpiresAtUnixMs {
		t.Fatalf("expiry = %d, want parent deadline %d", reservation.ExpiresAtUnixMs, request.ExpiresAtUnixMs)
	}
}

// attachmentPartObjectFixture stores one reserved attachment part whose App
// session belongs to the Host that reserved it, not to the reading CLI Device.
func attachmentPartObjectFixture(metadata *fakeStore, payloads *fakePayloads) store.PayloadObject {
	object := testObject()
	object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
	object.PartID = "part-1"
	object.RequestID = ""
	metadata.objects[object.ObjectID] = object
	payloads.object = payload.Object{
		ObjectID: object.ObjectID, OwnerID: object.OwnerID, Length: object.Length,
		Digest: object.Digest, ExpiresAt: object.ExpiresAt,
		Purpose: object.Purpose, PartID: object.PartID,
	}
	return object
}

// TestAttachmentPartDeviceReadAllowsEmptySession covers the CLI relay-object
// GET: the Host reserved the part under its login session, but the Device
// bearer resolved by Access is not session scoped.
func TestAttachmentPartDeviceReadAllowsEmptySession(t *testing.T) {
	service, authority, metadata, payloads := newTestService(t, true)
	metadata.grant = testGrant()
	object := attachmentPartObjectFixture(metadata, payloads)
	authority.identity = auth.Identity{DeviceID: "device-1"}

	result, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	})
	if err != nil {
		t.Fatalf("attachment-part bearer read: %v", err)
	}
	_ = result.Body.Close()
	if len(payloads.opened) != 1 {
		t.Fatalf("attachment-part read opened %d objects, want 1", len(payloads.opened))
	}
}

// TestNonAttachmentDeviceReadRequiresMatchingSession keeps every other purpose
// strict even when the Device and Host match.
func TestNonAttachmentDeviceReadRequiresMatchingSession(t *testing.T) {
	service, authority, metadata, payloads := newTestService(t, true)
	metadata.grant = testGrant()
	object := testObject()
	object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT.String()
	object.PartID = ""
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1"}

	if _, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	}); !errors.Is(err, ErrForbidden) {
		t.Fatalf("non-attachment session mismatch = %v, want forbidden", err)
	}
	if len(payloads.opened) != 0 {
		t.Fatal("session mismatch released attachment bytes")
	}
}

// TestAttachmentPartDeviceReadStillRequiresLiveGrant proves the attachment
// exception never bypasses device/host/grant scope.
func TestAttachmentPartDeviceReadStillRequiresLiveGrant(t *testing.T) {
	service, authority, metadata, payloads := newTestService(t, true)
	metadata.grant = testGrant()
	object := attachmentPartObjectFixture(metadata, payloads)
	authority.identity = auth.Identity{DeviceID: "device-1"}
	request := ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	}

	metadata.grant = testGrant()
	metadata.grant.Active = false
	if _, err := service.Fetch(context.Background(), request); !errors.Is(err, ErrForbidden) {
		t.Fatalf("inactive grant = %v, want forbidden", err)
	}

	metadata.grant = testGrant()
	metadata.grant.RevocationGeneration++
	if _, err := service.Fetch(context.Background(), request); !errors.Is(err, ErrForbidden) {
		t.Fatalf("revoked grant revision = %v, want forbidden", err)
	}

	metadata.grant = testGrant()
	authority.identity = auth.Identity{DeviceID: "device-2"}
	if _, err := service.Fetch(context.Background(), request); !errors.Is(err, ErrForbidden) {
		t.Fatalf("foreign device = %v, want forbidden", err)
	}

	metadata.grant = testGrant()
	authority.identity = auth.Identity{DeviceID: "device-1"}
	authority.authorizeErr = auth.ErrForbidden
	if _, err := service.Fetch(context.Background(), request); !errors.Is(err, ErrForbidden) {
		t.Fatalf("host authorization denial = %v, want forbidden", err)
	}

	if len(payloads.opened) != 0 {
		t.Fatal("denied attachment-part read released bytes")
	}
}
