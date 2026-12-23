package external

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"fmt"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// bootstrapTargetRecovery installs a target-node enrollment for an idle-Hub
// cross-node migration. Cloud signs a target-scoped host_credential_recovery
// authorization for an already-approved Host: audience and region bind the
// target node, workspace/host/revision/keys bind the current approved binding,
// and precondition carries the original enrollment operation id so the target
// reports the same operation to Cloud's BindingByEnrollment. The fresh
// authorization operation id still keys the recovery operation row and the
// credential generation.
//
// The Host proves possession of the authorization signing key with a
// credential_replacement proof whose subject is the authorization id. No local
// enrollment is required, which is the whole point of the zero-copy handoff;
// an existing enrollment is never overwritten by this path because
// RecoverCredential only calls it after the store reports ErrNotFound.
func (s *Service) bootstrapTargetRecovery(
	ctx context.Context,
	hostID string,
	auth *whalereinv1.ExternalAuthorization,
	proof HostOwnershipProof,
) (*CredentialReplacement, error) {
	enrollment, err := targetRecoveryEnrollment(auth, hostID)
	if err != nil {
		return nil, err
	}
	// A host_removed entry observed while this node had no local enrollment
	// leaves a durable tombstone. A delayed recovery authorization for the
	// removed enrollment must not recreate it; only a provably newer re-add
	// (different original operation and higher numeric revision) may bootstrap.
	// Store requires this method so the fence cannot be skipped by omission.
	covered, coverErr := s.store.TargetBootstrapRemovalCover(ctx, hostID,
		enrollment.OperationID, enrollment.EnrollmentRevision)
	if coverErr != nil {
		return nil, mapStoreError(coverErr)
	}
	if covered {
		return nil, fmt.Errorf("%w: host was removed; delayed target bootstrap refused", ErrEnrollmentDisabled)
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
			// A retry after a lost response returns the recorded receipt and
			// never a second credential. The enrollment must exist unless it
			// was evicted between commit and retry; the response still carries
			// the committed revision so Hub can classify the replay.
			state := "enrollment_pending"
			if current, loadErr := s.store.Enrollment(ctx, hostID); loadErr == nil &&
				current.OperationID == enrollment.OperationID &&
				current.EnrollmentRevision == enrollment.EnrollmentRevision {
				state = current.State
			}
			return &CredentialReplacement{
				OperationID:          recorded.OperationID,
				CredentialGeneration: recorded.CredentialGeneration,
				CredentialIssued:     recorded.CredentialIssued,
				State:                state,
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
			// failure. Fall through to the bootstrap below; the store
			// re-checks the admitted row and its removal fence under lock.
		default:
			return nil, ErrOperationPending
		}
	}

	recording, credential, err := s.store.BootstrapHostCredential(ctx, operation, enrollment)
	if err != nil {
		return nil, mapStoreError(err)
	}
	return s.issuedCredentialReplacement(recording, credential, recorded.OperationID), nil
}

// targetRecoveryEnrollment validates the signed scope needed to create a
// target-node enrollment from a targeted credential-recovery authorization.
// Trust.Verify has already authenticated issuer, audience, purpose, region and
// expiry; this function enforces the host binding, requires both Host identity
// keys, and derives the original enrollment operation id.
func targetRecoveryEnrollment(auth *whalereinv1.ExternalAuthorization, hostID string) (store.ExternalEnrollment, error) {
	if hostID == "" || auth.GetHostId() != hostID || !identifier.ValidHostID(hostID) {
		return store.ExternalEnrollment{}, fmt.Errorf("%w: host id does not match the targeted authorization", ErrAuthorizationMismatch)
	}
	workspaceID := auth.GetWorkspaceId()
	revision := auth.GetEnrollmentRevision()
	authorizationID := auth.GetAuthorizationId()
	operationID := auth.GetOperationId()
	if workspaceID == "" || revision == "" || authorizationID == "" || operationID == "" {
		return store.ExternalEnrollment{}, fmt.Errorf("%w: targeted recovery authorization is incomplete", ErrAuthorizationMismatch)
	}
	if !identifier.ValidOpaqueID(operationID, identifier.MaxOpaqueIDBytes) {
		return store.ExternalEnrollment{}, fmt.Errorf("%w: targeted recovery operation id is invalid", ErrAuthorizationMismatch)
	}
	signingKey, pqKey, err := recoveryHostKeys(auth.GetHostPublicKeys())
	if err != nil {
		return store.ExternalEnrollment{}, err
	}

	enrollmentOperationID := auth.GetPrecondition()
	if enrollmentOperationID == "" {
		// Fail closed. Recording the fresh recovery operation here would let
		// the migration appear to succeed while Cloud's approved Host binding
		// (keyed by the original enrollment operation) can never resolve the
		// target. Only a signer that carries the original operation in the
		// signed precondition can bootstrap a target enrollment.
		return store.ExternalEnrollment{}, fmt.Errorf("%w: targeted recovery authorization does not carry the original enrollment operation id", ErrAuthorizationMismatch)
	} else if !identifier.ValidOpaqueID(enrollmentOperationID, identifier.MaxOpaqueIDBytes) {
		return store.ExternalEnrollment{}, fmt.Errorf("%w: targeted recovery precondition is not an enrollment operation id", ErrAuthorizationMismatch)
	} else if enrollmentOperationID == operationID {
		// The precondition must name the original approved enrollment; reusing
		// the fresh recovery operation here would make the enrollment's
		// operation equal its credential operation, silently disabling the
		// pending-bootstrap heartbeat hide and breaking Cloud's original
		// BindingByEnrollment continuity.
		return store.ExternalEnrollment{}, fmt.Errorf("%w: targeted recovery precondition must be the original enrollment operation, not the recovery operation", ErrAuthorizationMismatch)
	}

	return store.ExternalEnrollment{
		HostID:               hostID,
		WorkspaceID:          workspaceID,
		EnrollmentRevision:   revision,
		OperationID:          enrollmentOperationID,
		HostSigningPublicKey: signingKey,
		HostPqPublicKey:      pqKey,
	}, nil
}

