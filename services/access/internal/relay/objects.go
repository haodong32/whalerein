package relay

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"math"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// PrepareUpload authorizes one exact-length upload before the HTTP layer reads
// a single body byte. The returned target carries the reserved scope.
func (s *Service) PrepareUpload(ctx context.Context, req UploadRequest) (UploadTarget, error) {
	object, _, err := s.loadObject(ctx, req.ObjectRequest, auth.RelayAuthUpload, func(object store.PayloadObject) auth.RelayFields {
		return auth.RelayFields{
			RelayVersion:    req.RelayVersion,
			HostID:          object.HostID,
			ObjectID:        object.ObjectID,
			CiphertextBytes: uint64(object.Length),
			SHA256:          object.Digest,
			SignedAtUnixMs:  req.SignedAtUnixMs,
		}
	}, true, false, false, false)
	if err != nil {
		return UploadTarget{}, err
	}
	if s.mode != BackendAccessHTTP {
		return UploadTarget{}, fmt.Errorf("%w: direct uploads are not available for the s3 backend", ErrBackendMismatch)
	}
	if !req.HasContentLength {
		return UploadTarget{}, fmt.Errorf("%w: Content-Length is required", ErrInvalid)
	}
	if req.ContentLength != object.Length {
		return UploadTarget{}, fmt.Errorf("%w: Content-Length does not match the reservation", ErrConflict)
	}
	workspace := s.workspaceFor(ctx, object.HostID, object.DeviceID)
	if err := s.checkRelayBlock(ctx, workspace); err != nil {
		return UploadTarget{}, err
	}
	return UploadTarget{
		Ref: refFor(object), Length: object.Length, ObjectID: object.ObjectID,
		RequestID: object.RequestID, HostID: object.HostID, DeviceID: object.DeviceID,
		Workspace: workspace,
	}, nil
}

// Upload streams the caller's body through the payload service. The caller
// must already have capped it at the reserved length plus one.
func (s *Service) Upload(ctx context.Context, target UploadTarget, body io.Reader) (err error) {
	started := time.Now()
	read := &countingReader{reader: body}
	requestID := relayRequestID(target.RequestID, target.ObjectID)
	defer func() {
		// An access-http upload streams through this node, so the bytes the
		// payload service actually consumed belong to the relay meter.
		s.recordAccessHTTPRelay(target.Workspace, uint64(read.count), 0)
		outcome := relayOutcome(err)
		s.observeRelay(relayScope(target.HostID, target.DeviceID), requestID, target.ObjectID, observation.RelayUpload, outcome, read.count)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_upload", time.Since(started), string(outcome))
			s.metrics.ObserveAccessStageBytes("relay_upload", int64(read.count))
		}
	}()
	if !s.Enabled() {
		return ErrDisabled
	}
	if s.mode != BackendAccessHTTP {
		return fmt.Errorf("%w: direct uploads are not available for the s3 backend", ErrBackendMismatch)
	}
	if body == nil || target.Length <= 0 {
		return fmt.Errorf("%w: upload target is incomplete", ErrInvalid)
	}
	if err := s.checkRelayBlock(ctx, target.Workspace); err != nil {
		return err
	}
	return translate(s.backend.Write(ctx, target.Ref, read))
}

// Finish verifies the declared length and digest and publishes the staged
// object.
func (s *Service) Finish(ctx context.Context, req FinishRequest) (Object, error) {
	started := time.Now()
	object, hostFields, err := s.loadObject(ctx, req.ObjectRequest, auth.RelayAuthFinish, func(object store.PayloadObject) auth.RelayFields {
		return auth.RelayFields{
			RelayVersion:    req.RelayVersion,
			HostID:          object.HostID,
			ObjectID:        object.ObjectID,
			CiphertextBytes: req.CiphertextBytes,
			SHA256:          req.SHA256,
			SignedAtUnixMs:  req.SignedAtUnixMs,
		}
	}, true, false, false, false)
	if err != nil {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, err
	}
	releaseOnTransient := func(cause error) {
		s.releaseHostSignatureAfterTransientFailure(ctx, auth.RelayAuthFinish, hostFields, req.Signature, cause)
	}
	requestID := relayRequestID(object.RequestID, object.ObjectID)
	if err := s.checkResultParent(ctx, object); err != nil {
		releaseOnTransient(err)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, err
	}
	if req.CiphertextBytes != uint64(object.Length) {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, fmt.Errorf("%w: finish length does not match the reservation", ErrConflict)
	}
	if !bytes.Equal(req.SHA256, object.Digest) {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, ErrDigestMismatch
	}
	if err := s.validateFinishParts(object, req.CompletedParts); err != nil {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, err
	}
	// finish records the declared, authorized length before verification; the
	// verify stage records the digest-verified logical bytes exactly once.
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeOK, int(object.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeOK))
	}
	verifyStarted := time.Now()
	finished, err := s.backend.Finish(ctx, refFor(object), req.CompletedParts)
	if err != nil {
		translated := translate(err)
		releaseOnTransient(translated)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(verifyStarted), string(observation.OutcomeError))
		}
		return Object{}, translated
	}
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeOK, int(finished.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_verify", time.Since(verifyStarted), string(observation.OutcomeOK))
		s.metrics.ObserveAccessStageBytes("relay_verify", int64(finished.Length))
	}
	if attachmentPartPurpose(object) {
		// Publish the exact ciphertext length the backend accepted, never the
		// larger reservation bound.
		s.metrics.AttachmentReady(int64(finished.Length))
	}
	// Uploads are recorded, never charged to the object meter.
	s.recordUpload(s.workspaceFor(ctx, object.HostID, object.DeviceID), finished.Length, "finish")
	return objectResult(finished), nil
}

