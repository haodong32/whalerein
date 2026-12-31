package httpapi

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"math"
	"net/http"
	"sort"
	"strconv"
	"strings"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/relay"
)

// Fixed relay directory headers from proto/v1/WIRE.md.
const (
	RelayEpochHeader         = "WhaleRein-Relay-Epoch"
	RelayHostSignedAtHeader  = "WhaleRein-Host-Signed-At-Unix-Ms"
	RelayHostSignatureHeader = "WhaleRein-Host-Signature"
	// RelayHostIDHeader is the optional self-declared Host identity on verify.
	// The object signature doesn't bind a host id, so this is the only way to
	// authenticate a request whose object row is entirely gone: without it the
	// response stays the uniform 401 instead of a 404 existence signal.
	RelayHostIDHeader = "WhaleRein-Host-Id"
	// RelayAttachmentScopeHeader carries the optional Host conversation scope
	// of an attachment reservation. The proto message predates the field, so the
	// value travels in a bounded header that the relay validates (at most 256
	// bytes and only for an attachment part).
	RelayAttachmentScopeHeader = "WhaleRein-Attachment-Scope"
	RelayOwnerNodeHeader       = "WhaleRein-Owner-Node"
	ObjectExpiresHeader        = "WhaleRein-Object-Expires-At-Unix-Ms"
)

// RelayService is the ciphertext directory boundary used by HTTP. Handlers
// stay thin: they decode the wire shape, pass the authenticated headers
// through, and stream at most the reserved length.
type RelayService interface {
	Reserve(ctx context.Context, request relay.ReserveRequest) (relay.Reservation, error)
	PrepareUpload(ctx context.Context, request relay.UploadRequest) (relay.UploadTarget, error)
	Upload(ctx context.Context, target relay.UploadTarget, body io.Reader) error
	Finish(ctx context.Context, request relay.FinishRequest) (relay.Object, error)
	Fetch(ctx context.Context, request relay.ObjectRequest) (relay.FetchResult, error)
	Verify(ctx context.Context, request relay.ObjectRequest) error
	Delete(ctx context.Context, request relay.ObjectRequest) (relay.DeleteResult, error)
	Fence(ctx context.Context, request relay.FenceRequest) error
}

// disabledRelay keeps every route present when the operator did not enable
// temporary storage, so a caller sees unsupported_capability instead of 404.
type disabledRelay struct{}

func (disabledRelay) Reserve(context.Context, relay.ReserveRequest) (relay.Reservation, error) {
	return relay.Reservation{}, relay.ErrDisabled
}

func (disabledRelay) PrepareUpload(context.Context, relay.UploadRequest) (relay.UploadTarget, error) {
	return relay.UploadTarget{}, relay.ErrDisabled
}

func (disabledRelay) Upload(context.Context, relay.UploadTarget, io.Reader) error {
	return relay.ErrDisabled
}

func (disabledRelay) Finish(context.Context, relay.FinishRequest) (relay.Object, error) {
	return relay.Object{}, relay.ErrDisabled
}

func (disabledRelay) Fetch(context.Context, relay.ObjectRequest) (relay.FetchResult, error) {
	return relay.FetchResult{}, relay.ErrDisabled
}

func (disabledRelay) Verify(context.Context, relay.ObjectRequest) error {
	return relay.ErrDisabled
}

func (disabledRelay) Delete(context.Context, relay.ObjectRequest) (relay.DeleteResult, error) {
	return relay.DeleteResult{}, relay.ErrDisabled
}

func (disabledRelay) Fence(context.Context, relay.FenceRequest) error {
	return relay.ErrDisabled
}

