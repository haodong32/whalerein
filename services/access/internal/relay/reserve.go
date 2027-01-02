package relay

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"math"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// ReserveRequest is one decoded reservation body plus the transport
// credentials. Host callers sign the body; Device callers send a bearer token.
type ReserveRequest struct {
	RelayVersion    uint32
	HostID          string
	DeviceID        string
	SessionID       string
	ChannelID       string
	Purpose         whalereinv1.PayloadPurpose
	PartID          string
	CiphertextBytes uint64
	SHA256          []byte
	ExpiresAtUnixMs int64
	SignedAtUnixMs  int64
	Signature       []byte
	BearerToken     string
	OwnerNode       string
	// Query-lane binding. RequestID, ConnectionRef and EnrollmentGeneration
	// are set only for a result reserved under a live transient query waiter.
	// Durable command objects and attachment parts keep them empty/zero.
	RequestID            string
	ConnectionRef        string
	EnrollmentGeneration uint64
	// PartIntents is the ordered direct-upload manifest. It must be empty in
	// access-http mode and complete in s3 mode.
	PartIntents []PartIntent
	// AttachmentScope is the optional Host conversation scope that owns an
	// attachment object. It is stored verbatim and fence-checked on every
	// fetch, verify, finish and upload preparation; same-scope delete remains
	// allowed as cleanup, and a new reservation records the current fence
	// generation. At most 256 bytes.
	AttachmentScope string
}

// FenceRequest is one Host attachment-fence call. The Host signs
// `whalerein/v1/host-auth|relay|fence|{relay_version}|{host_id}|{scope}|{signed_at_unix_ms}`;
// the endpoint body carries the relay version and no session epoch, while the
// route still requires the standard relay epoch header.
type FenceRequest struct {
	RelayVersion   uint32
	HostID         string
	Scope          string
	SignedAtUnixMs int64
	Signature      []byte
}

// Reservation is the accepted reservation returned to the caller.
type Reservation struct {
	ObjectID        string
	OwnerNodeID     string
	UploadPath      string
	MaxBytes        uint64
	ExpiresAtUnixMs int64
	UploadTimeoutMS uint32
	// The direct-upload plan is populated only in s3 mode.
	UploadID            string
	Parts               []PartGrant
	PartExpiresAtUnixMs int64
}

// ObjectRequest is the shared path-header envelope for upload, finish, fetch
// and delete. RelayVersion comes from WhaleRein-Relay-Epoch.
type ObjectRequest struct {
	ObjectID     string
	RelayVersion uint32
	BearerToken  string
	OwnerNode    string
	// HostID is the self-declared Host identity of a signed request. Object
	// signatures don't bind a host id, so a row that is entirely gone cannot
	// otherwise be attributed to a Host key. It is used only for that missing
	// row case: an existing row always verifies against its owner.
	HostID         string
	SignedAtUnixMs int64
	Signature      []byte
}

// UploadRequest adds the declared transport body length.
type UploadRequest struct {
	ObjectRequest
	ContentLength    int64
	HasContentLength bool
}

// FinishRequest is one decoded finish body.
type FinishRequest struct {
	ObjectRequest
	CiphertextBytes uint64
	SHA256          []byte
	// CompletedParts is the ascending direct-upload completion. It must be
	// empty in access-http mode and match the frozen manifest in s3 mode.
	CompletedParts []PartResult
}

// UploadTarget is the authorized destination for one exact-length upload. The
// HTTP layer caps the body at Length+1 before streaming it.
type UploadTarget struct {
	Ref    payload.Ref
	Length int64
	// ObjectID and RequestID carry the observation join identity authorized by
	// PrepareUpload. They confer no additional authority.
	ObjectID  string
	RequestID string
	HostID    string
	DeviceID  string
	// Workspace is the resolved owner of the upload stream. It is used only to
	// attribute access-http relay bytes and confers no authority.
	Workspace string
}