// validateFinishParts enforces the deployment-fixed completion shape. In
// access-http mode the local staged file is verified, so a completed-parts list
// is a caller contract error. In s3 mode the reported parts must reproduce the
// frozen manifest exactly, including non-empty provider ETags.
func (s *Service) validateFinishParts(object store.PayloadObject, parts []PartResult) error {
	if s.mode != BackendS3 {
		if len(parts) != 0 {
			// WIRE: a shape that does not match the configured deployment is
			// a backend mismatch; contract_mismatch is reserved for a part
			// list that disagrees with the frozen manifest.
			return fmt.Errorf("%w: completed parts are only valid for the s3 backend", ErrBackendMismatch)
		}
		return nil
	}
	manifest, err := decodePartManifest(object.PartManifest)
	if err != nil {
		return err
	}
	return validateCompletedParts(parts, manifest)
}

// Verify proves a stored object is still readable at the deployment backend
// and still has its reserved length. It uses the same Host object signature and
// object-loading path as Fetch but never opens a stream or issues a download
// plan, so the response carries no provider URL.
func (s *Service) Verify(ctx context.Context, req ObjectRequest) (err error) {
	started := time.Now()
	defer func() {
		if s.metrics != nil {
			// Every verify attempt, including authentication and rate-limit
			// failures, contributes exactly one bounded outcome.
			s.metrics.RelayVerifyOutcome(verifyOutcome(err))
		}
	}()
	// WIRE classifies verify as a Host-only provider check. A Device bearer
	// may fetch or delete its own object, but must not consume the Host verify
	// budget or probe provider state through this route.
	if strings.TrimSpace(req.BearerToken) != "" {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeError))
		}
		return ErrForbidden
	}
	object, _, err := s.loadObject(ctx, req, auth.RelayAuthObject, func(object store.PayloadObject) auth.RelayFields {
		return auth.RelayFields{
			RelayVersion:   req.RelayVersion,
			HostID:         object.HostID,
			ObjectID:       object.ObjectID,
			SignedAtUnixMs: req.SignedAtUnixMs,
		}
	}, true, true, false, false)
	if err != nil {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeError))
		}
		return err
	}
	requestID := relayRequestID(object.RequestID, object.ObjectID)
	isAttachment := attachmentPartPurpose(object)
	fail := func(result string, err error) error {
		if isAttachment {
			s.metrics.AttachmentVerified(result)
		}
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeError))
		}
		return err
	}
	// Only a published object can be named by a reference. A reserved, expired
	// or deleted row is indistinguishable from a missing provider object here.
	if object.State != store.PayloadReady {
		return fail("missing", ErrNotFound)
	}
	stat, err := s.backend.Stat(ctx, refFor(object))
	if err != nil {
		return fail("error", translate(err))
	}
	if !stat.Found {
		return fail("missing", ErrNotFound)
	}
	if stat.Length != object.Length {
		return fail("conflict", fmt.Errorf("%w: provider length does not match the object", ErrContractMismatch))
	}
	// Content, not only length, decides whether the stored object is still the
	// object the Host reserved. A provider that cannot prove a digest is
	// unverifiable, which is a conflict, never a success.
	if len(stat.SHA256) == 0 {
		return fail("unverifiable", fmt.Errorf("%w: provider has no content digest", ErrConflict))
	}
	if !bytes.Equal(stat.SHA256, object.Digest) {
		return fail("mismatch", ErrDigestMismatch)
	}
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeOK, int(stat.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeOK))
		s.metrics.ObserveAccessStageBytes("relay_verify", stat.Length)
	}
	if isAttachment {
		s.metrics.AttachmentVerified("found")
	}
	return nil
}

