package external

import (
	"context"
	"crypto/ed25519"
	"errors"
	"fmt"
	"sort"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// operationEnrollmentReady is the durable operation outcome recorded when
// HostReady advances an enrollment to ready. It belongs to the committed
// lifecycle: enrollment replay and operation status must treat it as
// committed, while the enrollment state itself carries readiness.
const operationEnrollmentReady = "enrollment_ready"

// operationEnrollmentDisabled is the durable operation outcome recorded when a
// Host removal disables an enrollment. It is a refusal of that operation: a
// replay must answer the disabled refusal, and operation status reports it as
// refused with reason enrollment_disabled.
const operationEnrollmentDisabled = "enrollment_disabled"

// Store is the persistence boundary the service needs.
type Store interface {
	AdmitOperation(ctx context.Context, operation store.ExternalOperation) (store.ExternalOperation, bool, error)
	EnrollHost(ctx context.Context, operation store.ExternalOperation, enrollment store.ExternalEnrollment) (store.ExternalEnrollment, string, bool, error)
	Enrollment(ctx context.Context, hostID string) (store.ExternalEnrollment, error)
	Operation(ctx context.Context, operationID string) (store.ExternalOperation, error)
	MarkEnrollmentReady(ctx context.Context, hostID string, at time.Time) (store.ExternalEnrollment, bool, error)
	DisableEnrollmentWithTarget(ctx context.Context, hostID, removalOperationID string, expected *store.RemovalTarget, at time.Time) (store.DisabledEnrollment, error)
	MarkRemovalEnforcedAt(ctx context.Context, removalOperationID string, applied *store.ConnectionRef, at time.Time) error
	// RecordForeignHostRemoval persists a host_removed tombstone for a Host
	// served by another node. It is a required Store method, not an optional
	// capability: a Store implementation that omits it fails to compile so a
	// delayed target bootstrap can never silently skip the removal fence.
	RecordForeignHostRemoval(ctx context.Context, hostID, removalOperationID string, target *store.RemovalTarget, at time.Time) error
	// TargetBootstrapRemovalCover reports whether a persisted removal fences a
	// target bootstrap for the original enrollment operation and revision. It
	// is required for the same compile-time fail-closed reason.
	TargetBootstrapRemovalCover(ctx context.Context, hostID, enrollmentOperationID, enrollmentRevision string) (bool, error)
	ReplaceHostCredential(ctx context.Context, operation store.ExternalOperation) (store.ExternalEnrollment, string, error)
	BootstrapHostCredential(ctx context.Context, operation store.ExternalOperation, bootstrap store.ExternalEnrollment) (store.ExternalEnrollment, string, error)
	ConsumeHostProofNonce(ctx context.Context, nonceHash []byte, purpose string, at time.Time) (bool, error)
}

// HostEnforcer applies the realtime side of a durable Host removal: local
// admission and the frozen WebSocket scope. It reports the connection instances
// Access confirmed so the receipt can record the applied evidence.
type HostEnforcer interface {
	DisableHostScope(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error)
}

// IssuedCredential is the one-time relay credential for a Host. It is never
// persisted in plaintext and is returned only by a committing call.
type IssuedCredential struct {
	HostID             string
	WSURL              string
	Username           string
	Password           string
	NodeID             string
	Incarnation        string
	AuthorityPublicKey []byte
}

// CredentialReplacement is the result of a scoped replacement. A committed
// replay returns the receipt without a credential.
type CredentialReplacement struct {
	Credential           IssuedCredential
	OperationID          string
	CredentialGeneration uint64
	CredentialIssued     bool
	State                string
	Revision             string
}

// RemovalTarget identifies the exact enrollment generation a caller intends to remove.
type RemovalTarget struct {
	WorkspaceID           string
	EnrollmentOperationID string
	EnrollmentRevision    string
}

// RemovalRequest is the optional durable removal target. Its zero value keeps
// the legacy bodyless behavior: Access applies the effective binding.
type RemovalRequest struct {
	RemovalOperationID string
	Target             *RemovalTarget
}

// RemovalReceipt is the credential-free outcome of one Host removal.
type RemovalReceipt struct {
	State              string
	RemovalOperationID string
	Target             RemovalTarget
	DisabledAt         time.Time
	EnforcedAt         *time.Time
	Revocations        map[string]uint64
}

// RevocationCount reports the number of exact grant denials the removal owns.
func (r RemovalReceipt) RevocationCount() int { return len(r.Revocations) }

// ErrEnforcementUnavailable reports that the durable removal committed but the
// live live WebSocket enforcement could not be confirmed.
var ErrEnforcementUnavailable = errors.New("host enforcement is unavailable")

// Stable external refusals that are also exposed as typed wire reasons.
var (
	ErrDuplicateHost    = store.ErrDuplicateHost
	ErrOperationFenced  = store.ErrOperationFenced
	ErrOperationPending = store.ErrOperationPending
	ErrTargetMismatch   = store.ErrTargetMismatch
)

// Dependencies is the explicit construction contract for external account
// mode. A partial service is refused at startup instead of failing later with
// a nil dependency.
type Dependencies struct {
	Trust       Trust
	Store       Store
	WSURL       string
	NodeID      string
	Incarnation string
	// AuthorityPublicKey is the public key Hosts use to verify permits. It is
	// optional only for tests that never issue an enrollment credential.
	AuthorityPublicKey []byte

	HostEnforcer          HostEnforcer
	DevicePairing         DevicePairing
	DeviceGrants          DeviceGrantStore
	DeviceEnforcer        DeviceGrantEnforcer
	HostClientProbe       HostClientProbe
	DeviceSessions        DeviceSessionStore
	DeviceSessionEnforcer DeviceSessionEnforcer

	RequireDeviceSession bool
}

// Service implements external account mode.
type Service struct {
	deviceSessions       DeviceSessionStore
	sessionEnforcer      DeviceSessionEnforcer
	revocationFreshness  RevocationFreshness
	requireDeviceSession bool

	trust              Trust
	store              Store
	wsURL              string
	nodeID             string
	incarnation        string
	authorityPublicKey []byte
	enforcer           HostEnforcer
	now                func() time.Time
	devicePairing      DevicePairing
	deviceGrants       DeviceGrantStore
	deviceEnforcer     DeviceGrantEnforcer
	hostClientProbe    HostClientProbe
}

// Validate checks the complete external-mode construction contract. It is
// exported so startup wiring can fail before any listener or database work.
func (d Dependencies) Validate() error {
	var missing []string
	require := func(name string, present bool) {
		if !present {
			missing = append(missing, name)
		}
	}
	require("store", d.Store != nil)
	require("host enforcer", d.HostEnforcer != nil)
	require("device pairing", d.DevicePairing != nil)
	require("device grants", d.DeviceGrants != nil)
	require("device grant enforcer", d.DeviceEnforcer != nil)
	require("host client probe", d.HostClientProbe != nil)
	require("device session store", d.DeviceSessions != nil)
	require("device session enforcer", d.DeviceSessionEnforcer != nil)
	if len(missing) > 0 {
		return fmt.Errorf("external: missing required dependencies: %s", strings.Join(missing, ", "))
	}
	if len(d.AuthorityPublicKey) != 0 && len(d.AuthorityPublicKey) != ed25519.PublicKeySize {
		return fmt.Errorf("external: authority public key must be a %d-byte Ed25519 key", ed25519.PublicKeySize)
	}
	return nil
}

// New constructs the external-mode service after validating every required
// dependency. A partial service never starts.
func New(deps Dependencies) (*Service, error) {
	if err := deps.Validate(); err != nil {
		return nil, err
	}
	return &Service{
		trust:                deps.Trust,
		store:                deps.Store,
		wsURL:                deps.WSURL,
		nodeID:               deps.NodeID,
		incarnation:          deps.Incarnation,
		authorityPublicKey:   append([]byte(nil), deps.AuthorityPublicKey...),
		enforcer:             deps.HostEnforcer,
		devicePairing:        deps.DevicePairing,
		deviceGrants:         deps.DeviceGrants,
		deviceEnforcer:       deps.DeviceEnforcer,
		hostClientProbe:      deps.HostClientProbe,
		deviceSessions:       deps.DeviceSessions,
		sessionEnforcer:      deps.DeviceSessionEnforcer,
		requireDeviceSession: deps.RequireDeviceSession,
		now:                  func() time.Time { return time.Now().UTC() },
	}, nil
}

// EnrollHost admits one Host enrollment.
//
// It verifies the portable authorization and the Host's proof of possession,
// then admits the operation in its own committed transaction. A retry with the
// same payload returns the recorded status and no credential; a changed payload
// is a conflict. The relay credential is returned only by the committing call.
func (s *Service) EnrollHost(ctx context.Context, request *whalereinv1.HostEnrollmentRequest) (*whalereinv1.HostEnrollmentResponse, error) {
	auth := request.GetAuthorization()
	if err := s.trust.Verify(auth, PurposeHostEnrollment, s.now()); err != nil {
		return nil, err
	}
	if err := VerifyHostProof(auth, request); err != nil {
		return nil, err
	}

	// Legacy authorizations minted before operation ids existed still receive
	// a stable id so a retried request is reconciled instead of conflicting.
	operationID := operationIDFor(auth)
	existing, err := s.store.Enrollment(ctx, request.GetHostId())
	if err != nil && !errors.Is(err, store.ErrNotFound) {
		return nil, mapStoreError(fmt.Errorf("load enrollment: %w", err))
	}
	// A disabled generation is refused by the store unless this authorization
	// carries a strictly higher revision, in which case it starts the next
	// generation for the same Host identity.

	// Generations are allocated by Cloud under its Host lock and bound into
	// the signed authorization. Access never invents one: a missing revision
	// cannot name a generation.
	revision := auth.GetEnrollmentRevision()
	if revision == "" {
		return nil, fmt.Errorf("%w: enrollment revision is required", ErrAuthorizationMismatch)
	}
	if expected := auth.GetExpectedRevision(); expected != "" && existing.EnrollmentRevision != "" &&
		existing.EnrollmentRevision != expected {
		return nil, fmt.Errorf("%w: enrollment is at revision %s, not %s",
			ErrStaleRevision, existing.EnrollmentRevision, expected)
	}

	operation := store.ExternalOperation{
		OperationID:                operationID,
		AuthorizationID:            auth.GetAuthorizationId(),
		Purpose:                    PurposeHostEnrollment,
		WorkspaceID:                auth.GetWorkspaceId(),
		RegionID:                   auth.GetRegionId(),
		HostID:                     request.GetHostId(),
		PayloadDigest:              Digest(request),
		State:                      "operation_admitted",
		EnrollmentRevision:         revision,
		AuthorizationExpiresAt:     authorizationExpiresAt(auth),
		ExpectedWorkspaceID:        auth.GetWorkspaceId(),
		ExpectedEnrollmentRevision: auth.GetExpectedRevision(),
	}
	recorded, admitted, err := s.store.AdmitOperation(ctx, operation)
	if err != nil {
		return nil, mapStoreError(err)
	}
	if !admitted {
		switch recorded.Outcome {
		case store.OperationCommitted, operationEnrollmentReady:
			enrollment, loadErr := s.store.Enrollment(ctx, request.GetHostId())
			if loadErr != nil {
				return nil, mapStoreError(loadErr)
			}
			if enrollment.OperationID != recorded.OperationID {
				return nil, ErrOperationConflict
			}
			return &whalereinv1.HostEnrollmentResponse{Status: enrollmentStatus(enrollment)}, nil
		case store.OperationRefused:
			return nil, refusedStoreError(recorded)
		case store.OperationExpired:
			return nil, ErrAuthorizationExpired
		case store.OperationFenced:
			return nil, ErrOperationFenced
		case operationEnrollmentDisabled:
			return nil, ErrEnrollmentDisabled
		case store.OperationAdmitted:
			// Admission committed before a crash or a transient mutation
			// failure. Fall through to the mutation below: the store re-checks
			// the admitted row under the host lock and either completes it
			// (delivering the credential once) or reports the recorded outcome.
		default:
			return nil, ErrOperationPending
		}
	}

	enrollment := store.ExternalEnrollment{
		HostID:               request.GetHostId(),
		WorkspaceID:          auth.GetWorkspaceId(),
		EnrollmentRevision:   revision,
		HostSigningPublicKey: request.GetHostSigningPublicKey(),
		HostPqPublicKey:      request.GetHostPqPublicKey(),
		State:                "enrollment_pending",
	}
	recording, credential, committed, err := s.store.EnrollHost(ctx, operation, enrollment)
	if err != nil {
		return nil, mapStoreError(err)
	}

	response := &whalereinv1.HostEnrollmentResponse{Status: enrollmentStatus(recording)}
	if committed {
		response.Credential = &whalereinv1.HostCredential{
			HostId:             recording.HostID,
			WsUrl:              s.wsURL,
			Username:           "host:" + recording.HostID,
			Password:           credential,
			NodeId:             s.nodeID,
			Incarnation:        s.incarnation,
			AuthorityPublicKey: append([]byte(nil), s.authorityPublicKey...),
		}
	}
	return response, nil
}

// EnrollmentStatus reports one Host enrollment without any credential.
func (s *Service) EnrollmentStatus(ctx context.Context, hostID string) (*whalereinv1.HostEnrollmentStatus, error) {
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if err != nil {
		return nil, mapStoreError(err)
	}
	return enrollmentStatus(enrollment), nil
}

// EnrollmentRevocationCount reports how many Device grants the latest removal
// for this enrollment generation owns. It exposes only the count, never the
// revoked device identities or generations.
func (s *Service) EnrollmentRevocationCount(ctx context.Context, hostID string) (int, error) {
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if err != nil {
		return 0, mapStoreError(err)
	}
	return enrollment.RevocationCount, nil
}

func enrollmentStatus(enrollment store.ExternalEnrollment) *whalereinv1.HostEnrollmentStatus {
	status := &whalereinv1.HostEnrollmentStatus{
		HostId:                       enrollment.HostID,
		WorkspaceId:                  enrollment.WorkspaceID,
		EnrollmentRevision:           enrollment.EnrollmentRevision,
		State:                        enrollmentState(enrollment.State),
		OperationId:                  enrollment.OperationID,
		HostSigningPublicKey:         enrollment.HostSigningPublicKey,
		HostPqPublicKey:              enrollment.HostPqPublicKey,
		CurrentCredentialOperationId: enrollment.CurrentCredentialOperationID,
		CredentialGeneration:         enrollment.CredentialGeneration,
		RemovalState:                 removalState(enrollment),
		RemovalOperationId:           enrollment.RemovalOperationID,
	}
	if enrollment.RemovalEnforcedAt != nil {
		status.RemovalEnforcedAtUnixMs = enrollment.RemovalEnforcedAt.UnixMilli()
	}
	return status
}

func removalState(enrollment store.ExternalEnrollment) string {
	if enrollment.RemovalState != "" {
		return enrollment.RemovalState
	}
	if enrollment.DisabledAt != nil || enrollment.State == "enrollment_disabled" {
		return "disabled"
	}
	return "none"
}

// EnrollmentStatusForHost reports one enrollment to the original Host after it
// proves possession of the current enrollment signing key. A disabled or
// enforced binding still returns authoritative removal fields; only a failed
// proof is refused. The result never contains a credential or transport
// password.
func (s *Service) EnrollmentStatusForHost(ctx context.Context, hostID string, proof HostOwnershipProof) (*whalereinv1.HostEnrollmentStatus, error) {
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if err != nil {
		return nil, mapStoreError(err)
	}
	// The Host may sign the recorded operation id or an empty subject when it
	// lost the original reply. Both are bound to this enrollment.
	if err := s.verifyHostOwnership(ctx, enrollment, proof, PurposeEnrollmentStatus,
		[]string{enrollment.OperationID, ""}); err != nil {
		return nil, err
	}
	return enrollmentStatus(enrollment), nil
}

// RecoverCredential replaces one enrollment credential after the Host proves
// possession and presents a fresh, purpose-bound Cloud authorization. The new
// credential is returned exactly once; a same-payload replay returns a
// credential-free receipt, and a changed payload is a conflict.
func (s *Service) RecoverCredential(ctx context.Context, hostID string, auth *whalereinv1.ExternalAuthorization, proof HostOwnershipProof) (*CredentialReplacement, error) {
	if !identifier.ValidHostID(hostID) {
		return nil, ErrAuthorizationMismatch
	}
	if err := s.trust.Verify(auth, PurposeHostCredentialRecovery, s.now()); err != nil {
		return nil, err
	}
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if errors.Is(err, store.ErrNotFound) {
		// Multi-region idle migration lands on an Access node that has never
		// seen this Host. The signed target-scoped recovery authorization and
		// the Host proof are enough to bootstrap the enrollment without
		// copying the old node's database.
		return s.bootstrapTargetRecovery(ctx, hostID, auth, proof)
	}
	if err != nil {
		return nil, mapStoreError(err)
	}
	if enrollment.DisabledAt != nil || enrollment.State == "enrollment_disabled" {
		return nil, ErrEnrollmentDisabled
	}
	if auth.GetHostId() != hostID || auth.GetHostId() != enrollment.HostID {
		return nil, fmt.Errorf("%w: host id does not match the enrollment", ErrAuthorizationMismatch)
	}
	if auth.GetWorkspaceId() != enrollment.WorkspaceID {
		return nil, fmt.Errorf("%w: workspace does not match the enrollment", ErrAuthorizationMismatch)
	}
	if auth.GetEnrollmentRevision() != enrollment.EnrollmentRevision {
		return nil, fmt.Errorf("%w: enrollment is at revision %s, not %s",
			ErrStaleRevision, enrollment.EnrollmentRevision, auth.GetEnrollmentRevision())
	}
	if auth.GetAuthorizationId() == "" {
		return nil, fmt.Errorf("%w: authorization id is required", ErrAuthorizationMismatch)
	}
	// A non-empty signed precondition marks a target-scoped recovery. Verify it
	// against an existing enrollment before consuming the proof nonce or
	// admitting the operation, so a differently bound local enrollment is
	// refused instead of rotated. The bootstrap path and the store conflict
	// guard cover a missing enrollment and an insert race respectively.
	if err := verifyExistingTargetRecoveryBinding(auth, enrollment); err != nil {
		return nil, err
	}
	if err := s.verifyHostOwnership(ctx, enrollment, proof, PurposeCredentialReplacement,
		[]string{auth.GetAuthorizationId()}); err != nil {
		return nil, err
	}

	operation := recoveryOperation(auth, hostID, enrollment.EnrollmentRevision)
	recorded, admitted, err := s.store.AdmitOperation(ctx, operation)
	if err != nil {
		return nil, mapStoreError(err)
	}
	if !admitted {
		switch recorded.Outcome {
		case store.OperationCommitted, operationEnrollmentReady:
			return &CredentialReplacement{
				OperationID:          recorded.OperationID,
				CredentialGeneration: recorded.CredentialGeneration,
				CredentialIssued:     recorded.CredentialIssued,
				State:                enrollment.State,
				Revision:             enrollment.EnrollmentRevision,
			}, nil
		case store.OperationRefused:
			return nil, refusedStoreError(recorded)
		case store.OperationExpired:
			return nil, ErrAuthorizationExpired
		case store.OperationFenced:
			return nil, ErrOperationFenced
		case operationEnrollmentDisabled:
			return nil, ErrEnrollmentDisabled
		case store.OperationAdmitted:
			// Admission committed before a crash or a transient mutation
			// failure. Fall through to the replacement below so the same
			// authorization can still deliver the one-time credential.
		default:
			return nil, ErrOperationPending
		}
	}

	recording, credential, err := s.store.ReplaceHostCredential(ctx, operation)
	if err != nil {
		return nil, mapStoreError(err)
	}
	return s.issuedCredentialReplacement(recording, credential, recorded.OperationID), nil
}

// issuedCredentialReplacement builds the one-time credential response from a
// committed replacement or bootstrap.
func (s *Service) issuedCredentialReplacement(recording store.ExternalEnrollment, credential, operationID string) *CredentialReplacement {
	return &CredentialReplacement{
		Credential: IssuedCredential{
			HostID:             recording.HostID,
			WSURL:              s.wsURL,
			Username:           "host:" + recording.HostID,
			Password:           credential,
			NodeID:             s.nodeID,
			Incarnation:        s.incarnation,
			AuthorityPublicKey: append([]byte(nil), s.authorityPublicKey...),
		},
		OperationID:          operationID,
		CredentialGeneration: recording.CredentialGeneration,
		CredentialIssued:     credential != "",
		State:                recording.State,
		Revision:             recording.EnrollmentRevision,
	}
}

// HandleHostReady advances one pending enrollment after a real HostReady. A
// Host that has no external enrollment (Standalone) is ignored, and a probe
// connection never reaches this path because probes cannot publish a result.
func (s *Service) HandleHostReady(ctx context.Context, hostID string) error {
	if hostID == "" {
		return fmt.Errorf("host id is required")
	}
	_, _, err := s.store.MarkEnrollmentReady(ctx, hostID, s.now())
	if errors.Is(err, store.ErrNotFound) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("mark enrollment ready: %w", err)
	}
	return nil
}

