package httpapi

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/relay"
	"google.golang.org/protobuf/encoding/protojson"
)

const relayTestObjectID = "0123456789abcdef0123456789abcdef"

// fakeRelay records the decoded policy input and returns canned outcomes so the
// HTTP tests exercise only routing, decoding, headers and error mapping.
type fakeRelay struct {
	reservation  relay.Reservation
	reserveErr   error
	target       relay.UploadTarget
	prepareErr   error
	uploadErr    error
	object       relay.Object
	finishErr    error
	fetchResult  relay.FetchResult
	fetchErr     error
	verifyErr    error
	deleteResult relay.DeleteResult
	deleteErr    error
	fenceErr     error

	lastReserve relay.ReserveRequest
	lastUpload  relay.UploadRequest
	lastTarget  relay.UploadTarget
	uploadBody  []byte
	lastFinish  relay.FinishRequest
	lastFetch   relay.ObjectRequest
	lastVerify  relay.ObjectRequest
	lastDelete  relay.ObjectRequest
	lastFence   relay.FenceRequest
}

func (f *fakeRelay) Reserve(_ context.Context, request relay.ReserveRequest) (relay.Reservation, error) {
	f.lastReserve = request
	return f.reservation, f.reserveErr
}

func (f *fakeRelay) PrepareUpload(_ context.Context, request relay.UploadRequest) (relay.UploadTarget, error) {
	f.lastUpload = request
	return f.target, f.prepareErr
}

func (f *fakeRelay) Upload(_ context.Context, target relay.UploadTarget, body io.Reader) error {
	f.lastTarget = target
	if f.uploadErr != nil {
		return f.uploadErr
	}
	data, err := io.ReadAll(body)
	if err != nil {
		return err
	}
	f.uploadBody = data
	return nil
}

func (f *fakeRelay) Finish(_ context.Context, request relay.FinishRequest) (relay.Object, error) {
	f.lastFinish = request
	return f.object, f.finishErr
}

func (f *fakeRelay) Fetch(_ context.Context, request relay.ObjectRequest) (relay.FetchResult, error) {
	f.lastFetch = request
	return f.fetchResult, f.fetchErr
}

func (f *fakeRelay) Delete(_ context.Context, request relay.ObjectRequest) (relay.DeleteResult, error) {
	f.lastDelete = request
	return f.deleteResult, f.deleteErr
}

func (f *fakeRelay) Verify(_ context.Context, request relay.ObjectRequest) error {
	f.lastVerify = request
	return f.verifyErr
}

func (f *fakeRelay) Fence(_ context.Context, request relay.FenceRequest) error {
	f.lastFence = request
	return f.fenceErr
}

func newRelayFixture(t *testing.T) (*apiFixture, *fakeRelay) {
	t.Helper()
	f := newAPIFixture(t)
	fake := &fakeRelay{
		reservation: relay.Reservation{
			ObjectID: relayTestObjectID, OwnerNodeID: "node-1",
			UploadPath: "/v1/relay/objects/" + relayTestObjectID,
			MaxBytes:   4, ExpiresAtUnixMs: 2, UploadTimeoutMS: 30000,
		},
		target: relay.UploadTarget{
			Ref:    payload.Ref{ObjectID: relayTestObjectID, HostID: "h1", Purpose: "PAYLOAD_PURPOSE_RESULT"},
			Length: 4,
		},
		object: relay.Object{
			ObjectID: relayTestObjectID, OwnerNodeID: "node-1",
			Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
			CiphertextBytes: 4, SHA256: []byte("digest"), ExpiresAtUnixMs: 2,
		},
		deleteResult: relay.DeleteResult{Cancelled: true},
	}
	f.server.deps.Relay = fake
	return f, fake
}

func relayReserveBody(epoch uint32) []byte {
	body := &whalereinv1.RelayObjectReserveRequest{
		RelayVersion: epoch, HostId: "h1", DeviceId: "d1", SessionId: "s1",
		ChannelId:       "c1",
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		CiphertextBytes: 4, Sha256: []byte("digest"),
		ExpiresAtUnixMs: 2, SignedAtUnixMs: 1, Signature: []byte("signature"),
	}
	data, _ := protojson.Marshal(body)
	return data
}