// Fetch rechecks authority and opens the exact ciphertext. The caller streams
// and closes the returned reader.
func (s *Service) Fetch(ctx context.Context, req ObjectRequest) (FetchResult, error) {
	started := time.Now()
	object, _, err := s.loadObject(ctx, req, auth.RelayAuthObject, func(object store.PayloadObject) auth.RelayFields {
		return auth.RelayFields{
			RelayVersion:   req.RelayVersion,
			HostID:         object.HostID,
			ObjectID:       object.ObjectID,
			SignedAtUnixMs: req.SignedAtUnixMs,
		}
	}, true, false, false, false)
	if err != nil {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, err
	}
	requestID := relayRequestID(object.RequestID, object.ObjectID)
	recordFetch := func(ok bool) {
		if attachmentPartPurpose(object) {
			s.metrics.AttachmentFetched(ok)
		}
	}
	recordPlan := func(ok bool) {
		if attachmentPartPurpose(object) {
			s.metrics.AttachmentPlanned(ok)
		}
	}
	// A query-scoped object is releasable only after its reply was issued.
	if object.RequestID != "" && object.ConnectionRef != "" && object.IssuedAt == nil {
		recordFetch(false)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, ErrForbidden
	}
	// A resolved ciphertext is one logical message body; serving an object
	// larger than the negotiated envelope would hand the receiver a body it
	// cannot accept. Enforce the same bound on reads as on reservations so a
	// legacy row or a shrunken profile is refused before any plan or stream.
	if s.config.EnvelopeBytes > 0 && uint64(object.Length) > s.config.EnvelopeBytes {
		if s.mode == BackendS3 {
			recordPlan(false)
		} else {
			recordFetch(false)
		}
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, fmt.Errorf("%w: object exceeds the transport envelope", ErrTooLarge)
	}
	workspace := s.workspaceFor(ctx, object.HostID, object.DeviceID)
	if s.mode == BackendS3 {
		if err := s.checkObjectBlock(ctx, workspace); err != nil {
			recordPlan(false)
			s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
			}
			return FetchResult{}, err
		}
		plan, err := s.backend.Plan(ctx, refFor(object))
		if err != nil {
			recordPlan(false)
			s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
			}
			return FetchResult{}, translate(err)
		}
		if err := s.normalizePlan(&plan, object); err != nil {
			recordPlan(false)
			s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
			}
			return FetchResult{}, err
		}
		// The plan is the point at which Cloud's object quota is charged for
		// this (object, device) inside the presign TTL. A repeated plan does not
		// charge again and never revokes an already-issued signed URL.
		s.chargeObjectPlan(ctx, object, workspace)
		// A direct-read plan is not a completed download: count it separately
		// and let the caller's provider GET be the download signal.
		recordPlan(true)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeOK, int(object.Length))
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeOK))
			s.metrics.ObserveAccessStageBytes("relay_fetch", object.Length)
		}
		return FetchResult{
			Plan:            &plan,
			Mode:            BackendS3,
			OwnerNodeID:     object.OwnerID,
			Length:          object.Length,
			Digest:          append([]byte(nil), object.Digest...),
			ExpiresAtUnixMs: plan.ExpiresAt.UnixMilli(),
		}, nil
	}
	if err := s.checkRelayBlock(ctx, workspace); err != nil {
		recordFetch(false)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, err
	}
	reader, opened, err := s.backend.Open(ctx, refFor(object))
	if err != nil {
		recordFetch(false)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, translate(err)
	}
	// Count the download only when the body is fully delivered. A plan or an
	// opened stream is not yet a successful fetch.
	body := s.trackDownload(object, reader, workspace)
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeOK, int(opened.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeOK))
		s.metrics.ObserveAccessStageBytes("relay_fetch", int64(opened.Length))
	}
	return FetchResult{
		Body:            body,
		Mode:            BackendAccessHTTP,
		OwnerNodeID:     opened.OwnerID,
		Length:          opened.Length,
		Digest:          append([]byte(nil), opened.Digest...),
		ExpiresAtUnixMs: opened.ExpiresAt.UnixMilli(),
	}, nil
}

// verifyOutcome maps one verify error onto a bounded metric label.
func verifyOutcome(err error) string {
	switch {
	case err == nil:
		return "found"
	case errors.Is(err, ErrUnauthorized):
		return "unauthorized"
	case errors.Is(err, ErrForbidden):
		return "forbidden"
	case errors.Is(err, ErrNotFound):
		return "not_found"
	case errors.Is(err, ErrRateLimited):
		return "rate_limited"
	case errors.Is(err, ErrDigestMismatch):
		return "mismatch"
	case errors.Is(err, ErrConflict), errors.Is(err, ErrContractMismatch):
		return "conflict"
	default:
		return "error"
	}
}

// downloadTracker reports one completed attachment download exactly once. A
// reader closed before EOF is a failed download; the reservation metadata is
// what makes the counting attachment-scoped.
type downloadTracker struct {
	io.ReadCloser
	expected int64
	read     int64
	done     bool
	metrics  *diagnostics.Metrics
}

func (d *downloadTracker) Read(buffer []byte) (int, error) {
	n, err := d.ReadCloser.Read(buffer)
	d.read += int64(n)
	if errors.Is(err, io.EOF) {
		d.finish(d.read == d.expected)
	}
	return n, err
}

func (d *downloadTracker) Close() error {
	d.finish(false)
	return d.ReadCloser.Close()
}

func (d *downloadTracker) finish(ok bool) {
	if d.done {
		return
	}
	d.done = true
	d.metrics.AttachmentFetched(ok)
}

