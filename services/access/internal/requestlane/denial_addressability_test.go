package requestlane

import (
	"context"
	"strings"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// A command frame whose body decodes but whose request identity is missing or
// outside the opaque-id contract is still an addressable denial: the transport
// correlation carries the submission's request identity (the same identity the
// pre-decode refusal paths use), so the Device must receive the documented
// status=rejected receipt instead of waiting for a receipt that never arrives.
// WIRE: "A denial returns status=rejected"; the pre-decode paths already answer
// on the correlation.
func TestSubmitRejectsInvalidBodyIdentityOnItsCorrelation(t *testing.T) {
	for _, tc := range []struct {
		name      string
		requestID string
	}{
		{"missing request id", ""},
		{"opaque-id separator", "bad|request"},
		{"overlong request id", strings.Repeat("r", 129)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			authn := &fakeAuth{}
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			service := newService(t, authn, reqs, nil, pub)
			command := validCommand()
			command.RequestId = tc.requestID
			message := commandMessage(t, testDevice, command)
			message.Correlation = testReq
			service.Submit(context.Background(), message)

			if reqs.submits != 0 {
				t.Fatalf("invalid body identity reached the request store: submits = %d", reqs.submits)
			}
			if len(pub.receipts) != 1 {
				t.Fatalf("receipts = %+v, want one rejected receipt for correlation %q", pub.receipts, testReq)
			}
			receipt := pub.receipts[0]
			if receipt.GetRequestId() != testReq || receipt.GetStatus() != whalereinv1.OnlineStatus_rejected ||
				receipt.GetErrorCode() != whalereinv1.ErrorCode_invalid_argument {
				t.Fatalf("receipt = %+v, want rejected invalid_argument for correlation %q", receipt, testReq)
			}
		})
	}
}

// When neither the body identity nor the transport correlation is addressable,
// nothing can receive a receipt, so the frame is dropped without admission.
func TestSubmitDropsAnUnaaddressableInvalidBodyIdentity(t *testing.T) {
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	service := newService(t, &fakeAuth{}, reqs, nil, pub)
	command := validCommand()
	command.RequestId = ""
	message := commandMessage(t, testDevice, command)
	service.Submit(context.Background(), message)

	if reqs.submits != 0 {
		t.Fatalf("unaaddressable frame reached the request store: submits = %d", reqs.submits)
	}
	if len(pub.receipts) != 0 || len(pub.receiptErrors) != 0 {
		t.Fatalf("published a receipt with no addressable identity: receipts=%+v errors=%v", pub.receipts, pub.receiptErrors)
	}
}

// A valid decoded body identity still wins over the transport correlation for
// the rejection receipt, so the frame is answered on the identity it named.
func TestSubmitPrefersAValidBodyIdentityOverItsCorrelation(t *testing.T) {
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	service := newService(t, &fakeAuth{}, reqs, nil, pub)
	command := validCommand()
	command.CommandId = "invalid|cid"
	message := commandMessage(t, testDevice, command)
	message.Correlation = "other-correlation"
	service.Submit(context.Background(), message)

	if reqs.submits != 0 {
		t.Fatalf("invalid command identity reached the request store: submits = %d", reqs.submits)
	}
	if len(pub.receipts) != 1 || pub.receipts[0].GetRequestId() != testReq ||
		pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected ||
		pub.receipts[0].GetErrorCode() != whalereinv1.ErrorCode_invalid_argument {
		t.Fatalf("receipts = %+v, want rejected invalid_argument for body identity %q", pub.receipts, testReq)
	}
}