func TestRelayReserveRouteDecodesAndReturnsReservation(t *testing.T) {
	f, fake := newRelayFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", relayReserveBody(relay.Epoch), nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var reservation whalereinv1.RelayObjectReservation
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &reservation); err != nil {
		t.Fatal(err)
	}
	if reservation.GetObjectId() != relayTestObjectID || reservation.GetUploadPath() != "/v1/relay/objects/"+relayTestObjectID ||
		reservation.GetOwnerNodeId() != "node-1" || reservation.GetMaxBytes() != 4 ||
		reservation.GetUploadTimeoutMs() != 30000 {
		t.Fatalf("reservation = %+v", &reservation)
	}
	got := fake.lastReserve
	if got.RelayVersion != relay.Epoch || got.HostID != "h1" || got.DeviceID != "d1" || got.SessionID != "s1" ||
		got.ChannelID != "c1" || got.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT ||
		got.CiphertextBytes != 4 || !bytes.Equal(got.SHA256, []byte("digest")) ||
		got.ExpiresAtUnixMs != 2 || got.SignedAtUnixMs != 1 || !bytes.Equal(got.Signature, []byte("signature")) {
		t.Fatalf("decoded request = %+v", got)
	}
}

func TestRelayReserveRoutePassesBearerAndOwnerHeader(t *testing.T) {
	f, fake := newRelayFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", relayReserveBody(relay.Epoch), map[string]string{
		"Authorization":      "Bearer device-token",
		RelayOwnerNodeHeader: "node-2",
	})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if fake.lastReserve.BearerToken != "device-token" || fake.lastReserve.OwnerNode != "node-2" {
		t.Fatalf("headers = %+v", fake.lastReserve)
	}
}

func TestRelayReserveEpochAndBodyErrors(t *testing.T) {
	f, _ := newRelayFixture(t)
	for name, tc := range map[string]struct {
		body   []byte
		status int
		code   whalereinv1.ErrorCode
	}{
		"wrong epoch":   {relayReserveBody(2), http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible},
		"missing epoch": {[]byte(`{"hostId":"h1"}`), http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible},
		"bad json":      {[]byte(`{`), http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument},
	} {
		t.Run(name, func(t *testing.T) {
			fake := f.server.deps.Relay.(*fakeRelay)
			if tc.status == http.StatusBadRequest && strings.Contains(name, "epoch") {
				fake.reserveErr = relay.ErrEpoch
			} else {
				fake.reserveErr = nil
			}
			recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", tc.body, nil)
			assertError(t, recorder, tc.status, tc.code)
		})
	}
}

func TestRelayUploadRequiresEpochAndStreamsExactBody(t *testing.T) {
	f, fake := newRelayFixture(t)
	path := "/v1/relay/objects/" + relayTestObjectID

	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPut, path, []byte("body"), nil)
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible)

	fake.prepareErr = relay.ErrEpoch
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPut, path, []byte("body"), map[string]string{RelayEpochHeader: "2"})
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible)
	fake.prepareErr = nil

	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPut, path, []byte("body"), map[string]string{
		RelayEpochHeader:         "6",
		RelayHostSignedAtHeader:  "1700000000000",
		RelayHostSignatureHeader: base64.RawURLEncoding.EncodeToString([]byte("sig")),
		RelayOwnerNodeHeader:     "",
	})
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if string(fake.uploadBody) != "body" || fake.lastTarget.Length != 4 {
		t.Fatalf("upload = %q target=%+v", fake.uploadBody, fake.lastTarget)
	}
	if fake.lastUpload.HasContentLength != true || fake.lastUpload.ContentLength != 4 {
		t.Fatalf("content length = %+v", fake.lastUpload)
	}
	if fake.lastUpload.SignedAtUnixMs != 1_700_000_000_000 || string(fake.lastUpload.Signature) != "sig" {
		t.Fatalf("host headers = %+v", fake.lastUpload)
	}
}