// DisableHost durably disables one enrollment through the legacy bodyless
// path. It returns the applied disabled_at.
func (s *Service) DisableHost(ctx context.Context, hostID string) (time.Time, error) {
	receipt, err := s.RemoveHost(ctx, hostID, RemovalRequest{})
	if err != nil {
		return time.Time{}, err
	}
	return receipt.DisabledAt, nil
}

// RemoveHost durably disables one enrollment, validates the optional frozen
// target, revokes its grants, and returns the pending or enforced receipt. A
// retry with the same removal operation id re-issues exactly the stored
// denials, and enforced_at is recorded only after a matching acknowledgement.
func (s *Service) RemoveHost(ctx context.Context, hostID string, request RemovalRequest) (RemovalReceipt, error) {
	disabled, err := s.store.DisableEnrollmentWithTarget(ctx, hostID, request.RemovalOperationID, (*store.RemovalTarget)(request.Target), s.now())
	if err != nil {
		return RemovalReceipt{}, mapStoreError(err)
	}
	receipt := RemovalReceipt{
		State:              "pending",
		RemovalOperationID: disabled.RemovalOperationID,
		Target:             RemovalTarget(disabled.Target),
		DisabledAt:         disabled.DisabledAt,
		EnforcedAt:         disabled.EnforcedAt,
		Revocations:        disabled.Revocations,
	}
	if disabled.EnforcedAt != nil {
		receipt.State = "enforced"
		return receipt, nil
	}
	if s.enforcer == nil {
		return receipt, fmt.Errorf("%w: no Host enforcement is configured", ErrEnforcementUnavailable)
	}
	scope := store.RevocationScope{
		HostID:               disabled.HostID,
		EnrollmentGeneration: disabled.Generation,
	}
	devices := make([]string, 0, len(disabled.Revocations))
	for deviceID := range disabled.Revocations {
		devices = append(devices, deviceID)
	}
	sort.Strings(devices)
	for _, deviceID := range devices {
		scope.Grants = append(scope.Grants, store.ScopeGrant{
			HostID:               disabled.HostID,
			DeviceID:             deviceID,
			EnrollmentGeneration: disabled.Generation,
			GrantGeneration:      disabled.Revocations[deviceID],
		})
	}
	enforcement, err := s.enforcer.DisableHostScope(ctx, scope)
	if err != nil {
		return receipt, fmt.Errorf("%w: %v", ErrEnforcementUnavailable, err)
	}
	enforcedAt := s.now()
	if err := s.store.MarkRemovalEnforcedAt(ctx, disabled.RemovalOperationID, enforcement.Primary(), enforcedAt); err != nil {
		return receipt, mapStoreError(fmt.Errorf("record removal enforcement: %w", err))
	}
	receipt.State = "enforced"
	receipt.EnforcedAt = &enforcedAt
	return receipt, nil
}