// trackDownload wraps a local ciphertext stream so the fetch counter measures
// bytes actually delivered, not a plan or opened descriptor.
func (s *Service) trackDownload(object store.PayloadObject, body io.ReadCloser, workspace string) io.ReadCloser {
	// access-http object bytes stream through Access, so they belong to the
	// relay meter, not the object meter. An S3 plan never reaches this helper.
	wrapped := body
	if s.meter != nil && workspace != "" {
		wrapped = &relayStreamMeter{ReadCloser: wrapped, workspace: workspace, meter: s.meter}
	}
	if !attachmentPartPurpose(object) || s.metrics == nil {
		return wrapped
	}
	return &downloadTracker{ReadCloser: wrapped, expected: object.Length, metrics: s.metrics}
}

// normalizePlan validates the provider plan against the authoritative object
// row and caps its lifetime by the object deadline. A plan that disagrees with
// the verified length or digest is a contract failure, never a fallback.
func (s *Service) normalizePlan(plan *DownloadPlan, object store.PayloadObject) error {
	if plan == nil || strings.TrimSpace(plan.URL) == "" {
		return fmt.Errorf("%w: provider returned no download plan", ErrProviderUnavailable)
	}
	if plan.Length != 0 && plan.Length != object.Length {
		return fmt.Errorf("%w: plan length does not match the object", ErrContractMismatch)
	}
	if len(plan.Digest) != 0 && !bytes.Equal(plan.Digest, object.Digest) {
		return fmt.Errorf("%w: plan digest does not match the object", ErrContractMismatch)
	}
	if plan.ExpiresAt.IsZero() || object.ExpiresAt.Before(plan.ExpiresAt) {
		plan.ExpiresAt = object.ExpiresAt
	}
	if !plan.ExpiresAt.After(s.now()) {
		return ErrExpired
	}
	plan.Length = object.Length
	plan.Digest = append([]byte(nil), object.Digest...)
	return nil
}

// Delete cancels one object. It is idempotent for the same authorized scope and
// deliberately allowed after grant revocation or an attachment-scope fence so a
// caller can always clean up its own ciphertext. Deletion returns no object
// contents; the owner, authentication, object-id, expiry-tolerant and backend
// checks still apply.
func (s *Service) Delete(ctx context.Context, req ObjectRequest) (DeleteResult, error) {
	object, _, err := s.loadObject(ctx, req, auth.RelayAuthObject, func(object store.PayloadObject) auth.RelayFields {
		return auth.RelayFields{
			RelayVersion:   req.RelayVersion,
			HostID:         object.HostID,
			ObjectID:       object.ObjectID,
			SignedAtUnixMs: req.SignedAtUnixMs,
		}
	}, false, false, true, true)
	if err != nil {
		return DeleteResult{}, err
	}
	live := (object.State == store.PayloadReserved || object.State == store.PayloadReady) &&
		object.ExpiresAt.After(s.now())
	if err := s.backend.Cancel(ctx, refFor(object)); err != nil {
		translated := translate(err)
		// A concurrent cleanup can remove the row between the metadata read
		// and the cancel. The exact scope is already terminal, so the repeated
		// call is an idempotent no-op.
		if errors.Is(translated, ErrNotFound) {
			return DeleteResult{Cancelled: false}, nil
		}
		return DeleteResult{}, translated
	}
	return DeleteResult{Cancelled: live}, nil
}

// Recover reconciles attempts whose provider outcome was not confirmed. It is
// idempotent and bounded; startup wiring calls it before serving traffic.
func (s *Service) Recover(ctx context.Context) error {
	if !s.Enabled() || s.backend == nil {
		return ErrDisabled
	}
	return translate(s.backend.Recover(ctx))
}

// Cleanup runs one bounded cleanup pass through the active backend.
func (s *Service) Cleanup(ctx context.Context) error {
	if !s.Enabled() || s.backend == nil {
		return ErrDisabled
	}
	return translate(s.backend.Cleanup(ctx))
}