// FetchResult is one authorized read plus the metadata required for the
// response headers. Exactly one of Body (access-http stream) or Plan (s3
// direct read) is set. The caller closes Body when present.
type FetchResult struct {
	Body            io.ReadCloser
	Length          int64
	Digest          []byte
	ExpiresAtUnixMs int64
	Plan            *DownloadPlan
	Mode            BackendMode
	OwnerNodeID     string
}

// Object is the published ciphertext metadata.
type Object struct {
	ObjectID        string
	OwnerNodeID     string
	Purpose         whalereinv1.PayloadPurpose
	CiphertextBytes uint64
	SHA256          []byte
	ExpiresAtUnixMs int64
}

// DeleteResult reports whether this call released a live object.
type DeleteResult struct {
	Cancelled bool
}

// Reserve validates, authorizes and admits one exact ciphertext object.
func (s *Service) Reserve(ctx context.Context, req ReserveRequest) (reservation Reservation, err error) {
	started := time.Now()
	defer func() {
		if req.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART {
			// One reservation attempt yields exactly one outcome; failures
			// include validation, authorization and backend errors.
			s.metrics.AttachmentReserved(string(s.mode), err == nil)
		}
		if err != nil {
			// A failure before reservation has no object identity; the empty
			// identity token is a stable sentinel, never a real object id.
			if s.observation != nil {
				s.observeRelay(relayScope(req.HostID, req.DeviceID), relayRequestID(req.RequestID, ""), "", observation.RelayReserve, observation.OutcomeError, 0)
			}
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_stage", time.Since(started), string(observation.OutcomeError))
			}
			return
		}
		requestID := relayRequestID(req.RequestID, reservation.ObjectID)
		if s.observation != nil {
			s.observeRelay(relayScope(req.HostID, req.DeviceID), requestID, reservation.ObjectID, observation.RelayReserve, observation.OutcomeOK, int(reservation.MaxBytes))
		}
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_stage", time.Since(started), string(observation.OutcomeOK))
			s.metrics.ObserveAccessStageBytes("relay_stage", int64(reservation.MaxBytes))
		}
	}()
	if !s.Enabled() {
		return Reservation{}, ErrDisabled
	}
	if req.RelayVersion != Epoch {
		return Reservation{}, ErrEpoch
	}
	if err := s.checkOwner(req.OwnerNode); err != nil {
		return Reservation{}, err
	}
	if err := s.validateReserve(req); err != nil {
		return Reservation{}, err
	}
	if err := s.validateReserveParts(req); err != nil {
		return Reservation{}, err
	}
	grant, err := s.authorizeReserve(ctx, req)
	if err != nil {
		return Reservation{}, err
	}
	// Workspace attribution stays a store read; an unknown workspace fails
	// open because quota is cost protection, never authorization.
	workspace := s.workspaceFor(ctx, req.HostID, req.DeviceID)
	if err := s.checkObjectBlock(ctx, workspace); err != nil {
		return Reservation{}, err
	}
	if s.mode == BackendAccessHTTP {
		if err := s.checkRelayBlock(ctx, workspace); err != nil {
			return Reservation{}, err
		}
	}
	sessionID, durableCommandParent, err := s.reservationSession(ctx, req, grant)
	if err != nil {
		return Reservation{}, err
	}
	objectID, err := newObjectID()
	if err != nil {
		return Reservation{}, err
	}
	// An attachment object records the fence generation observed at reserve.
	// A later Host fence for the same (host, scope) advances the counter past
	// this value and makes the object unreadable without touching its bytes.
	// The node-local store re-reads the generation atomically inside the
	// reservation transaction (a concurrent retention or cap sweep may evict
	// the row after this read); this read keeps non-store backends and the
	// reservation input contract unchanged.
	var fenceGeneration int64
	if req.AttachmentScope != "" {
		fenceGeneration, err = s.store.AttachmentFenceGeneration(ctx, req.HostID, req.AttachmentScope)
		if err != nil {
			return Reservation{}, err
		}
	}
	// Count and reserve under the per-workspace gate so concurrent requests
	// cannot both take the last free in-flight slot. The durable count is
	// released by Finish, Cancel or expiry.
	release, err := s.admitInflight(ctx, workspace)
	if err != nil {
		return Reservation{}, err
	}
	defer release()
	// Result objects have an admitted parent. A pre-admission command body or
	// attachment part is identified by its own opaque message id. Every
	// reservation records the admission grant's enrollment generation so a
	// later Host re-enrollment fences the object; only query-scoped objects
	// additionally bind the connection reference and its admitted login
	// session.
	messageID := objectID
	if req.RequestID != "" {
		messageID = ""
	}
	enrollment := int64Ptr(grant.EnrollmentGeneration)
	connectionRef := req.ConnectionRef
	if durableCommandParent {
		// A Host may echo the connection that carried a durable command when
		// it stages the result. The command row is authoritative and durable
		// command objects never carry a query connection_ref (WIRE); storing
		// the echo would make Fetch treat the object as an unissued query
		// result and refuse it forever.
		connectionRef = ""
	}
	object, grants, err := s.backend.Reserve(ctx, payload.ReserveInput{
		ObjectID:                   objectID,
		HostID:                     req.HostID,
		DeviceID:                   req.DeviceID,
		AppSession:                 sessionID,
		ChannelID:                  req.ChannelID,
		RequestID:                  req.RequestID,
		MessageID:                  messageID,
		Purpose:                    purposeName(req.Purpose),
		PartID:                     req.PartID,
		Length:                     int64(req.CiphertextBytes),
		Digest:                     append([]byte(nil), req.SHA256...),
		ParentDeadline:             time.UnixMilli(req.ExpiresAtUnixMs).UTC(),
		GrantGeneration:            int64Ptr(grant.GrantGeneration),
		RevocationGeneration:       int64Ptr(grant.RevocationGeneration),
		DeviceRevocationGeneration: int64Ptr(grant.DeviceRevocationGeneration),
		EnrollmentGeneration:       enrollment,
		ConnectionRef:              connectionRef,
		AttachmentScope:            req.AttachmentScope,
		AttachmentFenceGeneration:  fenceGeneration,
	}, req.PartIntents)
	if err != nil {
		if strings.TrimSpace(req.BearerToken) == "" && retryableReserveFailure(err) {
			// Authentication consumed the signature before the store work. A
			// failure that provably produced no object releases it, so the
			// Host's retry of the same signed request is not rejected as a
			// replay. Definitive refusals keep the guard to prevent repeated
			// unauthorized admissions.
			s.releaseReserveSignature(ctx, req)
		}
		return Reservation{}, translate(err)
	}
	// Uploads are recorded in metrics/logs, never charged to the object meter.
	s.recordUpload(workspace, object.Length, "reserve")
	timeout := s.config.UploadTimeout
	if timeout <= 0 {
		timeout = time.Minute
	}
	reservation = Reservation{
		ObjectID:        object.ObjectID,
		OwnerNodeID:     object.OwnerID,
		MaxBytes:        uint64(object.Length),
		ExpiresAtUnixMs: object.ExpiresAt.UnixMilli(),
		UploadTimeoutMS: uint32(timeout / time.Millisecond),
	}
	if s.mode == BackendS3 {
		// Direct part uploads replace the node-scoped upload path. The caller
		// must never be given both plans.
		reservation.UploadID = object.UploadID
		reservation.Parts = grants
		reservation.PartExpiresAtUnixMs = earliestGrantExpiry(grants)
	} else {
		reservation.UploadPath = s.config.uploadPrefix() + "/" + object.ObjectID
	}
	return reservation, nil
}