// verifyHostOwnership checks the scoped proof against the current enrollment
// signing key and consumes its nonce once. subjects holds the acceptable
// subject bindings; the first one that verifies wins.
func (s *Service) verifyHostOwnership(ctx context.Context, enrollment store.ExternalEnrollment, proof HostOwnershipProof, purpose string, subjects []string) error {
	if proof.HostID == "" || proof.HostID != enrollment.HostID {
		return fmt.Errorf("%w: host id does not match the enrollment", ErrAuthorizationMismatch)
	}
	if len(enrollment.HostSigningPublicKey) != ed25519.PublicKeySize {
		return fmt.Errorf("%w: the enrollment has no signing key", ErrAuthorizationMismatch)
	}
	now := s.now()
	seen := map[string]bool{}
	var lastErr error
	for _, subjectID := range subjects {
		if seen[subjectID] {
			continue
		}
		seen[subjectID] = true
		if err := VerifyHostOwnershipProof(ed25519.PublicKey(enrollment.HostSigningPublicKey), proof, purpose, subjectID, now); err != nil {
			lastErr = err
			continue
		}
		consumed, err := s.store.ConsumeHostProofNonce(ctx, HostProofNonceHash(proof.Nonce), purpose, now)
		if err != nil {
			return mapStoreError(fmt.Errorf("record host proof nonce: %w", err))
		}
		if !consumed {
			return ErrProofReplay
		}
		return nil
	}
	if lastErr == nil {
		lastErr = ErrProofInvalid
	}
	return lastErr
}