// loadObject performs the checks shared by every object route: epoch, owner,
// object id, authentication, expiry, attachment fence and (optionally) the bound
// grant revisions. For Host-authority callers, buildFields constructs the
// operation-specific canonical fields; loadObject verifies the signature and
// automatically releases it on any subsequent transient error before returning,
// returning the verified fields so callers with post-load mutations (Finish)
// can reuse them. Only Delete sets allowExpired and allowFenced: an expired row
// is already terminal, so deleting it remains an idempotent no-op while every
// read, verify, finish and upload still refuses it; an attachment-scope fence
// blocks those same reads, verification and publication (upload preparation and
// finish), but deletion is cleanup-only (no contents are returned and authority
// is unchanged) so the owner can still release its reservation after a fence.
func (s *Service) loadObject(ctx context.Context, req ObjectRequest, hostPurpose string, buildFields func(store.PayloadObject) auth.RelayFields, requireGrant, limitVerify, allowExpired, allowFenced bool) (loaded store.PayloadObject, hostFields *auth.RelayFields, retErr error) {
	var verifiedFields *auth.RelayFields
	defer func() {
		if retErr != nil {
			s.releaseHostSignatureAfterTransientFailure(ctx, hostPurpose, verifiedFields, req.Signature, retErr)
		}
	}()
	if !s.Enabled() {
		return store.PayloadObject{}, nil, ErrDisabled
	}
	if req.RelayVersion != Epoch {
		return store.PayloadObject{}, nil, ErrEpoch
	}
	if err := s.checkOwner(req.OwnerNode); err != nil {
		return store.PayloadObject{}, nil, err
	}
	if !objectIDPattern.MatchString(req.ObjectID) {
		return store.PayloadObject{}, nil, fmt.Errorf("%w: object id must be 32 lowercase hex digits", ErrInvalid)
	}
	useDevice := strings.TrimSpace(req.BearerToken) != ""
	if !useDevice && len(req.Signature) == 0 {
		return store.PayloadObject{}, nil, ErrUnauthorized
	}
	// Authenticate a Device bearer before touching the store: an invalid
	// credential must answer the same way whether or not the object exists.
	var identity auth.Identity
	if useDevice {
		resolved, err := s.auth.AuthenticateDeviceToken(ctx, req.BearerToken)
		if err != nil {
			return store.PayloadObject{}, nil, translateAuth(err)
		}
		identity = resolved
	}
	object, err := s.store.GetPayload(ctx, req.ObjectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			if useDevice {
				return store.PayloadObject{}, nil, ErrNotFound
			}
			if strings.TrimSpace(req.HostID) != "" {
				// A Host that names itself can be authenticated before the row
				// is known to exist. Only then does a completely missing row
				// answer 404, which lets the Host repair a lost cache entry.
				// An unauthenticated or anonymous Host keeps the uniform 401,
				// so object existence never leaks to a caller without a key.
				if err := s.verifyHost(ctx, auth.RelayAuthObject, req, auth.RelayFields{
					RelayVersion:   req.RelayVersion,
					HostID:         req.HostID,
					ObjectID:       req.ObjectID,
					SignedAtUnixMs: req.SignedAtUnixMs,
				}); err != nil {
					return store.PayloadObject{}, nil, err
				}
				if limitVerify && !s.allowVerify(req.HostID) {
					return store.PayloadObject{}, nil, ErrRateLimited
				}
				return store.PayloadObject{}, nil, ErrNotFound
			}
			// A Host proof is verified against the key of the Host stored on
			// the object, so a missing object cannot be authenticated without
			// first learning that it exists. Answer every unauthenticated Host
			// request the same way to keep object existence out of the status.
			return store.PayloadObject{}, nil, ErrUnauthorized
		}
		return store.PayloadObject{}, nil, err
	}
	if useDevice {
		if err := s.checkDeviceScope(ctx, identity, object); err != nil {
			return store.PayloadObject{}, nil, err
		}
	} else {
		fields := buildFields(object)
		if err := s.verifyHost(ctx, hostPurpose, req, fields); err != nil {
			return store.PayloadObject{}, nil, err
		}
		verifiedFields = &fields
	}
	// The budget applies only after authentication and is shared by found and
	// missing objects, so a drained budget never distinguishes existence.
	if limitVerify && !s.allowVerify(object.HostID) {
		return store.PayloadObject{}, nil, ErrRateLimited
	}
	if !allowExpired && !object.ExpiresAt.After(s.now()) {
		return store.PayloadObject{}, nil, ErrExpired
	}
	if !allowFenced {
		if err := s.checkAttachmentFence(ctx, object); err != nil {
			return store.PayloadObject{}, nil, err
		}
	}
	if requireGrant {
		if err := s.checkGrant(ctx, object); err != nil {
			return store.PayloadObject{}, nil, err
		}
	}
	// An object row belongs to exactly one backend. Rows from the other
	// deployment mode are refused rather than reinterpreted.
	if objectMode(object.Backend) != s.mode {
		return store.PayloadObject{}, nil, fmt.Errorf("%w: object belongs to the %s backend", ErrBackendMismatch, objectMode(object.Backend))
	}
	return object, verifiedFields, nil
}

// checkAttachmentFence rejects an attachment object reserved under a Host
// conversation scope that the Host has since fenced. The comparison is strictly
// less-than: an object reserved after the fence observed the new generation and
// stays readable. Objects with no scope are never fenced. Fetch, verify, upload
// preparation and finish enforce this fence; Delete bypasses it as same-scope
// cleanup and exposes no contents.
func (s *Service) checkAttachmentFence(ctx context.Context, object store.PayloadObject) error {
	if object.AttachmentScope == "" {
		return nil
	}
	current, err := s.store.AttachmentFenceGeneration(ctx, object.HostID, object.AttachmentScope)
	if err != nil {
		return err
	}
	if object.AttachmentFenceGeneration < current {
		return fmt.Errorf("%w: attachment scope was fenced", ErrForbidden)
	}
	return nil
}

