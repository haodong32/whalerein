package relay

// Production adapter between the in-process WebSocket server and the
// deployment-selected object backend. The relay only asks for an opaque
// reference; this file owns scope, grant revisions, exact length/digest,
// expiry and staging through the relay Backend seam (local payload or S3). It
// never inspects ciphertext.

import (
	"bytes"
	"context"
	"crypto/md5"
	"crypto/sha256"
	"errors"
	"fmt"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// Staging sentinel errors.
var (
	ErrStagingUnavailable = errors.New("relay: payload staging is unavailable")
	ErrStagingFailed      = errors.New("relay: payload staging failed")
)

// StageRequest carries the exact opaque ciphertext Access is about to
// reference. It never contains plaintext, filenames or credentials.
type StageRequest struct {
	HostID     string
	DeviceID   string
	ChannelID  string
	SessionID  string
	RequestID  string
	Purpose    whalereinv1.PayloadPurpose
	PartID     string
	MessageID  string
	ExpiresAt  time.Time
	Ciphertext []byte
}

// StagerStore is the durable read seam. The payload service owns writes and
// the store owns all SQL.
type StagerStore interface {
	GetRequest(ctx context.Context, requestID string) (store.Request, error)
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
	GetPayload(ctx context.Context, objectID string) (store.PayloadObject, error)
	StalePayloadScopes(ctx context.Context, limit int) ([]store.PayloadObject, error)
}

// StagerConfig identifies this node and bounds staged lifetimes.
type StagerConfig struct {
	Enabled bool
	// Backend is the deployment-fixed object transport. Empty keeps
	// access-http for existing wiring. Relay and Stager must always agree.
	Backend       string
	NodeID        string
	OwnerID       string
	Retention     time.Duration
	CleanupBatch  int
	OperationTime time.Duration
	Metrics       *diagnostics.Metrics
	Observation   *observation.Sink
}

// Stager implements the requests PayloadChecker and owns exact-ciphertext
// staging through the relay Backend seam. It also serves the object-storage
// worker's stale-scope sweep; the WebSocket publish path does not call Stage.
type Stager struct {
	store   StagerStore
	backend Backend
	mode    BackendMode
	config  StagerConfig
	now     func() time.Time
}

// NewStagerWithBackend wires the deployment-selected physical backend. s3
// staging has no local payload service, so startup must call this constructor
// with the same Backend relay.New received.
func NewStagerWithBackend(store StagerStore, backend Backend, config StagerConfig) (*Stager, error) {
	mode, err := parseBackendMode(config.Backend)
	if err != nil {
		return nil, err
	}
	if backend != nil {
		if config.Backend != "" && backend.Mode() != mode {
			return nil, fmt.Errorf("relay stager: configured backend %q does not match adapter %q", mode, backend.Mode())
		}
		mode = backend.Mode()
	}
	if config.Enabled {
		if store == nil || backend == nil {
			return nil, errors.New("relay stager: store and a backend are required")
		}
		if strings.TrimSpace(config.NodeID) == "" {
			return nil, errors.New("relay stager: a node id is required")
		}
		if config.Retention <= 0 {
			return nil, errors.New("relay stager: a positive retention is required")
		}
	}
	if config.CleanupBatch <= 0 {
		config.CleanupBatch = 100
	}
	if config.OperationTime <= 0 {
		config.OperationTime = time.Minute
	}
	if config.Metrics == nil {
		config.Metrics = diagnostics.NewMetrics()
	}
	return &Stager{store: store, backend: backend, mode: mode, config: config, now: func() time.Time { return time.Now().UTC() }}, nil
}

// Enabled reports whether staging can succeed.
func (s *Stager) Enabled() bool { return s != nil && s.config.Enabled }

func (s *Stager) owner() string {
	if s.config.OwnerID != "" {
		return s.config.OwnerID
	}
	return s.config.NodeID
}

// Stage reserves the exact ciphertext, writes it, publishes it and returns the
// opaque reference only after the object is readable.
func (s *Stager) Stage(ctx context.Context, request StageRequest) (*whalereinv1.PayloadReference, error) {
	if !s.Enabled() || s.backend == nil || s.store == nil {
		return nil, ErrStagingUnavailable
	}
	if len(request.Ciphertext) == 0 {
		return nil, fmt.Errorf("%w: ciphertext is required", ErrStagingFailed)
	}
	digest := sha256.Sum256(request.Ciphertext)
	input := payload.ReserveInput{
		HostID:         request.HostID,
		DeviceID:       request.DeviceID,
		ChannelID:      request.ChannelID,
		Purpose:        purposeName(request.Purpose),
		PartID:         request.PartID,
		Length:         int64(len(request.Ciphertext)),
		ReservedBytes:  int64(len(request.Ciphertext)),
		Digest:         digest[:],
		ParentDeadline: request.ExpiresAt,
	}
	switch request.Purpose {
	case whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST,
		whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT:
		if request.RequestID == "" {
			return nil, fmt.Errorf("%w: request identity is required", ErrStagingFailed)
		}
		row, err := s.store.GetRequest(ctx, request.RequestID)
		if err != nil {
			return nil, stagingUnavailable(err)
		}
		if row.HostID != request.HostID || (request.DeviceID != "" && row.DeviceID != request.DeviceID) {
			return nil, fmt.Errorf("%w: request scope mismatch", ErrStagingFailed)
		}
		if row.Stamp == nil {
			return nil, fmt.Errorf("%w: request has no grant stamp", ErrStagingFailed)
		}
		input.DeviceID = row.DeviceID
		input.AppSession = row.DeviceSessionID
		input.RequestID = row.RequestID
		if input.ChannelID == "" {
			input.ChannelID = row.ChannelID
		} else if row.ChannelID != "" && input.ChannelID != row.ChannelID {
			return nil, fmt.Errorf("%w: request channel mismatch", ErrStagingFailed)
		}
		// A request/result body is scoped by its request identity only. The
		// relay also derives a composite message identity for the wire, but
		// payload admission accepts exactly one parent (request, message or
		// event); supplying both makes every reference-path body invalid.
		input.MessageID = ""
		// The parent's fixed deadline always wins over a later wire value.
		input.ParentDeadline = row.ExpiresAt
		input.GrantGeneration = int64Pointer(row.Stamp.GrantGeneration)
		input.RevocationGeneration = int64Pointer(row.Stamp.RevocationGeneration)
		input.DeviceRevocationGeneration = int64Pointer(row.Stamp.DeviceRevocationGeneration)
		input.EnrollmentGeneration = int64Pointer(row.Stamp.EnrollmentGeneration)
	case whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT:
		if request.DeviceID == "" || input.ChannelID == "" || request.MessageID == "" {
			return nil, fmt.Errorf("%w: event scope is incomplete", ErrStagingFailed)
		}
		grant, err := s.store.AdmissionGrantFor(ctx, request.HostID, request.DeviceID)
		if err != nil || !grant.Active {
			return nil, stagingUnavailable(err)
		}
		input.MessageID = request.MessageID
		input.GrantGeneration = int64Pointer(grant.GrantGeneration)
		input.RevocationGeneration = int64Pointer(grant.RevocationGeneration)
		input.DeviceRevocationGeneration = int64Pointer(grant.DeviceRevocationGeneration)
		input.EnrollmentGeneration = int64Pointer(grant.EnrollmentGeneration)
		if input.ParentDeadline.IsZero() {
			input.ParentDeadline = s.now().Add(s.config.Retention)
		}
	default:
		return nil, fmt.Errorf("%w: unsupported staging purpose", ErrStagingFailed)
	}
	if s.config.Retention > 0 {
		maxDeadline := s.now().UTC().Add(s.config.Retention)
		if input.ParentDeadline.IsZero() || input.ParentDeadline.After(maxDeadline) {
			input.ParentDeadline = maxDeadline
		}
	}
	parts, chunks, err := s.stageParts(request.Ciphertext)
	if err != nil {
		return nil, err
	}
	reserveStarted := time.Now()
	object, grants, err := s.backend.Reserve(ctx, input, parts)
	if err != nil {
		return nil, stagingUnavailable(err)
	}
	observationRequest := request.RequestID
	if observationRequest == "" {
		observationRequest = request.MessageID
	}
	s.observeStaged(relayScope(request.HostID, request.DeviceID), observationRequest, object.ObjectID, observation.RelayReserve, observation.OutcomeOK, int(object.Length))
	s.config.Metrics.ObserveAccessStage("relay_stage", time.Since(reserveStarted), string(observation.OutcomeOK))
	if object.Length > 0 {
		stageBytes := object.Length
		s.config.Metrics.ObserveAccessStageBytes("relay_stage", stageBytes)
	}
	ref := payload.Ref{
		ObjectID:   object.ObjectID,
		HostID:     object.HostID,
		DeviceID:   object.DeviceID,
		AppSession: object.AppSession,
		ChannelID:  object.ChannelID,
		Purpose:    object.Purpose,
	}
	uploadStarted := time.Now()
	var completed []PartResult
	if s.mode == BackendS3 {
		completed, err = s.uploadParts(ctx, grants, chunks)
	} else {
		err = s.backend.Write(ctx, ref, bytes.NewReader(request.Ciphertext))
	}
	if err != nil {
		s.observeStaged(relayScope(request.HostID, request.DeviceID), observationRequest, object.ObjectID, observation.RelayUpload, observation.OutcomeError, 0)
		s.config.Metrics.ObserveAccessStage("relay_upload", time.Since(uploadStarted), string(observation.OutcomeError))
		_ = s.backend.Cancel(ctx, ref)
		return nil, stagingUnavailable(err)
	}
	s.observeStaged(relayScope(request.HostID, request.DeviceID), observationRequest, object.ObjectID, observation.RelayUpload, observation.OutcomeOK, len(request.Ciphertext))
	s.config.Metrics.ObserveAccessStage("relay_upload", time.Since(uploadStarted), string(observation.OutcomeOK))
	s.config.Metrics.ObserveAccessStageBytes("relay_upload", int64(len(request.Ciphertext)))

	// finish records the declared staged length; verify records the
	// digest-verified logical bytes after the payload service publishes it.
	s.observeStaged(relayScope(request.HostID, request.DeviceID), observationRequest, object.ObjectID, observation.RelayFinish, observation.OutcomeOK, int(object.Length))
	s.config.Metrics.ObserveAccessStage("relay_finish", time.Since(uploadStarted), string(observation.OutcomeOK))
	verifyStarted := time.Now()
	finished, err := s.backend.Finish(ctx, ref, completed)
	if err != nil {
		s.observeStaged(relayScope(request.HostID, request.DeviceID), observationRequest, object.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		s.config.Metrics.ObserveAccessStage("relay_verify", time.Since(verifyStarted), string(observation.OutcomeError))
		// A pending completion may already exist at the provider. Aborting it
		// would destroy a possibly-confirmed object; leave it reserved and
		// charged for Recover to reconcile.
		if !errors.Is(err, ErrPendingVerification) {
			_ = s.backend.Cancel(ctx, ref)
		}
		return nil, stagingUnavailable(err)
	}
	s.observeStaged(relayScope(request.HostID, request.DeviceID), observationRequest, object.ObjectID, observation.RelayVerify, observation.OutcomeOK, int(finished.Length))
	s.config.Metrics.ObserveAccessStage("relay_verify", time.Since(verifyStarted), string(observation.OutcomeOK))
	s.config.Metrics.ObserveAccessStageBytes("relay_verify", int64(finished.Length))
	return &whalereinv1.PayloadReference{
		ObjectId:        finished.ObjectID,
		OwnerNodeId:     finished.OwnerID,
		CiphertextBytes: uint64(finished.Length),
		Sha256:          append([]byte(nil), finished.Digest...),
		ExpiresAtUnixMs: finished.ExpiresAt.UnixMilli(),
		Purpose:         request.Purpose,
	}, nil
}

// stagerS3PartBytes is the fixed direct-upload part size for Access-owned
// staging. The last part may be smaller; every other part is exactly this
// size, above the S3 multipart minimum.
const stagerS3PartBytes = 8 << 20

// stageParts splits Access-owned ciphertext into the declared ordered parts.
// access-http mode returns no partitions: the whole body is one staged file.
func (s *Stager) stageParts(ciphertext []byte) ([]PartIntent, [][]byte, error) {
	if s.mode != BackendS3 {
		return nil, nil, nil
	}
	count := (len(ciphertext) + stagerS3PartBytes - 1) / stagerS3PartBytes
	if count > maxObjectParts {
		return nil, nil, fmt.Errorf("%w: ciphertext needs %d direct parts", ws.ErrMessageBudget, count)
	}
	parts := make([]PartIntent, 0, count)
	chunks := make([][]byte, 0, count)
	for start := 0; start < len(ciphertext); start += stagerS3PartBytes {
		end := start + stagerS3PartBytes
		if end > len(ciphertext) {
			end = len(ciphertext)
		}
		chunk := ciphertext[start:end]
		sum := md5.Sum(chunk)
		parts = append(parts, PartIntent{
			Number: uint32(len(parts) + 1),
			Bytes:  int64(len(chunk)),
			MD5:    append([]byte(nil), sum[:]...),
		})
		chunks = append(chunks, chunk)
	}
	return parts, chunks, nil
}

// uploadParts sends each Access-owned part to its signed grant and collects the
// provider receipts. A grant that does not describe the declared part is a
// staging contract failure; neither path publishes a reference.
func (s *Stager) uploadParts(ctx context.Context, grants []PartGrant, chunks [][]byte) ([]PartResult, error) {
	if len(grants) != len(chunks) {
		return nil, fmt.Errorf("%w: part grant count does not match the declaration", ErrStagingFailed)
	}
	results := make([]PartResult, 0, len(chunks))
	for index, grant := range grants {
		if grant.Number != uint32(index+1) || grant.Bytes != int64(len(chunks[index])) {
			return nil, fmt.Errorf("%w: part grant does not match the declared part", ErrStagingFailed)
		}
		result, err := s.backend.UploadPart(ctx, grant, bytes.NewReader(chunks[index]))
		if err != nil {
			return nil, err
		}
		if result.Number != grant.Number || result.Bytes != grant.Bytes {
			return nil, fmt.Errorf("%w: part receipt does not match the declared part", ErrStagingFailed)
		}
		results = append(results, result)
	}
	return results, nil
}

// CheckPayload proves a reference is readable under the exact authorized scope
// without reading ciphertext. Request admission, result status and notices use
// it before advertising a reference.
func (s *Stager) CheckPayload(ctx context.Context, reference *whalereinv1.PayloadReference, scope store.PayloadCheckScope) error {
	if !s.Enabled() || s.store == nil {
		return payload.ErrDisabled
	}
	if reference == nil || !objectIDPattern.MatchString(reference.GetObjectId()) {
		return payload.ErrInvalid
	}
	if reference.GetOwnerNodeId() == "" || reference.GetOwnerNodeId() != s.owner() {
		return payload.ErrForbidden
	}
	object, err := s.store.GetPayload(ctx, reference.GetObjectId())
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return payload.ErrNotFound
		}
		return err
	}
	if objectMode(object.Backend) != s.mode {
		return payload.ErrForbidden
	}
	// A reference is only a lifecycle question for a caller whose identity,
	// digest and parent scope already match the stored object, so the binding
	// checks precede the state/expiry decision. payload.Check and the relay
	// object routes establish scope before reporting expiry or not-ready, and
	// WIRE classifies a foreign scope as forbidden rather than exposing the
	// object's lifecycle.
	if object.Length != int64(reference.GetCiphertextBytes()) ||
		!bytes.Equal(object.Digest, reference.GetSha256()) ||
		object.Purpose != purposeName(scope.Purpose) || reference.GetPurpose() != scope.Purpose {
		return payload.ErrForbidden
	}
	for _, check := range []struct{ expected, actual string }{
		{scope.HostID, object.HostID},
		{scope.DeviceID, object.DeviceID},
		{scope.AppSession, object.AppSession},
		{scope.ChannelID, object.ChannelID},
	} {
		if check.expected != "" && check.expected != check.actual {
			return payload.ErrForbidden
		}
	}
	// A scope that names a parent request requires the object to be bound to
	// that exact request. An object reserved without a parent (empty object
	// RequestID) must not satisfy a request-scoped result reference check.
	if scope.RequestID != "" && scope.RequestID != object.RequestID {
		return payload.ErrForbidden
	}
	// Report the same lifecycle meanings as payload.Check and the relay
	// object paths: a reservation whose upload is still in flight is not
	// ready (a retryable conflict), while any object past its expiry has a
	// permanently ended lifetime and must not be retried as "not ready".
	// A reserved object that outlived its retention can never be finished, so
	// it reports the same expired outcome as a ready object that elapsed.
	switch object.State {
	case store.PayloadReady:
		if !object.ExpiresAt.After(s.now()) {
			return payload.ErrExpired
		}
	case store.PayloadReserved:
		if !object.ExpiresAt.After(s.now()) {
			return payload.ErrExpired
		}
		return payload.ErrNotReady
	case store.PayloadExpired, store.PayloadDeleted:
		return payload.ErrExpired
	default:
		return payload.ErrNotFound
	}
	if object.GrantGeneration == nil || object.RevocationGeneration == nil || object.DeviceRevocationGeneration == nil {
		return payload.ErrForbidden
	}
	grant, err := s.store.AdmissionGrantFor(ctx, object.HostID, object.DeviceID)
	if err != nil {
		return payload.ErrForbidden
	}
	if !grant.Active ||
		grant.GrantGeneration != uint64(*object.GrantGeneration) ||
		grant.RevocationGeneration != uint64(*object.RevocationGeneration) ||
		grant.DeviceRevocationGeneration != uint64(*object.DeviceRevocationGeneration) {
		return payload.ErrForbidden
	}
	if !enrollmentAuthority(object, grant) {
		return payload.ErrForbidden
	}
	return nil
}