// OperationStatus reports one operation without any credential. This is the
// administrative read and is scoped by operation id only.
func (s *Service) OperationStatus(ctx context.Context, operationID string) (*whalereinv1.OperationStatus, error) {
	operation, err := s.store.Operation(ctx, operationID)
	if err != nil {
		return nil, mapStoreError(err)
	}
	return operationStatus(operation), nil
}

// OperationStatusForHost reports one operation to the original Host after it
// proves possession of the current enrollment signing key and binds the proof
// to the operation id. A foreign operation is refused without authoritative
// state. A missing operation is definitive only when the caller proves the
// authorization deadline has already passed; otherwise it stays pending.
func (s *Service) OperationStatusForHost(ctx context.Context, hostID, operationID string, authorizationExpiresAtUnixMs int64, proof HostOwnershipProof) (*whalereinv1.OperationStatus, error) {
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrAuthorizationMismatch
		}
		return nil, err
	}
	if err := s.verifyHostOwnership(ctx, enrollment, proof, PurposeOperationStatus, []string{operationID}); err != nil {
		return nil, err
	}
	operation, err := s.store.Operation(ctx, operationID)
	if errors.Is(err, store.ErrNotFound) {
		status := &whalereinv1.OperationStatus{OperationId: operationID}
		if authorizationExpiresAtUnixMs > 0 && s.now().UnixMilli() >= authorizationExpiresAtUnixMs {
			status.Outcome = store.OperationAbsent
			status.Reason = "no_admission_record"
		} else {
			status.Outcome = store.OperationPending
		}
		return status, nil
	}
	if err != nil {
		return nil, err
	}
	if operation.HostID != hostID {
		return nil, ErrAuthorizationMismatch
	}
	return operationStatus(operation), nil
}