// Fence advances the Host-scoped attachment fence. It authenticates the Host
// relay signature before writing anything, so a caller without the Host key can
// neither bump nor observe a generation.
func (s *Service) Fence(ctx context.Context, req FenceRequest) error {
	if !s.Enabled() {
		return ErrDisabled
	}
	if req.RelayVersion != Epoch {
		return ErrEpoch
	}
	if !identifier.ValidHostID(req.HostID) {
		return fmt.Errorf("%w: host id is invalid", ErrInvalid)
	}
	if err := validUTF8Component("attachment scope", req.Scope, 256); err != nil {
		return err
	}
	if req.Scope == "" {
		return fmt.Errorf("%w: attachment scope is required", ErrInvalid)
	}
	if len(req.Signature) == 0 {
		return ErrUnauthorized
	}
	fields := auth.RelayFields{
		HostID:          req.HostID,
		AttachmentScope: req.Scope,
		SignedAtUnixMs:  req.SignedAtUnixMs,
	}
	return s.withRelaySignature(ctx, auth.RelayAuthFence, fields, req.Signature, func() (bool, error) {
		// The budget applies only after authentication: a caller without the
		// Host key still sees the uniform 401 and never a 429.
		if !s.allowFence(req.HostID) {
			return true, ErrFenceRateLimited
		}
		if _, err := s.store.BumpAttachmentFence(ctx, req.HostID, req.Scope, s.now(), s.config.FenceMaxPerHost); err != nil {
			return true, err
		}
		return false, nil
	})
}

// withRelaySignature authenticates one Host relay signature and runs fn. When
// fn reports that its error left no durable side effect (releaseOnErr == true),
// the consumed signature is released on a bounded detached context so the
// identical signed request can be retried after a transient failure.
// releaseHostSignatureAfterTransientFailure releases a consumed Host relay
// signature when an object route failed on a transient store/context error
// before any durable mutation. The route authenticated the signature before the
// fallible read (fence, grant, store), so without the release the Host's retry
// of the identical signed request would be rejected as a replay.
func (s *Service) releaseHostSignatureAfterTransientFailure(ctx context.Context, purpose string, fields *auth.RelayFields, signature []byte, err error) {
	if fields == nil || !retryableRelayMutationFailure(err) {
		return
	}
	_ = s.releaseRelaySignature(ctx, purpose, *fields, signature)
}

func (s *Service) withRelaySignature(
	ctx context.Context,
	purpose string,
	fields auth.RelayFields,
	signature []byte,
	fn func() (releaseOnErr bool, err error),
) error {
	if err := s.auth.AuthenticateRelayRequest(ctx, purpose, fields, signature); err != nil {
		return translateAuth(err)
	}
	releaseOnErr, err := fn()
	if err != nil && releaseOnErr {
		_ = s.releaseRelaySignature(ctx, purpose, fields, signature)
	}
	return err
}

func (s *Service) releaseRelaySignature(ctx context.Context, purpose string, fields auth.RelayFields, signature []byte) error {
	releaseCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
	defer cancel()
	return s.auth.ReleaseRelaySignature(releaseCtx, purpose, fields, signature)
}

// retryableRelayMutationFailure reports a transient backend/store/context
// failure that left no durable relay state and may safely release a consumed
// one-time Host signature for retry.
func retryableRelayMutationFailure(err error) bool {
	return errors.Is(err, store.ErrUnavailable) ||
		errors.Is(err, ErrProviderUnavailable) ||
		errors.Is(err, context.Canceled) ||
		errors.Is(err, context.DeadlineExceeded)
}

func (s *Service) verifyHost(ctx context.Context, purpose string, req ObjectRequest, fields auth.RelayFields) error {
	if len(req.Signature) == 0 {
		return ErrUnauthorized
	}
	if err := s.auth.AuthenticateRelayRequest(ctx, purpose, fields, req.Signature); err != nil {
		return translateAuth(err)
	}
	return nil
}

// checkDeviceScope binds a Device caller to the stored reservation. A Device
// can never read another Device's object, and a session-bound object requires
// the same managed session.
//
// An ATTACHMENT_PART is the one exception: the Host reserved the part under its
// login session, but the CLI presents a Device bearer that is not session
// scoped. The part stays bound to the same Host, Device and live grant
// revisions, so the Device may read exactly that attachment part. Every other
// purpose keeps the strict session equality, and no Host signature is needed on
// the bearer path.
func (s *Service) checkDeviceScope(ctx context.Context, identity auth.Identity, object store.PayloadObject) error {
	if object.DeviceID == "" || identity.DeviceID != object.DeviceID {
		return ErrForbidden
	}
	if (object.RequestID != "" || object.AppSession != "") &&
		identity.SessionID != object.AppSession &&
		!attachmentPartObject(object) {
		return ErrForbidden
	}
	if err := s.auth.AuthorizeHost(ctx, identity, object.HostID); err != nil {
		return translateAuth(err)
	}
	return nil
}

// attachmentPartPurpose recognizes an attachment-part occurrence by purpose
// alone. Operational metrics use this broad test so a malformed attachment row
// still contributes to the attachment counters; authorization keeps the
// stricter attachmentPartObject rule below.
func attachmentPartPurpose(object store.PayloadObject) bool {
	return object.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
}