func (s *Server) handleRelayReserve(w http.ResponseWriter, r *http.Request, _ map[string]string) {
	var message whalereinv1.RelayObjectReserveRequest
	if err := decodeBoundedProto(w, r, s.deps.MaxBodyBytes, &message); err != nil {
		s.writeError(w, r, err)
		return
	}
	token, _ := bearerToken(r)
	reservation, err := s.deps.Relay.Reserve(r.Context(), relay.ReserveRequest{
		RelayVersion:         message.GetRelayVersion(),
		HostID:               message.GetHostId(),
		DeviceID:             message.GetDeviceId(),
		SessionID:            message.GetSessionId(),
		ChannelID:            message.GetChannelId(),
		Purpose:              message.GetPurpose(),
		PartID:               message.GetPartId(),
		CiphertextBytes:      message.GetCiphertextBytes(),
		SHA256:               message.GetSha256(),
		ExpiresAtUnixMs:      message.GetExpiresAtUnixMs(),
		SignedAtUnixMs:       message.GetSignedAtUnixMs(),
		Signature:            message.GetSignature(),
		BearerToken:          token,
		OwnerNode:            r.Header.Get(RelayOwnerNodeHeader),
		RequestID:            message.GetRequestId(),
		ConnectionRef:        message.GetConnectionRef(),
		EnrollmentGeneration: message.GetEnrollmentGeneration(),
		PartIntents:          relayPartIntents(message.GetPartIntents()),
		AttachmentScope:      r.Header.Get(RelayAttachmentScopeHeader),
	})
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	s.writeProto(w, http.StatusOK, &whalereinv1.RelayObjectReservation{
		ObjectId:            reservation.ObjectID,
		OwnerNodeId:         reservation.OwnerNodeID,
		UploadPath:          reservation.UploadPath,
		MaxBytes:            reservation.MaxBytes,
		ExpiresAtUnixMs:     reservation.ExpiresAtUnixMs,
		UploadTimeoutMs:     reservation.UploadTimeoutMS,
		UploadParts:         relayPartGrants(reservation.Parts),
		UploadId:            reservation.UploadID,
		PartExpiresAtUnixMs: reservation.PartExpiresAtUnixMs,
	})
}