// validateReserveParts enforces the deployment-fixed part-manifest rule before
// any grant, session or storage work: access-http never accepts a manifest and
// s3 requires the complete ordered partition.
func (s *Service) validateReserveParts(req ReserveRequest) error {
	if s.mode != BackendS3 {
		if len(req.PartIntents) != 0 {
			return fmt.Errorf("%w: part intents are only valid for the s3 backend", ErrBackendMismatch)
		}
		return nil
	}
	return validatePartIntents(req.PartIntents, int64(req.CiphertextBytes))
}

// earliestGrantExpiry bounds the caller's direct-upload loop by the first
// expiring signed part URL.
func earliestGrantExpiry(grants []PartGrant) int64 {
	var earliest time.Time
	for _, grant := range grants {
		if earliest.IsZero() || grant.ExpiresAt.Before(earliest) {
			earliest = grant.ExpiresAt
		}
	}
	if earliest.IsZero() {
		return 0
	}
	return earliest.UnixMilli()
}

func (s *Service) validateReserve(req ReserveRequest) error {
	switch {
	case !identifier.ValidHostID(req.HostID):
		return fmt.Errorf("%w: host id is invalid", ErrInvalid)
	case !identifier.ValidDeviceID(req.DeviceID):
		return fmt.Errorf("%w: device id is invalid", ErrInvalid)
	case req.ChannelID == "":
		return fmt.Errorf("%w: channel id is required", ErrInvalid)
	case req.CiphertextBytes == 0 || req.CiphertextBytes > math.MaxInt64:
		return fmt.Errorf("%w: ciphertext length is invalid", ErrInvalid)
	case len(req.SHA256) != sha256.Size:
		return fmt.Errorf("%w: digest must be SHA-256", ErrInvalid)
	case req.ExpiresAtUnixMs <= 0:
		return fmt.Errorf("%w: expiry is required", ErrInvalid)
	}
	if s.config.EnvelopeBytes > 0 && req.CiphertextBytes > s.config.EnvelopeBytes {
		return fmt.Errorf("%w: ciphertext exceeds the transport envelope", ErrTooLarge)
	}
	if err := validUTF8Component("session id", req.SessionID, 512); err != nil {
		return err
	}
	if err := validUTF8Component("channel id", req.ChannelID, 128); err != nil {
		return err
	}
	if err := validUTF8Component("part id", req.PartID, 512); err != nil {
		return err
	}
	if err := validUTF8Component("attachment scope", req.AttachmentScope, 256); err != nil {
		return err
	}
	if req.AttachmentScope != "" &&
		req.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART {
		return fmt.Errorf("%w: an attachment scope requires an attachment part", ErrInvalid)
	}
	if req.Purpose < whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST ||
		req.Purpose > whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_HISTORY_PAGE {
		return fmt.Errorf("%w: unsupported payload purpose", ErrInvalid)
	}
	if req.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART && req.PartID == "" {
		return fmt.Errorf("%w: an attachment part requires a part id", ErrInvalid)
	}
	now := s.now()
	if req.ExpiresAtUnixMs <= now.UnixMilli() {
		return fmt.Errorf("%w: expiry has passed", ErrInvalid)
	}
	if s.config.Retention > 0 && req.ExpiresAtUnixMs > now.Add(s.config.Retention).UnixMilli() {
		return fmt.Errorf("%w: expiry exceeds the node retention", ErrInvalid)
	}
	return nil
}