func operationStatus(operation store.ExternalOperation) *whalereinv1.OperationStatus {
	status := &whalereinv1.OperationStatus{
		OperationId:           operation.OperationID,
		Purpose:               operation.Purpose,
		State:                 operationState(operation),
		WorkspaceId:           operation.WorkspaceID,
		HostId:                operation.HostID,
		EnrollmentRevision:    operation.EnrollmentRevision,
		AuthorizationId:       operation.AuthorizationID,
		PayloadDigest:         operation.PayloadDigest,
		Outcome:               operation.Outcome,
		Reason:                operation.Reason,
		CredentialGeneration:  operation.CredentialGeneration,
		CredentialIssued:      operation.CredentialIssued,
		CredentialOperationId: operation.CredentialOperationID,
	}
	if operation.Outcome == operationEnrollmentReady {
		status.Outcome = store.OperationCommitted
	}
	if operation.Outcome == operationEnrollmentDisabled {
		status.Outcome = store.OperationRefused
		if status.Reason == "" {
			status.Reason = operationEnrollmentDisabled
		}
	}
	if operation.Outcome == "" {
		// A legacy row before admission outcomes: keep the last known stored
		// state and report unknown rather than claiming committed.
		status.Outcome = store.OperationPending
	}
	if operation.CommittedAt != nil {
		status.CommittedAtUnixMs = operation.CommittedAt.UnixMilli()
	}
	if operation.UpdatedAt != nil {
		status.UpdatedAtUnixMs = operation.UpdatedAt.UnixMilli()
	}
	return status
}