func (s *Server) handleRelayUpload(w http.ResponseWriter, r *http.Request, params map[string]string) {
	epoch, err := relayEpochHeader(r)
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	token, _ := bearerToken(r)
	target, err := s.deps.Relay.PrepareUpload(r.Context(), relay.UploadRequest{
		ObjectRequest: relay.ObjectRequest{
			ObjectID:       params["object_id"],
			RelayVersion:   epoch,
			BearerToken:    token,
			OwnerNode:      r.Header.Get(RelayOwnerNodeHeader),
			SignedAtUnixMs: relaySignedAtHeader(r),
			Signature:      relaySignatureHeader(r),
		},
		ContentLength:    r.ContentLength,
		HasContentLength: r.ContentLength >= 0,
	})
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	// The declared length is authoritative for this hop: one byte beyond the
	// reservation is enough to prove a lying body without buffering it.
	body := http.MaxBytesReader(w, r.Body, target.Length+1)
	if err := s.deps.Relay.Upload(r.Context(), target, body); err != nil {
		// A body longer than the reservation is a conflict, not an internal
		// error: the transport cap proves the caller lied about the length.
		var maxErr *http.MaxBytesError
		if errors.As(err, &maxErr) {
			err = relay.ErrConflict
		}
		s.writeRelayError(w, r, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (s *Server) handleRelayFinish(w http.ResponseWriter, r *http.Request, params map[string]string) {
	var message whalereinv1.RelayObjectFinishRequest
	if err := decodeBoundedProto(w, r, s.deps.MaxBodyBytes, &message); err != nil {
		s.writeError(w, r, err)
		return
	}
	token, _ := bearerToken(r)
	object, err := s.deps.Relay.Finish(r.Context(), relay.FinishRequest{
		ObjectRequest: relay.ObjectRequest{
			ObjectID:       params["object_id"],
			RelayVersion:   message.GetRelayVersion(),
			BearerToken:    token,
			OwnerNode:      r.Header.Get(RelayOwnerNodeHeader),
			SignedAtUnixMs: message.GetSignedAtUnixMs(),
			Signature:      message.GetSignature(),
		},
		CiphertextBytes: message.GetCiphertextBytes(),
		SHA256:          message.GetSha256(),
		CompletedParts:  relayPartResults(message.GetCompletedParts()),
	})
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	s.writeProto(w, http.StatusOK, &whalereinv1.RelayObject{
		ObjectId:        object.ObjectID,
		OwnerNodeId:     object.OwnerNodeID,
		Purpose:         object.Purpose,
		CiphertextBytes: object.CiphertextBytes,
		Sha256:          object.SHA256,
		ExpiresAtUnixMs: object.ExpiresAtUnixMs,
	})
}

func (s *Server) handleRelayFetch(w http.ResponseWriter, r *http.Request, params map[string]string) {
	epoch, err := relayEpochHeader(r)
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	token, _ := bearerToken(r)
	result, err := s.deps.Relay.Fetch(r.Context(), relay.ObjectRequest{
		ObjectID:       params["object_id"],
		RelayVersion:   epoch,
		BearerToken:    token,
		OwnerNode:      r.Header.Get(RelayOwnerNodeHeader),
		SignedAtUnixMs: relaySignedAtHeader(r),
		Signature:      relaySignatureHeader(r),
	})
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	if result.Plan != nil {
		// s3 mode returns a signed direct-read plan instead of proxying the
		// ciphertext. The caller reads the provider URL and verifies the same
		// length and digest carried by the reference.
		w.Header().Set(ObjectExpiresHeader, strconv.FormatInt(result.ExpiresAtUnixMs, 10))
		w.Header().Set("Cache-Control", "no-store")
		s.writeProto(w, http.StatusOK, &whalereinv1.RelayObjectDownloadPlan{
			Url:             result.Plan.URL,
			Headers:         relayPlanHeaders(result.Plan.Headers),
			ExpiresAtUnixMs: result.ExpiresAtUnixMs,
			CiphertextBytes: uint64(result.Length),
			Sha256:          result.Digest,
			OwnerNodeId:     result.OwnerNodeID,
		})
		return
	}
	if result.Body == nil {
		s.writeError(w, r, relay.ErrUnavailable)
		return
	}
	defer func() { _ = result.Body.Close() }()
	w.Header().Set("Content-Type", "application/octet-stream")
	w.Header().Set("Content-Length", strconv.FormatInt(result.Length, 10))
	w.Header().Set("Digest", "sha-256="+base64.StdEncoding.EncodeToString(result.Digest))
	w.Header().Set(ObjectExpiresHeader, strconv.FormatInt(result.ExpiresAtUnixMs, 10))
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusOK)
	if _, err := io.Copy(w, result.Body); err != nil {
		// The status and length are already committed. A partial stream is
		// never a complete object, and the caller must verify the digest.
		s.deps.Logger.Warn("relay object stream ended early", "trace_id", relayTraceID(r))
	}
}

func (s *Server) handleRelayVerify(w http.ResponseWriter, r *http.Request, params map[string]string) {
	epoch, err := relayEpochHeader(r)
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	token, _ := bearerToken(r)
	err = s.deps.Relay.Verify(r.Context(), relay.ObjectRequest{
		ObjectID:       params["object_id"],
		RelayVersion:   epoch,
		BearerToken:    token,
		OwnerNode:      r.Header.Get(RelayOwnerNodeHeader),
		HostID:         strings.TrimSpace(r.Header.Get(RelayHostIDHeader)),
		SignedAtUnixMs: relaySignedAtHeader(r),
		Signature:      relaySignatureHeader(r),
	})
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	// The verification result is only success or absence. No provider URL,
	// download plan or object bytes are ever part of this response.
	w.WriteHeader(http.StatusNoContent)
}

func (s *Server) handleRelayDelete(w http.ResponseWriter, r *http.Request, params map[string]string) {
	epoch, err := relayEpochHeader(r)
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	token, _ := bearerToken(r)
	result, err := s.deps.Relay.Delete(r.Context(), relay.ObjectRequest{
		ObjectID:       params["object_id"],
		RelayVersion:   epoch,
		BearerToken:    token,
		OwnerNode:      r.Header.Get(RelayOwnerNodeHeader),
		SignedAtUnixMs: relaySignedAtHeader(r),
		Signature:      relaySignatureHeader(r),
	})
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	s.writeProto(w, http.StatusOK, &whalereinv1.RelayObjectDeleteResult{Cancelled: result.Cancelled})
}

// fenceRequestBody is the small JSON envelope of the attachment fence route.
// It is deliberately not a protobuf message: fencing is a Host-local session
// operation and carries no provider metadata.
type fenceRequestBody struct {
	HostID         string `json:"host_id"`
	Scope          string `json:"scope"`
	SignedAtUnixMs int64  `json:"signed_at_unix_ms"`
	Signature      string `json:"signature"`
}

// handleRelayAttachmentFence advances the Host-scoped attachment fence. The
// signature is verified by the relay service against the Host relay key before
// any generation is written. The response never carries the generation.
func (s *Server) handleRelayAttachmentFence(w http.ResponseWriter, r *http.Request, _ map[string]string) {
	epoch, err := relayEpochHeader(r)
	if err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	data, err := s.readJSONBody(w, r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	var body fenceRequestBody
	if err := json.Unmarshal(data, &body); err != nil {
		s.writeError(w, r, errInvalidBody)
		return
	}
	if err := s.deps.Relay.Fence(r.Context(), relay.FenceRequest{
		RelayVersion:   epoch,
		HostID:         strings.TrimSpace(body.HostID),
		Scope:          body.Scope,
		SignedAtUnixMs: body.SignedAtUnixMs,
		Signature:      decodeRelaySignature(body.Signature),
	}); err != nil {
		s.writeRelayError(w, r, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

// decodeRelaySignature accepts the same base64url spellings as the signature
// header. An undecodable value yields nil, which the relay treats as missing.
func decodeRelaySignature(raw string) []byte {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return nil
	}
	if decoded, err := base64.RawURLEncoding.DecodeString(raw); err == nil {
		return decoded
	}
	if decoded, err := base64.URLEncoding.DecodeString(raw); err == nil {
		return decoded
	}
	return nil
}

// relayPartIntents converts the wire manifest into the relay validation type.
// It preserves the caller's order; relay rejects any non-contiguous sequence.
func relayPartIntents(parts []*whalereinv1.RelayObjectPartIntent) []relay.PartIntent {
	if len(parts) == 0 {
		return nil
	}
	out := make([]relay.PartIntent, 0, len(parts))
	for _, part := range parts {
		if part == nil {
			continue
		}
		bytes := part.GetPartBytes()
		if bytes > math.MaxInt64 {
			// An out-of-range length cannot be a valid intent; keep a value
			// that the relay validator rejects rather than wrapping negative.
			bytes = math.MaxInt64
		}
		out = append(out, relay.PartIntent{
			Number: part.GetPartNumber(),
			Bytes:  int64(bytes),
			MD5:    part.GetMd5(),
		})
	}
	return out
}

// relayPartGrants converts an s3 reservation's part grants to the wire shape.
func relayPartGrants(grants []relay.PartGrant) []*whalereinv1.RelayObjectPartGrant {
	if len(grants) == 0 {
		return nil
	}
	out := make([]*whalereinv1.RelayObjectPartGrant, 0, len(grants))
	for _, grant := range grants {
		out = append(out, &whalereinv1.RelayObjectPartGrant{
			PartNumber:      grant.Number,
			PartBytes:       uint64(max(grant.Bytes, 0)),
			Md5:             grant.MD5,
			Url:             grant.URL,
			Headers:         relayPlanHeaders(grant.Headers),
			ExpiresAtUnixMs: grant.ExpiresAt.UnixMilli(),
		})
	}
	return out
}

// relayPartResults converts the caller's completion report to the relay type.
func relayPartResults(parts []*whalereinv1.RelayObjectPartResult) []relay.PartResult {
	if len(parts) == 0 {
		return nil
	}
	out := make([]relay.PartResult, 0, len(parts))
	for _, part := range parts {
		if part == nil {
			continue
		}
		bytes := part.GetPartBytes()
		if bytes > math.MaxInt64 {
			bytes = math.MaxInt64
		}
		out = append(out, relay.PartResult{
			Number: part.GetPartNumber(),
			ETag:   part.GetEtag(),
			Bytes:  int64(bytes),
		})
	}
	return out
}

// relayPlanHeaders renders headers in a stable order so the proto3 JSON plan is
// deterministic for the same grant.
func relayPlanHeaders(headers map[string]string) []*whalereinv1.RelayObjectHeader {
	if len(headers) == 0 {
		return nil
	}
	names := make([]string, 0, len(headers))
	for name := range headers {
		names = append(names, name)
	}
	sort.Strings(names)
	out := make([]*whalereinv1.RelayObjectHeader, 0, len(names))
	for _, name := range names {
		out = append(out, &whalereinv1.RelayObjectHeader{Name: name, Value: headers[name]})
	}
	return out
}

// relayEpochHeader reads the required epoch header for PUT/GET/DELETE. Any
// missing, non-numeric or different value is a protocol incompatibility.
func relayEpochHeader(r *http.Request) (uint32, error) {
	raw := strings.TrimSpace(r.Header.Get(RelayEpochHeader))
	if raw == "" {
		return 0, relay.ErrEpoch
	}
	value, err := strconv.ParseUint(raw, 10, 32)
	if err != nil {
		return 0, relay.ErrEpoch
	}
	return uint32(value), nil
}

func relaySignedAtHeader(r *http.Request) int64 {
	raw := strings.TrimSpace(r.Header.Get(RelayHostSignedAtHeader))
	if raw == "" {
		return 0
	}
	value, err := strconv.ParseInt(raw, 10, 64)
	if err != nil {
		return 0
	}
	return value
}

// relaySignatureHeader decodes the base64url Host signature. An invalid value
// yields an empty slice, which the relay treats as a missing signature.
func relaySignatureHeader(r *http.Request) []byte {
	raw := strings.TrimSpace(r.Header.Get(RelayHostSignatureHeader))
	if raw == "" {
		return nil
	}
	decoded, err := base64.RawURLEncoding.DecodeString(raw)
	if err != nil {
		if padded, paddedErr := base64.URLEncoding.DecodeString(raw); paddedErr == nil {
			return padded
		}
		return nil
	}
	return decoded
}

// writeRelayError names the authoritative owner on a wrong-owner answer and
// then uses the shared wire error mapping. The rejected requested value is
// never echoed as the authoritative owner; an error that does not carry the
// authoritative owner emits no owner header.
func (s *Server) writeRelayError(w http.ResponseWriter, r *http.Request, err error) {
	var wrongOwner *relay.WrongOwnerError
	if errors.As(err, &wrongOwner) && wrongOwner.Authoritative != "" {
		w.Header().Set(RelayOwnerNodeHeader, wrongOwner.Authoritative)
	}
	// An active object block is a typed cost-control refusal, not a generic
	// relay error. It carries the meter and the absolute reset time.
	var objectQuota *relay.ObjectQuotaError
	if errors.As(err, &objectQuota) {
		s.denyObjectQuota(w, r, objectQuota.ResetAt)
		return
	}
	// An active relay block on an access-http transfer is the same typed
	// cost-control refusal, charged to the relay meter.
	var relayQuota *relay.RelayQuotaError
	if errors.As(err, &relayQuota) {
		s.denyRelayQuotaReset(w, r, relayQuota.ResetAt)
		return
	}
	// Backend-specific outcomes live here rather than in the global classifier
	// so the relay wire contract stays in its own file. Existing mappings are
	// unchanged.
	if info, ok := relayBackendErrorInfo(err); ok {
		s.writeRelayErrorInfo(w, r, info)
		return
	}
	s.writeError(w, r, err)
}

// relayBackendErrorInfo maps the object-backend outcomes introduced with relay
// epoch 6.
func relayBackendErrorInfo(err error) (errorInfo, bool) {
	switch {
	case errors.Is(err, relay.ErrBackendMismatch):
		return errorInfo{http.StatusConflict, whalereinv1.ErrorCode_conflict, "relay object backend mismatch", "backend_mismatch"}, true
	case errors.Is(err, relay.ErrContractMismatch):
		return errorInfo{http.StatusConflict, whalereinv1.ErrorCode_conflict, "relay object contract mismatch", "contract_mismatch"}, true
	case errors.Is(err, relay.ErrFenceRateLimited):
		return errorInfo{http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "relay fence rate limited", "fence_rate_limited"}, true
	case errors.Is(err, relay.ErrRateLimited):
		return errorInfo{http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "relay verify rate limited", "verify_rate_limited"}, true
	case errors.Is(err, relay.ErrProviderUnavailable):
		return errorInfo{http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, "object provider unavailable", "provider_unavailable"}, true
	case errors.Is(err, relay.ErrPendingVerification):
		return errorInfo{http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable, "object completion is pending verification", "verification_pending"}, true
	case errors.Is(err, relay.ErrTooManyInflightObjects):
		return errorInfo{http.StatusTooManyRequests, whalereinv1.ErrorCode_rate_limited, "too many in-flight relay objects", "too_many_inflight_objects"}, true
	default:
		return errorInfo{}, false
	}
}

// writeRelayErrorInfo mirrors writeError's non-logging path for relay backend
// outcomes. These responses intentionally carry no provider detail.
func (s *Server) writeRelayErrorInfo(w http.ResponseWriter, r *http.Request, info errorInfo) {
	if meta := requestMetaFrom(r.Context()); meta != nil && meta.errorCode == "" {
		meta.errorCode = codeName(info.code)
	}
	trace := ""
	requestID := ""
	if meta := requestMetaFrom(r.Context()); meta != nil {
		trace = meta.traceID
		requestID = meta.requestID
	}
	s.writeProto(w, info.status, &whalereinv1.ErrorResponse{
		Code:      info.code,
		Message:   info.message,
		TraceId:   trace,
		RequestId: requestID,
		Reason:    info.reason,
	})
}

func relayTraceID(r *http.Request) string {
	if meta := requestMetaFrom(r.Context()); meta != nil {
		return meta.traceID
	}
	return ""
}