// authorizeReserve authenticates the caller and returns the active grant whose
// revisions the reservation binds.
func (s *Service) authorizeReserve(ctx context.Context, req ReserveRequest) (store.AdmissionGrant, error) {
	if strings.TrimSpace(req.BearerToken) != "" {
		identity, err := s.auth.AuthenticateDeviceToken(ctx, req.BearerToken)
		if err != nil {
			return store.AdmissionGrant{}, translateAuth(err)
		}
		if identity.DeviceID != req.DeviceID {
			return store.AdmissionGrant{}, ErrForbidden
		}
		if identity.SessionID != req.SessionID {
			return store.AdmissionGrant{}, ErrForbidden
		}
		if err := s.auth.AuthorizeHost(ctx, identity, req.HostID); err != nil {
			return store.AdmissionGrant{}, translateAuth(err)
		}
	} else {
		if len(req.Signature) == 0 {
			return store.AdmissionGrant{}, ErrUnauthorized
		}
		if err := s.auth.AuthenticateRelayRequest(ctx, auth.RelayAuthReserve, reserveFields(req), req.Signature); err != nil {
			return store.AdmissionGrant{}, translateAuth(err)
		}
	}
	return s.activeGrant(ctx, req.HostID, req.DeviceID)
}

// reserveFields is the exact canonical-text input of a reserve signature. It is
// shared by authentication and by the bounded release after a transient
// failure so the two can never disagree.
func reserveFields(req ReserveRequest) auth.RelayFields {
	return auth.RelayFields{
		RelayVersion:    req.RelayVersion,
		HostID:          req.HostID,
		DeviceID:        req.DeviceID,
		SessionID:       req.SessionID,
		ChannelID:       req.ChannelID,
		Purpose:         req.Purpose,
		PartID:          req.PartID,
		CiphertextBytes: req.CiphertextBytes,
		SHA256:          req.SHA256,
		ExpiresAtUnixMs: req.ExpiresAtUnixMs,
		SignedAtUnixMs:  req.SignedAtUnixMs,
	}
}