// attachmentPartObject recognizes a stored attachment-part occurrence. It never
// has a query request id; a row that claims one keeps the strict session rule.
func attachmentPartObject(object store.PayloadObject) bool {
	return object.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String() &&
		object.PartID != "" &&
		object.RequestID == ""
}

// activeGrant reads the authoritative grant row, requires it to be active and
// returns it so the reservation can pin every revision.
func (s *Service) activeGrant(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	grant, err := s.store.AdmissionGrantFor(ctx, hostID, deviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return store.AdmissionGrant{}, ErrForbidden
		}
		return store.AdmissionGrant{}, err
	}
	if !grant.Active || grant.HostID != hostID || grant.DeviceID != deviceID {
		return store.AdmissionGrant{}, ErrForbidden
	}
	return grant, nil
}

// enrollmentAuthority reports whether an object's frozen enrollment generation
// still matches the live admission grant. New reservations always record the
// admission grant's generation. A NULL value is a legacy row and matches only
// the standalone generation (0) or the initial managed enrollment (1); any
// superseded managed enrollment (>1) fences it so a legacy row cannot outlive
// a Host re-enrollment.
func enrollmentAuthority(object store.PayloadObject, grant store.AdmissionGrant) bool {
	if object.EnrollmentGeneration == nil {
		return grant.EnrollmentGeneration <= 1
	}
	return *object.EnrollmentGeneration >= 0 &&
		uint64(*object.EnrollmentGeneration) == grant.EnrollmentGeneration
}

// checkGrant rechecks the current revisions on every ciphertext release. A
// mismatch means the original grant was revoked or re-granted; the old
// reference stays fenced and no bytes are released.
func (s *Service) checkGrant(ctx context.Context, object store.PayloadObject) error {
	if object.GrantGeneration == nil || object.RevocationGeneration == nil || object.DeviceRevocationGeneration == nil {
		return ErrForbidden
	}
	if *object.GrantGeneration < 0 || *object.RevocationGeneration < 0 || *object.DeviceRevocationGeneration < 0 {
		return ErrForbidden
	}
	grant, err := s.store.AdmissionGrantFor(ctx, object.HostID, object.DeviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrForbidden
		}
		return err
	}
	if !grant.Active ||
		grant.GrantGeneration != uint64(*object.GrantGeneration) ||
		grant.RevocationGeneration != uint64(*object.RevocationGeneration) ||
		grant.DeviceRevocationGeneration != uint64(*object.DeviceRevocationGeneration) {
		return ErrForbidden
	}
	if !enrollmentAuthority(object, grant) {
		return ErrForbidden
	}
	return nil
}

func (s *Service) checkOwner(requested string) error {
	requested = strings.TrimSpace(requested)
	if requested == "" {
		return nil
	}
	if requested != s.config.owner() {
		return &WrongOwnerError{Requested: requested, Authoritative: s.config.owner()}
	}
	return nil
}

func refFor(object store.PayloadObject) payload.Ref {
	return payload.Ref{
		ObjectID:   object.ObjectID,
		HostID:     object.HostID,
		DeviceID:   object.DeviceID,
		AppSession: object.AppSession,
		ChannelID:  object.ChannelID,
		Purpose:    object.Purpose,
	}
}

func objectResult(object payload.Object) Object {
	return Object{
		ObjectID:        object.ObjectID,
		OwnerNodeID:     object.OwnerID,
		Purpose:         purposeValue(object.Purpose),
		CiphertextBytes: uint64(object.Length),
		SHA256:          append([]byte(nil), object.Digest...),
		ExpiresAtUnixMs: object.ExpiresAt.UnixMilli(),
	}
}

// purposeName is the wire enum name stored with the reservation. It is also
// the canonical reserve signature component, so a stored value always matches
// what the Host signed.
func purposeName(purpose whalereinv1.PayloadPurpose) string {
	if name, ok := whalereinv1.PayloadPurpose_name[int32(purpose)]; ok && purpose != 0 {
		return name
	}
	return ""
}

func purposeValue(name string) whalereinv1.PayloadPurpose {
	if value, ok := whalereinv1.PayloadPurpose_value[name]; ok {
		return whalereinv1.PayloadPurpose(value)
	}
	return whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_UNSPECIFIED
}

func int64Ptr(value uint64) *int64 {
	if value > math.MaxInt64 {
		return nil
	}
	converted := int64(value)
	return &converted
}

func newObjectID() (string, error) {
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return "", fmt.Errorf("relay object id: %w", err)
	}
	return hex.EncodeToString(raw), nil
}

func validUTF8Component(name, value string, max int) error {
	if len(value) > max {
		return fmt.Errorf("%w: %s is too long", ErrInvalid, name)
	}
	if strings.ContainsAny(value, "|\x00\r\n") {
		return fmt.Errorf("%w: %s contains an unsafe character", ErrInvalid, name)
	}
	for _, r := range value {
		if r < 0x20 || r == 0x7f {
			return fmt.Errorf("%w: %s contains a control character", ErrInvalid, name)
		}
	}
	return nil
}

