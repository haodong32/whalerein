package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/access/internal/auth"
	"github.com/whalerein/whalerein/access/internal/store"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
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