// recoveryHostKeys separates the approved Ed25519 authorization key from the
// ML-DSA-65 identity key. Order in the signed list is not significant; exactly
// one key of each size is required, matching VerifyHostProof's approved-pair
// rule.
func recoveryHostKeys(keys [][]byte) (ed25519.PublicKey, []byte, error) {
	if len(keys) != 2 {
		return nil, nil, fmt.Errorf("%w: targeted recovery requires both Host identity keys", ErrAuthorizationMismatch)
	}
	var signing ed25519.PublicKey
	var pqKey []byte
	for _, key := range keys {
		switch len(key) {
		case ed25519.PublicKeySize:
			if signing != nil {
				return nil, nil, fmt.Errorf("%w: targeted recovery has duplicate signing keys", ErrAuthorizationMismatch)
			}
			signing = ed25519.PublicKey(key)
		case identity.PQPublicKeySize:
			if pqKey != nil {
				return nil, nil, fmt.Errorf("%w: targeted recovery has duplicate PQ keys", ErrAuthorizationMismatch)
			}
			pqKey = key
		default:
			return nil, nil, fmt.Errorf("%w: targeted recovery has an invalid Host identity key", ErrAuthorizationMismatch)
		}
	}
	if signing == nil || pqKey == nil {
		return nil, nil, fmt.Errorf("%w: targeted recovery requires both Host identity keys", ErrAuthorizationMismatch)
	}
	return signing, pqKey, nil
}

// verifyExistingTargetRecoveryBinding checks a target-scoped recovery against
// an enrollment that already exists on this node. A non-empty signed
// precondition identifies the original approved enrollment operation, so a
// target-scoped authorization may only rotate the enrollment whose original
// operation and approved Host key pair match the signed authorization. The
// ordinary replacement path otherwise ignores the precondition and Host keys
// and would overwrite a differently bound enrollment, leaving Central's
// approved operation unresolved; the store-side conflict guard is only
// reachable when the enrollment appears between the initial read and the
// bootstrap insert. Same-node recovery without a precondition keeps its
// existing replacement path.
func verifyExistingTargetRecoveryBinding(auth *whalereinv1.ExternalAuthorization, enrollment store.ExternalEnrollment) error {
	precondition := auth.GetPrecondition()
	if precondition == "" {
		return nil
	}
	if enrollment.OperationID != precondition {
		return fmt.Errorf("%w: target recovery precondition does not match the local enrollment operation",
			ErrOperationConflict)
	}
	signingKey, pqKey, err := recoveryHostKeys(auth.GetHostPublicKeys())
	if err != nil {
		return err
	}
	if !bytes.Equal(enrollment.HostSigningPublicKey, signingKey) ||
		!bytes.Equal(enrollment.HostPqPublicKey, pqKey) {
		return fmt.Errorf("%w: target recovery Host keys do not match the local enrollment",
			ErrOperationConflict)
	}
	return nil
}

// recoveryOperation builds the durable admission row for one credential
// recovery. The authorization's fresh operation id owns this row and the
// credential generation; for target bootstrap the enrollment row separately
// keeps the original enrollment operation id from precondition.
func recoveryOperation(auth *whalereinv1.ExternalAuthorization, hostID, revision string) store.ExternalOperation {
	return store.ExternalOperation{
		OperationID:                operationIDFor(auth),
		AuthorizationID:            auth.GetAuthorizationId(),
		Purpose:                    PurposeHostCredentialRecovery,
		WorkspaceID:                auth.GetWorkspaceId(),
		RegionID:                   auth.GetRegionId(),
		HostID:                     hostID,
		PayloadDigest:              HashBytes([]byte(CanonicalInput(auth))),
		State:                      "operation_admitted",
		EnrollmentRevision:         revision,
		AuthorizationExpiresAt:     authorizationExpiresAt(auth),
		ExpectedWorkspaceID:        auth.GetWorkspaceId(),
		ExpectedEnrollmentRevision: revision,
	}
}