// translate maps payload lifecycle errors onto the stable relay outcomes. Raw
// database errors pass through and are reported as internal errors.
func translate(err error) error {
	switch {
	case err == nil:
		return nil
	case errors.Is(err, payload.ErrDisabled):
		return ErrDisabled
	case errors.Is(err, payload.ErrInvalid):
		return fmt.Errorf("%w: payload request is invalid", ErrInvalid)
	case errors.Is(err, payload.ErrTooLarge):
		return ErrTooLarge
	case errors.Is(err, payload.ErrQuota), errors.Is(err, payload.ErrCapacity):
		return ErrQuota
	case errors.Is(err, payload.ErrHeadroom):
		return ErrPressure
	case errors.Is(err, payload.ErrDuplicate), errors.Is(err, payload.ErrNotReady),
		errors.Is(err, payload.ErrNotStaged), errors.Is(err, payload.ErrLengthMismatch),
		errors.Is(err, store.ErrConflict):
		return ErrConflict
	case errors.Is(err, payload.ErrNotFound), errors.Is(err, store.ErrNotFound):
		return ErrNotFound
	case errors.Is(err, payload.ErrExpired):
		return ErrExpired
	case errors.Is(err, payload.ErrForbidden), errors.Is(err, store.ErrPayloadScopeMismatch):
		return ErrForbidden
	case errors.Is(err, payload.ErrDigestMismatch):
		return ErrDigestMismatch
	case errors.Is(err, ErrBackendMismatch), errors.Is(err, ErrContractMismatch),
		errors.Is(err, ErrProviderUnavailable), errors.Is(err, ErrPendingVerification):
		return err
	case errors.Is(err, io.ErrUnexpectedEOF):
		// A client that stops before its declared Content-Length has not
		// completed the reserved upload; it is a conflict, not a server fault.
		return fmt.Errorf("%w: upload body ended early", ErrConflict)
	case errors.Is(err, context.DeadlineExceeded), errors.Is(err, context.Canceled):
		return ErrUnavailable
	default:
		return err
	}
}

// translateAuth maps the auth service's typed denials onto relay outcomes.
func translateAuth(err error) error {
	if err == nil {
		return nil
	}
	var denial *auth.AuthorityDenial
	if errors.As(err, &denial) {
		if denial.StatusCode == 503 {
			// Keep the typed denial alongside the relay outcome so the HTTP
			// boundary can emit the stable authority reason instead of a
			// generic unavailable status.
			return errors.Join(ErrUnavailable, denial)
		}
		return errors.Join(ErrForbidden, denial)
	}
	switch {
	case errors.Is(err, auth.ErrUnauthorized), errors.Is(err, auth.ErrSignatureExpired):
		// A signature outside the window is a bad Host signature on this
		// surface: the wire contract maps both to 401 unauthorized.
		return ErrUnauthorized
	case errors.Is(err, auth.ErrBadRequest):
		return fmt.Errorf("%w: %s", ErrInvalid, err.Error())
	case errors.Is(err, auth.ErrForbidden):
		return ErrForbidden
	case errors.Is(err, auth.ErrUnavailable):
		return ErrUnavailable
	default:
		return err
	}
}

// observeRelay emits one ciphertext object boundary. The object token is the
// scoped object identity; the request token is the parent when one exists and
// the object's own message identity for a pre-admission body.
func (s *Service) observeRelay(scope, request, object string, stage observation.RelayStage, outcome observation.Outcome, bytes int) {
	emitObjectFact(s.observation, scope, request, object, stage, outcome, bytes)
}

// emitObjectFact is shared by the HTTP relay service and the WebSocket stager.
// Both carry reference-route object boundaries; only the sink owner differs.
func emitObjectFact(sink *observation.Sink, scope, request, object string, stage observation.RelayStage, outcome observation.Outcome, bytes int) {
	if sink == nil {
		return
	}
	event := observation.RelayEvent{
		Scope: scope, Request: request, ObjectOp: object, Stage: stage, Route: observation.RouteReference, Outcome: outcome,
	}
	if bytes > 0 {
		event.Bytes = uint64(bytes)
		event.HasBytes = true
	}
	sink.Relay(event)
}

func relayRequestID(parent, object string) string {
	if parent != "" {
		return parent
	}
	return object
}

// countingReader counts physical bytes the payload service actually consumed
// from the request body. It never inspects content.
type countingReader struct {
	reader io.Reader
	count  int
}

func (r *countingReader) Read(buffer []byte) (int, error) {
	n, err := r.reader.Read(buffer)
	r.count += n
	return n, err
}

func relayOutcome(err error) observation.Outcome {
	return observation.OutcomeForError(err, ErrExpired)
}

// relayScope binds an object's parent request token to the authenticated
// host/device scope captured at reservation.
func relayScope(hostID, deviceID string) string {
	return observation.Scope(hostID, deviceID)
}
