package requestlane

import (
	"context"
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/requests"
)

// A rejected submission is only the stable answer for an authority or input
// denial. A request that expired or whose referenced ciphertext is gone has a
// documented retryable/typed receipt status (409 conflict or expired, 404 not
// found) and must not be turned into a generic rejected receipt, which Core
// maps to terminal forbidden/reauth guidance. Only infrastructure failures are
// 503 and retried.
func TestSubmitMapsStableRequestFailuresToReceiptStatuses(t *testing.T) {
	for _, tc := range []struct {
		name          string
		failure       error
		wantErrCode   uint32
		wantRejection bool
		wantErrorCode whalereinv1.ErrorCode
	}{
		{"expired request or reference", requests.ErrExpired, ReplyConflict, false, whalereinv1.ErrorCode_error_code_unspecified},
		{"missing referenced object", requests.ErrNotFound, ReplyNotFound, false, whalereinv1.ErrorCode_error_code_unspecified},
		{"conflicting request identity", requests.ErrConflict, ReplyConflict, false, whalereinv1.ErrorCode_error_code_unspecified},
		{"same command id with a different payload digest", requests.ErrDigestMismatch, ReplyConflict, false, whalereinv1.ErrorCode_error_code_unspecified},
		{"temporary unavailability", requests.ErrUnavailable, ReplyUnavailable, false, whalereinv1.ErrorCode_error_code_unspecified},
		{"forbidden scope", requests.ErrForbidden, 0, true, whalereinv1.ErrorCode_forbidden},
		{"invalid reference or input", requests.ErrInvalidRequest, 0, true, whalereinv1.ErrorCode_invalid_argument},
		{"unsupported application protocol version", requests.ErrProtocolVersion, 0, true, whalereinv1.ErrorCode_protocol_version_incompatible},
		{"forwarded request exceeds the transport budget", requests.ErrRequestTooLarge, 0, true, whalereinv1.ErrorCode_payload_too_large},
		{"unclassified infrastructure failure", errors.New("db down"), ReplyUnavailable, false, whalereinv1.ErrorCode_error_code_unspecified},
	} {
		t.Run(tc.name, func(t *testing.T) {
			reqs := &fakeRequests{err: tc.failure}
			pub := &fakePublisher{}
			lane := newService(t, &fakeAuth{}, reqs, nil, pub)
			lane.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
			if reqs.submits != 1 {
				t.Fatalf("submits = %d, want 1", reqs.submits)
			}
			if tc.wantRejection {
				if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
					t.Fatalf("rejection receipts = %+v, want one rejected receipt", pub.receipts)
				}
				if pub.receipts[0].GetRequestId() != testReq {
					t.Fatalf("rejection receipt identity = %q, want %q",
						pub.receipts[0].GetRequestId(), testReq)
				}
				if len(pub.receiptErrors) != 0 {
					t.Fatalf("rejection also published receipt errors: %v", pub.receiptErrors)
				}
				if got := pub.receipts[0].GetErrorCode(); got != tc.wantErrorCode {
					t.Fatalf("rejection error_code = %v, want %v", got, tc.wantErrorCode)
				}
				return
			}
			if len(pub.receipts) != 0 {
				t.Fatalf("stable failure published a rejected receipt: %+v", pub.receipts)
			}
			if len(pub.receiptErrors) != 1 || pub.receiptErrors[0] != tc.wantErrCode {
				t.Fatalf("receipt errors = %v, want [%d]", pub.receiptErrors, tc.wantErrCode)
			}
		})
	}
}