func operationState(operation store.ExternalOperation) whalereinv1.OperationState {
	switch operation.Outcome {
	case store.OperationCommitted, operationEnrollmentReady:
		return whalereinv1.OperationState_operation_committed
	case store.OperationRefused, store.OperationExpired, store.OperationFenced, operationEnrollmentDisabled:
		return whalereinv1.OperationState_operation_refused
	default:
		return whalereinv1.OperationState_operation_pending
	}
}

func authorizationExpiresAt(auth *whalereinv1.ExternalAuthorization) *time.Time {
	if auth == nil || auth.GetExpiresAtUnixMs() <= 0 {
		return nil
	}
	value := time.UnixMilli(auth.GetExpiresAtUnixMs()).UTC()
	return &value
}

// mapStoreError maps the store's typed operation refusals onto the external
// contract errors while preserving the wire reason.
func mapStoreError(err error) error {
	switch {
	case err == nil:
		return nil
	case errors.Is(err, store.ErrAuthorizationExpired):
		return ErrAuthorizationExpired
	case errors.Is(err, store.ErrOperationFenced):
		return ErrOperationFenced
	case errors.Is(err, store.ErrOperationPending):
		return ErrOperationPending
	case errors.Is(err, store.ErrDuplicateHost):
		return ErrDuplicateHost
	case errors.Is(err, store.ErrEnrollmentDisabled):
		return ErrEnrollmentDisabled
	case errors.Is(err, store.ErrTargetMismatch):
		return ErrTargetMismatch
	case errors.Is(err, store.ErrOperationRefused):
		return ErrOperationConflict
	case errors.Is(err, store.ErrOperationConflict):
		return ErrOperationConflict
	case errors.Is(err, store.ErrConflict), errors.Is(err, store.ErrPairingFenced):
		return errors.Join(ErrOperationConflict, err)
	case errors.Is(err, store.ErrNotFound):
		return errors.Join(ErrNotFound, err)
	case errors.Is(err, store.ErrCloudGrantMissing):
		return errors.Join(ErrDeviceGrantMissing, err)
	case errors.Is(err, store.ErrUnavailable), errors.Is(err, store.ErrStorageFull), errors.Is(err, store.ErrCorrupt):
		// A busy, full or corrupt local store is retryable infrastructure, not
		// an authorization refusal. Preserve the store detail for logs while
		// classifying it as enforcement unavailable so every admission endpoint
		// and the WebSocket adapter answer 503 instead of 403/500.
		return fmt.Errorf("%w: %v", ErrEnforcementUnavailable, err)
	default:
		return err
	}
}

func refusedStoreError(operation store.ExternalOperation) error {
	switch operation.Reason {
	case "duplicate_host":
		return ErrDuplicateHost
	case "enrollment_disabled", "host_removed":
		return ErrEnrollmentDisabled
	default:
		return ErrOperationConflict
	}
}

func enrollmentState(value string) whalereinv1.EnrollmentState {
	switch value {
	case "enrollment_ready":
		return whalereinv1.EnrollmentState_enrollment_ready
	case "enrollment_disabled":
		return whalereinv1.EnrollmentState_enrollment_disabled
	default:
		return whalereinv1.EnrollmentState_enrollment_pending
	}
}