func TestRelayUploadCapsBodyAtReservedLength(t *testing.T) {
	f, fake := newRelayFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPut, "/v1/relay/objects/"+relayTestObjectID,
		[]byte("0123456789"), map[string]string{RelayEpochHeader: "6"})
	// The handler caps the stream at the reserved length plus one; the extra
	// byte is a conflict, never an internal error and never a complete upload.
	assertError(t, recorder, http.StatusConflict, whalereinv1.ErrorCode_conflict)
	if fake.uploadBody != nil {
		t.Fatalf("oversize body was accepted: %q", fake.uploadBody)
	}
}

func TestRelayUploadMissingContentLength(t *testing.T) {
	f, fake := newRelayFixture(t)
	req := httptest.NewRequest(http.MethodPut, "/v1/relay/objects/"+relayTestObjectID, bytes.NewReader(nil))
	req.ContentLength = -1
	req.Header.Set(RelayEpochHeader, "4")
	recorder := httptest.NewRecorder()
	f.server.PublicHandler().ServeHTTP(recorder, req)
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d", recorder.Code)
	}
	if fake.lastUpload.HasContentLength {
		t.Fatal("missing Content-Length was reported present")
	}
}

func TestRelayFinishRoute(t *testing.T) {
	f, fake := newRelayFixture(t)
	body, _ := protojson.Marshal(&whalereinv1.RelayObjectFinishRequest{
		RelayVersion: relay.Epoch, CiphertextBytes: 4, Sha256: []byte("digest"),
		SignedAtUnixMs: 1, Signature: []byte("signature"),
	})
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/finish", body, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var object whalereinv1.RelayObject
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &object); err != nil {
		t.Fatal(err)
	}
	if object.GetObjectId() != relayTestObjectID || object.GetCiphertextBytes() != 4 ||
		object.GetPurpose() != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT {
		t.Fatalf("object = %+v", &object)
	}
	if fake.lastFinish.ObjectID != relayTestObjectID || fake.lastFinish.RelayVersion != relay.Epoch ||
		fake.lastFinish.CiphertextBytes != 4 || !bytes.Equal(fake.lastFinish.SHA256, []byte("digest")) {
		t.Fatalf("finish request = %+v", fake.lastFinish)
	}

	fake.finishErr = relay.ErrEpoch
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/finish", []byte(`{"relayVersion":2}`), nil)
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible)
}

func TestRelayFetchStreamsExactCiphertextHeaders(t *testing.T) {
	f, fake := newRelayFixture(t)
	digest := []byte{1, 2, 3, 4}
	fake.fetchResult = relay.FetchResult{
		Body: io.NopCloser(strings.NewReader("body")), Length: 4,
		Digest: digest, ExpiresAtUnixMs: 1_700_000_000_000,
	}
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if recorder.Body.String() != "body" {
		t.Fatalf("body = %q", recorder.Body.String())
	}
	if recorder.Header().Get("Content-Length") != "4" {
		t.Fatalf("content length = %q", recorder.Header().Get("Content-Length"))
	}
	if recorder.Header().Get("Digest") != "sha-256="+base64.StdEncoding.EncodeToString(digest) {
		t.Fatalf("digest = %q", recorder.Header().Get("Digest"))
	}
	if recorder.Header().Get(ObjectExpiresHeader) != "1700000000000" {
		t.Fatalf("expires = %q", recorder.Header().Get(ObjectExpiresHeader))
	}
	if recorder.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("cache control = %q", recorder.Header().Get("Cache-Control"))
	}
}

func TestRelayFetchRequiresEpoch(t *testing.T) {
	f, _ := newRelayFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, nil)
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible)
}