// SweepRevoked cancels a bounded batch of live objects whose original grant or
// managed session no longer authorizes release. Cancellation is best effort: a
// failure stays charged and is retried from the same durable scope.
func (s *Stager) SweepRevoked(ctx context.Context) (int, error) {
	if !s.Enabled() || s.store == nil || s.backend == nil {
		return 0, nil
	}
	ctx, cancel := context.WithTimeout(ctx, s.config.OperationTime)
	defer cancel()
	objects, err := s.store.StalePayloadScopes(ctx, s.config.CleanupBatch)
	if err != nil {
		return 0, err
	}
	cancelled := 0
	for _, object := range objects {
		if err := s.backend.Cancel(ctx, payload.Ref{
			ObjectID:   object.ObjectID,
			HostID:     object.HostID,
			DeviceID:   object.DeviceID,
			AppSession: object.AppSession,
			ChannelID:  object.ChannelID,
			Purpose:    object.Purpose,
		}); err != nil {
			continue
		}
		cancelled++
	}
	return cancelled, nil
}

// stagingUnavailable maps payload admission outcomes to the two stable relay
// failures: a size/quota refusal is payload_too_large, everything else is an
// explicit transport unavailability. Nothing is published on either path.
func stagingUnavailable(err error) error {
	if err == nil {
		return ws.ErrPeerTransportUnsupported
	}
	switch {
	case errors.Is(err, payload.ErrTooLarge), errors.Is(err, payload.ErrQuota),
		errors.Is(err, payload.ErrCapacity), errors.Is(err, payload.ErrHeadroom),
		// The s3 adapter translates its provider refusals into relay
		// sentinels before they reach this seam; both forms are the same
		// permanent payload_too_large class.
		errors.Is(err, ErrTooLarge), errors.Is(err, ErrQuota):
		return fmt.Errorf("%w: %w", ws.ErrMessageBudget, err)
	default:
		return fmt.Errorf("%w: %w", ws.ErrPeerTransportUnsupported, err)
	}
}

func int64Pointer(value uint64) *int64 {
	if value > uint64(^uint64(0)>>1) {
		return nil
	}
	converted := int64(value)
	return &converted
}

// observeStaged emits one staged-object boundary for the WebSocket relay, which
// has no HTTP object route. The route is always reference: an inline message
// never creates a relay object and therefore has no Access object interval.
func (s *Stager) observeStaged(scope, request, object string, stage observation.RelayStage, outcome observation.Outcome, bytes int) {
	emitObjectFact(s.config.Observation, scope, request, object, stage, outcome, bytes)
}