// retryableReserveFailure reports a failure that left no durable reservation:
// an unavailable store or a cancelled request before the commit. Any other
// error may have produced state and must keep the replay guard.
func retryableReserveFailure(err error) bool {
	return errors.Is(err, store.ErrUnavailable) ||
		errors.Is(err, context.Canceled) ||
		errors.Is(err, context.DeadlineExceeded)
}

// releaseReserveSignature retries the release on an independent context so a
// cancelled request can still free its own signature for the retry.
func (s *Service) releaseReserveSignature(ctx context.Context, req ReserveRequest) {
	if err := s.releaseRelaySignature(ctx, auth.RelayAuthReserve, reserveFields(req), req.Signature); err != nil {
		if s.observation != nil {
			s.observeRelay(relayScope(req.HostID, req.DeviceID), relayRequestID(req.RequestID, ""), "",
				observation.RelayReserve, observation.OutcomeError, 0)
		}
	}
}

// reservationSession derives the stored login-session scope from the verified
// Device identity or the original WebSocket connection of a Host result. The
// second result reports a durable COMMAND parent, whose echoed connection_ref
// is ignored because the durable command row is authoritative.
func (s *Service) reservationSession(ctx context.Context, req ReserveRequest, grant store.AdmissionGrant) (string, bool, error) {
	if req.RequestID == "" {
		if req.ConnectionRef != "" || req.EnrollmentGeneration != 0 {
			return "", false, fmt.Errorf("%w: connection scope requires a request id", ErrInvalid)
		}
		// Attachment parts are device-grant scoped. A Host reserves them while
		// publishing an occurrence that any authorized Device may later read,
		// and the Host's own conversation session is not a managed login
		// session. Recording it as one would let the login-session revocation
		// sweep delete a durable attachment object that no Device session owns.
		if req.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART {
			return "", false, nil
		}
		return req.SessionID, false, nil
	}
	if req.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT &&
		req.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_HISTORY_PAGE {
		return "", false, fmt.Errorf("%w: query scope is only valid for result ciphertext", ErrInvalid)
	}
	if err := validUTF8Component("request id", req.RequestID, 512); err != nil {
		return "", false, err
	}
	if err := validUTF8Component("connection ref", req.ConnectionRef, 128); err != nil {
		return "", false, err
	}
	// A durable command is the authority for its own result object, even when
	// the Host also echoes the connection that carried the command: that
	// connection may already be closed by the time the result is staged.
	row, rowErr := s.store.GetRequest(ctx, req.RequestID)
	if rowErr == nil {
		if row.Kind != whalereinv1.RequestKind_REQUEST_KIND_COMMAND || row.HostID != req.HostID ||
			row.DeviceID != req.DeviceID || row.ChannelID != req.ChannelID || row.Stamp == nil ||
			row.Stamp.GrantGeneration != grant.GrantGeneration || row.Stamp.RevocationGeneration != grant.RevocationGeneration ||
			row.Stamp.DeviceRevocationGeneration != grant.DeviceRevocationGeneration ||
			!store.RequestEnrollmentCurrent(row.Stamp.EnrollmentGeneration, grant.EnrollmentGeneration) ||
			req.ExpiresAtUnixMs > row.ExpiresAt.UnixMilli() || (req.SessionID != "" && req.SessionID != row.DeviceSessionID) {
			return "", false, ErrForbidden
		}
		return row.DeviceSessionID, true, nil
	}
	if !errors.Is(rowErr, store.ErrNotFound) {
		return "", false, rowErr
	}
	if req.ConnectionRef == "" {
		return "", false, ErrForbidden
	}
	if !validConnectionRef(req.ConnectionRef) {
		return "", false, fmt.Errorf("%w: connection ref is invalid", ErrInvalid)
	}
	if req.EnrollmentGeneration != grant.EnrollmentGeneration {
		return "", false, ErrForbidden
	}
	if s.queryScopes == nil {
		return "", false, ErrForbidden
	}
	sessionID, err := s.queryScopes.AuthorizeObjectReserve(ctx, req.HostID, req.DeviceID, req.ChannelID,
		req.RequestID, req.ConnectionRef, req.EnrollmentGeneration, req.ExpiresAtUnixMs)
	if err != nil || (req.SessionID != "" && req.SessionID != sessionID) {
		return "", false, ErrForbidden
	}
	return sessionID, false, nil
}