func TestRelayVerifyRouteReturnsNoContentWithoutProviderDetails(t *testing.T) {
	f, fake := newRelayFixture(t)
	headers := map[string]string{
		RelayEpochHeader:         "6",
		RelayHostSignedAtHeader:  "1700000000000",
		RelayHostSignatureHeader: base64.RawURLEncoding.EncodeToString([]byte("signature")),
		RelayHostIDHeader:        "h1",
		RelayOwnerNodeHeader:     "node-1",
	}
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/verify", nil, headers)
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if recorder.Body.Len() != 0 {
		t.Fatalf("verify response carried provider detail: %q", recorder.Body.String())
	}
	if fake.lastVerify.ObjectID != relayTestObjectID ||
		fake.lastVerify.RelayVersion != relay.Epoch ||
		fake.lastVerify.SignedAtUnixMs != 1_700_000_000_000 ||
		string(fake.lastVerify.Signature) != "signature" ||
		fake.lastVerify.HostID != "h1" ||
		fake.lastVerify.OwnerNode != "node-1" {
		t.Fatalf("verify request = %+v", fake.lastVerify)
	}
	if got := recorder.Header().Get("Location"); got != "" {
		t.Fatalf("verify response exposed a location: %q", got)
	}

	// A missing provider object is the only absence status; the wire error
	// carries no object id, URL or provider text.
	fake.verifyErr = relay.ErrNotFound
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/verify", nil, headers)
	assertError(t, recorder, http.StatusNotFound, whalereinv1.ErrorCode_not_found)
	if strings.Contains(recorder.Body.String(), relayTestObjectID) || strings.Contains(recorder.Body.String(), "http") {
		t.Fatalf("not-found response leaked provider detail: %s", recorder.Body.String())
	}

	// Every object route requires the epoch header before authentication.
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/verify", nil, map[string]string{
			RelayHostSignedAtHeader:  "1700000000000",
			RelayHostSignatureHeader: base64.RawURLEncoding.EncodeToString([]byte("signature")),
		})
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible)
}

func TestRelayDeleteRoute(t *testing.T) {
	f, fake := newRelayFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodDelete,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var result whalereinv1.RelayObjectDeleteResult
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	if !result.GetCancelled() || fake.lastDelete.ObjectID != relayTestObjectID {
		t.Fatalf("delete = %+v", &result)
	}

	fake.deleteResult = relay.DeleteResult{Cancelled: false}
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodDelete,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d", recorder.Code)
	}
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	if result.GetCancelled() {
		t.Fatal("repeated delete reported a release")
	}
}

func TestRelayWrongOwnerHeaderAndReason(t *testing.T) {
	f, fake := newRelayFixture(t)
	fake.fetchErr = &relay.WrongOwnerError{Requested: "node-1", Authoritative: "node-2"}
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	assertError(t, recorder, http.StatusConflict, whalereinv1.ErrorCode_conflict)
	if recorder.Header().Get(RelayOwnerNodeHeader) != "node-2" {
		t.Fatalf("owner header = %q", recorder.Header().Get(RelayOwnerNodeHeader))
	}
	var response whalereinv1.ErrorResponse
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if response.GetReason() != "wrong_owner_path" {
		t.Fatalf("reason = %q", response.GetReason())
	}
}

func TestRelayObjectQuotaRefusalCarriesMeterAndResetTime(t *testing.T) {
	resetAt := time.Date(2030, 1, 2, 3, 4, 5, 0, time.UTC)
	cases := []struct {
		name string
		set  func(*fakeRelay)
		do   func(*apiFixture) *httptest.ResponseRecorder
	}{
		{
			name: "reserve",
			set:  func(f *fakeRelay) { f.reserveErr = &relay.ObjectQuotaError{ResetAt: resetAt} },
			do: func(f *apiFixture) *httptest.ResponseRecorder {
				return doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", relayReserveBody(relay.Epoch), nil)
			},
		},
		{
			name: "plan",
			set:  func(f *fakeRelay) { f.fetchErr = &relay.ObjectQuotaError{ResetAt: resetAt} },
			do: func(f *apiFixture) *httptest.ResponseRecorder {
				return doRequest(t, f.server.PublicHandler(), http.MethodGet,
					"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f, fake := newRelayFixture(t)
			tc.set(fake)
			recorder := tc.do(f)
			if recorder.Code != http.StatusTooManyRequests {
				t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
			}
			var response quotaExhaustedResponse
			if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
				t.Fatalf("body = %s: %v", recorder.Body.String(), err)
			}
			if response.Code != quotaExhaustedCode || response.Reason != quotaExhaustedCode ||
				response.Meter != "object" || response.ResetAt != "2030-01-02T03:04:05Z" {
				t.Fatalf("quota response = %+v", response)
			}
		})
	}
}

func TestRelayTrafficQuotaRefusalCarriesRelayMeterAndResetTime(t *testing.T) {
	resetAt := time.Date(2030, 1, 2, 3, 4, 5, 0, time.UTC)
	f, fake := newRelayFixture(t)
	fake.fetchErr = &relay.RelayQuotaError{ResetAt: resetAt}
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var response quotaExhaustedResponse
	if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatalf("body = %s: %v", recorder.Body.String(), err)
	}
	if response.Code != quotaExhaustedCode || response.Reason != quotaExhaustedCode ||
		response.Meter != "relay" || response.ResetAt != "2030-01-02T03:04:05Z" {
		t.Fatalf("quota response = %+v", response)
	}
}

func TestRelayErrorMappingAndDisabledCapability(t *testing.T) {
	cases := []struct {
		name   string
		err    error
		status int
		code   whalereinv1.ErrorCode
		reason string
	}{
		{"invalid", relay.ErrInvalid, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument, ""},
		{"unauthorized", relay.ErrUnauthorized, http.StatusUnauthorized, whalereinv1.ErrorCode_unauthorized, ""},
		{"forbidden", relay.ErrForbidden, http.StatusForbidden, whalereinv1.ErrorCode_forbidden, ""},
		{"not found", relay.ErrNotFound, http.StatusNotFound, whalereinv1.ErrorCode_not_found, ""},
		{"digest", relay.ErrDigestMismatch, http.StatusConflict, whalereinv1.ErrorCode_payload_digest_mismatch, ""},
		{"conflict", relay.ErrConflict, http.StatusConflict, whalereinv1.ErrorCode_conflict, ""},
		{"expired", relay.ErrExpired, http.StatusGone, whalereinv1.ErrorCode_expired, ""},
		{"too large", relay.ErrTooLarge, http.StatusRequestEntityTooLarge, whalereinv1.ErrorCode_payload_too_large, ""},
		{"quota", relay.ErrQuota, http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "quota_exceeded"},
		{"verify rate limited", relay.ErrRateLimited, http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "verify_rate_limited"},
		{"fence rate limited", relay.ErrFenceRateLimited, http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "fence_rate_limited"},
		{"pressure", relay.ErrPressure, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, "storage_pressure"},
		{"unavailable", relay.ErrUnavailable, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, ""},
		{"authority unavailable", errors.Join(relay.ErrUnavailable, &auth.AuthorityDenial{Reason: auth.ReasonAuthorityUnavailable, StatusCode: http.StatusServiceUnavailable}), http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, auth.ReasonAuthorityUnavailable},
		{"grant revoked", errors.Join(relay.ErrForbidden, &auth.AuthorityDenial{Reason: auth.ReasonGrantRevoked, StatusCode: http.StatusForbidden}), http.StatusForbidden, whalereinv1.ErrorCode_forbidden, auth.ReasonGrantRevoked},
		{"backend mismatch", relay.ErrBackendMismatch, http.StatusConflict, whalereinv1.ErrorCode_conflict, "backend_mismatch"},
		{"contract mismatch", relay.ErrContractMismatch, http.StatusConflict, whalereinv1.ErrorCode_conflict, "contract_mismatch"},
		{"provider unavailable", relay.ErrProviderUnavailable, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, "provider_unavailable"},
		{"pending verification", relay.ErrPendingVerification, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, "verification_pending"},
		{"too many in-flight", relay.ErrTooManyInflightObjects, http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "too_many_inflight_objects"},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			f, fake := newRelayFixture(t)
			fake.fetchErr = test.err
			recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet,
				"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
			assertError(t, recorder, test.status, test.code)
			if test.reason != "" {
				var response whalereinv1.ErrorResponse
				if err := protojson.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
					t.Fatal(err)
				}
				if response.GetReason() != test.reason {
					t.Fatalf("reason = %q, want %q", response.GetReason(), test.reason)
				}
			}
		})
	}

	// The default service keeps the routes but reports a missing capability.
	f := newAPIFixture(t)
	f.server.deps.Relay = nil
	server, err := New(Dependencies{
		Auth: f.auth, Pairing: f.pairing, Readiness: f.ready,
	})
	if err != nil {
		t.Fatal(err)
	}
	recorder := doRequest(t, server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	assertError(t, recorder, http.StatusNotImplemented, whalereinv1.ErrorCode_unsupported_capability)
}