// validConnectionRef checks the Access-issued <epoch>:<connection> shape.
func validConnectionRef(value string) bool {
	epoch, instance, ok := strings.Cut(value, ":")
	if !ok || epoch == "" || instance == "" {
		return false
	}
	for _, r := range epoch {
		if (r < '0' || r > '9') && (r < 'a' || r > 'f') {
			return false
		}
	}
	for _, r := range instance {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// checkResultParent repeats the parent authority check using the binding
// stored at reservation. A missing waiter or command cannot publish bytes.
func (s *Service) checkResultParent(ctx context.Context, object store.PayloadObject) error {
	if object.RequestID == "" && object.ConnectionRef == "" {
		return nil
	}
	if object.RequestID == "" || object.EnrollmentGeneration == nil || *object.EnrollmentGeneration < 0 ||
		object.GrantGeneration == nil || object.RevocationGeneration == nil || object.DeviceRevocationGeneration == nil {
		return ErrForbidden
	}
	binding := ReserveRequest{
		HostID: object.HostID, DeviceID: object.DeviceID, SessionID: object.AppSession,
		ChannelID: object.ChannelID, RequestID: object.RequestID, ConnectionRef: object.ConnectionRef,
		Purpose:              whalereinv1.PayloadPurpose(whalereinv1.PayloadPurpose_value[object.Purpose]),
		EnrollmentGeneration: uint64(*object.EnrollmentGeneration), ExpiresAtUnixMs: object.ExpiresAt.UnixMilli(),
	}
	grant := store.AdmissionGrant{
		GrantGeneration: uint64(*object.GrantGeneration), RevocationGeneration: uint64(*object.RevocationGeneration),
		DeviceRevocationGeneration: uint64(*object.DeviceRevocationGeneration), EnrollmentGeneration: binding.EnrollmentGeneration,
	}
	session, _, err := s.reservationSession(ctx, binding, grant)
	if err != nil {
		return err
	}
	if session != object.AppSession {
		return ErrForbidden
	}
	return nil
}