func TestRelayErrorsDoNotEchoSecrets(t *testing.T) {
	f, fake := newRelayFixture(t)
	fake.fetchErr = errors.New("ciphertext=TOPSECRET token=SECRET_ABC_123")
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, map[string]string{RelayEpochHeader: "6"})
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("status = %d", recorder.Code)
	}
	if strings.Contains(recorder.Body.String(), "TOPSECRET") || strings.Contains(recorder.Body.String(), "SECRET_ABC_123") {
		t.Fatalf("error body leaked internal text: %s", recorder.Body.String())
	}
	var response whalereinv1.ErrorResponse
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if response.GetMessage() != "internal error" {
		t.Fatalf("message = %q", response.GetMessage())
	}
}

func TestRelayReserveRouteReturnsDirectPartPlan(t *testing.T) {
	f, fake := newRelayFixture(t)
	fake.reservation = relay.Reservation{
		ObjectID: relayTestObjectID, OwnerNodeID: "node-1",
		MaxBytes: 4, ExpiresAtUnixMs: 2, UploadTimeoutMS: 30000,
		UploadID: "upload-1",
		Parts: []relay.PartGrant{
			{Number: 1, Bytes: 4, MD5: bytes.Repeat([]byte{1}, 16), URL: "https://provider/part-1",
				Headers: map[string]string{"Content-MD5": "one"}, ExpiresAt: time.UnixMilli(1_700_000_000_000)},
		},
		PartExpiresAtUnixMs: 1_700_000_000_000,
	}
	body := &whalereinv1.RelayObjectReserveRequest{
		RelayVersion: relay.Epoch, HostId: "h1", DeviceId: "d1", SessionId: "s1", ChannelId: "c1",
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		CiphertextBytes: 4, Sha256: []byte("digest"), ExpiresAtUnixMs: 2, SignedAtUnixMs: 1,
		PartIntents: []*whalereinv1.RelayObjectPartIntent{
			{PartNumber: 1, PartBytes: 4, Md5: bytes.Repeat([]byte{1}, 16)},
		},
	}
	data, _ := protojson.Marshal(body)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", data, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var reservation whalereinv1.RelayObjectReservation
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &reservation); err != nil {
		t.Fatal(err)
	}
	if reservation.GetUploadPath() != "" || reservation.GetUploadId() != "upload-1" ||
		reservation.GetPartExpiresAtUnixMs() != 1_700_000_000_000 ||
		len(reservation.GetUploadParts()) != 1 ||
		reservation.GetUploadParts()[0].GetUrl() != "https://provider/part-1" ||
		reservation.GetUploadParts()[0].GetPartBytes() != 4 {
		t.Fatalf("reservation = %+v", &reservation)
	}
	if len(fake.lastReserve.PartIntents) != 1 || fake.lastReserve.PartIntents[0].Number != 1 ||
		fake.lastReserve.PartIntents[0].Bytes != 4 || len(fake.lastReserve.PartIntents[0].MD5) != 16 {
		t.Fatalf("decoded part intents = %+v", fake.lastReserve.PartIntents)
	}
}

func TestRelayFinishRoutePassesCompletedParts(t *testing.T) {
	f, fake := newRelayFixture(t)
	body, _ := protojson.Marshal(&whalereinv1.RelayObjectFinishRequest{
		RelayVersion: relay.Epoch, CiphertextBytes: 4, Sha256: []byte("digest"),
		SignedAtUnixMs: 1, Signature: []byte("signature"),
		CompletedParts: []*whalereinv1.RelayObjectPartResult{
			{PartNumber: 1, Etag: "etag-1", PartBytes: 4},
		},
	})
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/finish", body, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if len(fake.lastFinish.CompletedParts) != 1 || fake.lastFinish.CompletedParts[0] != (relay.PartResult{Number: 1, ETag: "etag-1", Bytes: 4}) {
		t.Fatalf("completed parts = %+v", fake.lastFinish.CompletedParts)
	}
}

func TestRelayFetchS3PlanJSONShape(t *testing.T) {
	f, fake := newRelayFixture(t)
	fake.fetchResult = relay.FetchResult{
		Mode:            relay.BackendS3,
		OwnerNodeID:     "node-1",
		Length:          4,
		Digest:          []byte{1, 2, 3, 4},
		ExpiresAtUnixMs: 1_700_000_000_000,
		Plan: &relay.DownloadPlan{
			URL:       "https://provider/object?signature=x",
			Headers:   map[string]string{"x-provider": "value", "a-first": "1"},
			ExpiresAt: time.UnixMilli(1_700_000_000_000),
			Length:    4,
			Digest:    []byte{1, 2, 3, 4},
		},
	}
	headers := map[string]string{RelayEpochHeader: "6"}
	first := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, headers)
	if first.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", first.Code, first.Body.String())
	}
	if got := first.Header().Get("Content-Type"); got != "application/json" {
		t.Fatalf("content type = %q", got)
	}
	if got := first.Header().Get(ObjectExpiresHeader); got != "1700000000000" {
		t.Fatalf("expires header = %q", got)
	}
	if first.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("cache control = %q", first.Header().Get("Cache-Control"))
	}
	var plan whalereinv1.RelayObjectDownloadPlan
	if err := protojson.Unmarshal(first.Body.Bytes(), &plan); err != nil {
		t.Fatal(err)
	}
	if plan.GetUrl() != "https://provider/object?signature=x" ||
		plan.GetExpiresAtUnixMs() != 1_700_000_000_000 || plan.GetCiphertextBytes() != 4 ||
		!bytes.Equal(plan.GetSha256(), []byte{1, 2, 3, 4}) || plan.GetOwnerNodeId() != "node-1" {
		t.Fatalf("plan = %+v", &plan)
	}
	// Header order is sorted, so the same plan renders byte-for-byte the same.
	if len(plan.GetHeaders()) != 2 || plan.GetHeaders()[0].GetName() != "a-first" {
		t.Fatalf("headers = %+v", plan.GetHeaders())
	}
	second := doRequest(t, f.server.PublicHandler(), http.MethodGet,
		"/v1/relay/objects/"+relayTestObjectID, nil, headers)
	if first.Body.String() != second.Body.String() {
		t.Fatalf("plan JSON is not deterministic: %s vs %s", first.Body.String(), second.Body.String())
	}
}

// TestRelayAttachmentFenceRoute proves the fence route decodes its JSON body,
// passes the signature through, and never echoes the new generation.
func TestRelayAttachmentFenceRoute(t *testing.T) {
	f, fake := newRelayFixture(t)
	body := []byte(`{"host_id":"h1","scope":"session-a","signed_at_unix_ms":1700000000000,"signature":"` +
		base64.RawURLEncoding.EncodeToString([]byte("signature")) + `"}`)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/attachments/fence", body, map[string]string{RelayEpochHeader: "6"})
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if recorder.Body.Len() != 0 {
		t.Fatalf("fence response carried a body: %q", recorder.Body.String())
	}
	if fake.lastFence.HostID != "h1" || fake.lastFence.Scope != "session-a" ||
		fake.lastFence.RelayVersion != relay.Epoch ||
		fake.lastFence.SignedAtUnixMs != 1_700_000_000_000 ||
		string(fake.lastFence.Signature) != "signature" {
		t.Fatalf("fence request = %+v", fake.lastFence)
	}

	fake.fenceErr = relay.ErrUnauthorized
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/attachments/fence", body, map[string]string{RelayEpochHeader: "6"})
	assertError(t, recorder, http.StatusUnauthorized, whalereinv1.ErrorCode_unauthorized)

	fake.fenceErr = relay.ErrForbidden
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/attachments/fence", body, map[string]string{RelayEpochHeader: "6"})
	assertError(t, recorder, http.StatusForbidden, whalereinv1.ErrorCode_forbidden)

	fake.fenceErr = relay.ErrFenceRateLimited
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/attachments/fence", body, map[string]string{RelayEpochHeader: "6"})
	assertError(t, recorder, http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited)

	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/attachments/fence", body, nil)
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_protocol_version_incompatible)

	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/attachments/fence", []byte(`not-json`), map[string]string{RelayEpochHeader: "6"})
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
}

// TestHTTPMetricsCarryRouteAndInboundTrace proves HTTP metrics are attributable
// to a bounded route pattern and that the inbound x-whalerein-trace-id header is
// reused instead of replaced.
func TestHTTPMetricsCarryRouteAndInboundTrace(t *testing.T) {
	f, _ := newRelayFixture(t)
	metrics := f.server.deps.Metrics
	headers := map[string]string{
		RelayEpochHeader:         "6",
		RelayHostSignedAtHeader:  "1700000000000",
		RelayHostSignatureHeader: base64.RawURLEncoding.EncodeToString([]byte("signature")),
		"x-whalerein-trace-id":   "inbound-trace-123",
	}
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost,
		"/v1/relay/objects/"+relayTestObjectID+"/verify", nil, headers)
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if got := recorder.Header().Get("X-Whalerein-Trace-Id"); got != "inbound-trace-123" {
		t.Fatalf("trace id = %q, want the inbound value", got)
	}
	route := "/v1/relay/objects/{object_id}/verify"
	if got := testutil.ToFloat64(metrics.HTTPRouteResponses.WithLabelValues(route, "2xx")); got != 1 {
		t.Fatalf("route 2xx responses = %v, want 1", got)
	}

	// An unknown path is still labelled with a bounded token, never the raw
	// caller-supplied path.
	doRequest(t, f.server.PublicHandler(), http.MethodGet, "/no/such/path", nil, nil)
	if got := testutil.ToFloat64(metrics.HTTPRouteResponses.WithLabelValues("unmatched", "4xx")); got != 1 {
		t.Fatalf("unmatched requests = %v, want 1", got)
	}
}

// TestRelayReserveCarriesAttachmentScopeHeader proves the reservation route
// forwards the bounded Host conversation scope for attachment parts. The proto
// message cannot carry the additive field, so the header is the transport.
func TestRelayReserveCarriesAttachmentScopeHeader(t *testing.T) {
	f, fake := newRelayFixture(t)
	body := &whalereinv1.RelayObjectReserveRequest{
		RelayVersion: relay.Epoch, HostId: "h1", DeviceId: "d1", SessionId: "s1",
		ChannelId:       "c1",
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART,
		PartId:          "part-1",
		CiphertextBytes: 4, Sha256: []byte("digest"),
		ExpiresAtUnixMs: 2, SignedAtUnixMs: 1, Signature: []byte("signature"),
	}
	data, err := protojson.Marshal(body)
	if err != nil {
		t.Fatal(err)
	}
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", data,
		map[string]string{RelayAttachmentScopeHeader: "session-a"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if fake.lastReserve.AttachmentScope != "session-a" {
		t.Fatalf("attachment scope = %q, want session-a", fake.lastReserve.AttachmentScope)
	}

	// An absent header stays empty instead of inventing a fenceable scope.
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", data, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if fake.lastReserve.AttachmentScope != "" {
		t.Fatalf("absent scope = %q, want empty", fake.lastReserve.AttachmentScope)
	}
}
