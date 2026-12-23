package external

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// revocationRemovalTarget matches Central's hosts.RemovalTarget JSON encoding
// (snake_case) in revocation_log payloads.
type revocationRemovalTarget struct {
	WorkspaceID           string `json:"workspace_id"`
	HostID                string `json:"host_id"`
	EnrollmentOperationID string `json:"enrollment_operation_id"`
	EnrollmentRevision    string `json:"enrollment_revision"`
}

// RemoveHostFromLog enforces a host_removed entry from Central's monotonic
// revocation log. It is idempotent and replays safely across restarts.
//
// Because revocation_log is environment-scoped, every Access node in the
// environment observes every host_removed entry. A node that does not hold
// this Host persists a foreign removal tombstone (host, removal operation and
// removal target) and otherwise returns nil so the environment-wide cursor does
// not stall on every other node's Hosts; the tombstone fences a delayed target
// migration bootstrap for the removed enrollment. An idempotent replay of the
// same removal is handled by the store, which returns the frozen row.
//
// A target mismatch is classified against the local enrollment:
//   - current exactly matches the target (same workspace, operation and
//     revision): a target generation enrolled between the initial mismatch and
//     this reload. Normal removal is retried once so that generation is
//     disabled instead of stalling the cursor.
//   - local strictly newer (different operation, higher numeric revision):
//     the removal is for a superseded generation (a re-add happened before this
//     node observed the removal). The old target is fenced with a tombstone and
//     reported applied so applying it cannot undo the approved re-add.
//   - target strictly newer (same workspace, nonempty different operation, both
//     revisions parseable, target revision strictly higher): this is a future
//     generation, which Cloud fences ahead of an unexchanged re-add. It is
//     recorded as a tombstone and reported applied without disabling the current
//     enrollment.
//
// After a superseded or future tombstone write the removal is retried once; a
// target enrolled while the tombstone was being written is then matched and
// disabled. If a retry still mismatches, the target is classified once more: an
// exact target match gets one normal-removal retry, another superseded or
// future classification stays tombstoned, and a divergent or still-matching
// mismatch fails closed instead of looping or being reported applied.
//
// Any other mismatch (another workspace, an equal revision with a different
// operation, a same-operation revision bump, or an unparseable revision) is a
// real divergence and must still fail closed.
//
// Legacy bodyless entries carry no target to classify. Once such an entry
// reaches a node holding the Host, it intentionally retains fail-closed legacy
// semantics and disables the current enrollment even if the Host was re-added;
// a bodyless entry on a node without the Host persists a target-less foreign
// tombstone. Operators should drain legacy bodyless entries before relying on
// targeted re-adds.

func (s *Service) RemoveHostFromLog(ctx context.Context, hostID, operationID string, targetJSON json.RawMessage) error {
	if s == nil {
		return errors.New("external: service is required")
	}
	var target *RemovalTarget
	if len(targetJSON) > 0 && string(targetJSON) != "null" {
		var parsed revocationRemovalTarget
		if err := json.Unmarshal(targetJSON, &parsed); err != nil {
			return err
		}
		if parsed.WorkspaceID != "" || parsed.EnrollmentOperationID != "" || parsed.EnrollmentRevision != "" {
			target = &RemovalTarget{
				WorkspaceID:           parsed.WorkspaceID,
				EnrollmentOperationID: parsed.EnrollmentOperationID,
				EnrollmentRevision:    parsed.EnrollmentRevision,
			}
		}
	}
	if hostID == "" {
		return errors.New("external: host_removed entry requires host id")
	}
	if operationID == "" {
		return errors.New("external: host_removed entry requires operation id")
	}
	request := RemovalRequest{
		RemovalOperationID: operationID,
		Target:             target,
	}
	_, err := s.RemoveHost(ctx, hostID, request)
	if errors.Is(err, ErrNotFound) {
		// The Host is served by another Access node. Persist its removal target
		// so a delayed target-scoped recovery authorization cannot later
		// recreate the removed enrollment when the Host migrates here. A store
		// failure stalls the revocation cursor instead of silently skipping the
		// fence. Store requires this method so the tombstone cannot be skipped
		// by omission.
		if recErr := s.store.RecordForeignHostRemoval(ctx, hostID, operationID,
			(*store.RemovalTarget)(target), s.now()); recErr != nil {
			return fmt.Errorf("external: record foreign host removal: %w", recErr)
		}
		// A bootstrap may have committed between RemoveHost's ErrNotFound and
		// the tombstone write. Re-run the same removal once now that the
		// tombstone is durable: if a local enrollment appeared, disable it; if
		// not, the tombstone fences any later target bootstrap.
		if _, retryErr := s.RemoveHost(ctx, hostID, request); retryErr != nil && !errors.Is(retryErr, ErrNotFound) {
			return s.handleRemovedHostError(ctx, hostID, operationID, target, retryErr)
		}
		return nil
	}
	if err != nil {
		return s.handleRemovedHostError(ctx, hostID, operationID, target, err)
	}
	return nil
}

type removalTargetRelation uint8

const (
	removalTargetDivergent removalTargetRelation = iota
	// removalTargetMatched means the reloaded enrollment is exactly the frozen
	// target (workspace, operation and revision), so normal removal applies.
	removalTargetMatched
	// removalTargetSuperseded means the local enrollment is a strictly newer
	// generation than the frozen target (the old removal arrived late).
	removalTargetSuperseded
	// removalTargetFuture means the frozen target is a strictly newer generation
	// than the local enrollment (a pre-minted re-add that has not exchanged yet).
	removalTargetFuture
)

// removalTargetMatchesEnrollment reports whether the enrollment is exactly the
// frozen target: same workspace, original enrollment operation and revision.
func removalTargetMatchesEnrollment(target *RemovalTarget, enrollment store.ExternalEnrollment) bool {
	return target != nil &&
		target.WorkspaceID == enrollment.WorkspaceID &&
		target.EnrollmentOperationID == enrollment.OperationID &&
		target.EnrollmentRevision == enrollment.EnrollmentRevision
}

func (s *Service) recordForeignHostRemoval(ctx context.Context, hostID, operationID string, target *RemovalTarget) error {
	if err := s.store.RecordForeignHostRemoval(ctx, hostID, operationID,
		(*store.RemovalTarget)(target), s.now()); err != nil {
		return fmt.Errorf("external: record foreign host removal: %w", err)
	}
	return nil
}

// classifyRemovalTarget compares one frozen removal target with the local
// enrollment. An exact target match means a target enrolled after the initial
// mismatch; otherwise only a fresh, parseable operation identity can prove a
// direction: equal revisions with different operations, the same operation at
// another revision, missing operation ids, unparseable revisions and
// cross-workspace targets are divergences that must fail closed.
func (s *Service) classifyRemovalTarget(ctx context.Context, hostID string, target *RemovalTarget) (removalTargetRelation, error) {
	if target == nil {
		return removalTargetDivergent, nil
	}
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if errors.Is(err, store.ErrNotFound) {
		return removalTargetDivergent, nil
	}
	if err != nil {
		return removalTargetDivergent, err
	}
	if removalTargetMatchesEnrollment(target, enrollment) {
		return removalTargetMatched, nil
	}
	if enrollment.WorkspaceID != target.WorkspaceID {
		return removalTargetDivergent, nil
	}
	// A re-add carries a fresh approved enrollment operation. A revision bump
	// under the same operation (or a target/enrollment without an operation
	// id) is not proof of a newer generation.
	if target.EnrollmentOperationID == "" || enrollment.OperationID == "" ||
		target.EnrollmentOperationID == enrollment.OperationID {
		return removalTargetDivergent, nil
	}
	targetRevision, targetErr := strconv.ParseUint(target.EnrollmentRevision, 10, 64)
	currentRevision, currentErr := strconv.ParseUint(enrollment.EnrollmentRevision, 10, 64)
	if targetErr != nil || currentErr != nil || targetRevision < 1 {
		return removalTargetDivergent, nil
	}
	switch {
	case currentRevision > targetRevision:
		return removalTargetSuperseded, nil
	case targetRevision > currentRevision && target.WorkspaceID != "":
		return removalTargetFuture, nil
	default:
		return removalTargetDivergent, nil
	}
}

// handleRemovedHostError resolves one host_removed target mismatch with at most
// two bounded passes:
//   - exact target match (enrolled between mismatch and reload): retry removal.
//   - superseded or future generation: persist a foreign tombstone once, then
//     retry removal once in case the target enrolled concurrently.
//   - any other mismatch: fail closed.
func (s *Service) handleRemovedHostError(ctx context.Context, hostID, operationID string, target *RemovalTarget, err error) error {
	if !errors.Is(err, ErrTargetMismatch) {
		return fmt.Errorf("external: enforce host_removed entry: %w", err)
	}
	request := RemovalRequest{RemovalOperationID: operationID, Target: target}
	tombstoneRecorded := false
	for attempt := 0; attempt < 2; attempt++ {
		relation, checkErr := s.classifyRemovalTarget(ctx, hostID, target)
		if checkErr != nil {
			return fmt.Errorf("external: classify host_removed target: %w", checkErr)
		}
		switch relation {
		case removalTargetMatched:
			_, retryErr := s.RemoveHost(ctx, hostID, request)
			if retryErr == nil {
				return nil
			}
			if errors.Is(retryErr, ErrNotFound) {
				return s.recordForeignHostRemoval(ctx, hostID, operationID, target)
			}
			if !errors.Is(retryErr, ErrTargetMismatch) {
				return fmt.Errorf("external: enforce host_removed entry: %w", retryErr)
			}
			err = retryErr
		case removalTargetSuperseded, removalTargetFuture:
			if tombstoneRecorded {
				return nil
			}
			if recErr := s.recordForeignHostRemoval(ctx, hostID, operationID, target); recErr != nil {
				return recErr
			}
			tombstoneRecorded = true
			_, retryErr := s.RemoveHost(ctx, hostID, request)
			if retryErr == nil || errors.Is(retryErr, ErrNotFound) {
				return nil
			}
			if !errors.Is(retryErr, ErrTargetMismatch) {
				return fmt.Errorf("external: enforce host_removed entry: %w", retryErr)
			}
			err = retryErr
		default:
			return fmt.Errorf("external: enforce host_removed entry: %w", err)
		}
	}
	return fmt.Errorf("external: enforce host_removed entry: %w", err)
}

// RevokeDeviceFromLog enforces a device_revoked entry from Central's monotonic
// revocation log. A node that does not serve this Host treats ErrNotFound as a
// no-op so the environment-wide revocation cursor never stalls.
func (s *Service) RevokeDeviceFromLog(ctx context.Context, workspaceID, hostID, deviceID string) error {
	if s == nil {
		return errors.New("external: service is required")
	}
	if workspaceID == "" || hostID == "" || deviceID == "" {
		return errors.New("external: device_revoked entry requires workspace, host and device ids")
	}
	err := s.RevokeDeviceGrant(ctx, workspaceID, hostID, deviceID)
	if errors.Is(err, ErrNotFound) {
		// Host is currently on another Access node; persist a generation-0
		// tombstone so if the Host migrates to this node later, the revoked
		// device remains fenced at the relay layer.
		type foreignRevocationStore interface {
			RecordForeignDeviceRevocation(ctx context.Context, hostID, deviceID string, at time.Time) error
		}
		if fs, ok := s.deviceGrants.(foreignRevocationStore); ok {
			if recErr := fs.RecordForeignDeviceRevocation(ctx, hostID, deviceID, s.now()); recErr != nil {
				return recErr
			}
		}
		return nil
	}
	return err
}

// ClearDeviceRevocationFromLog enforces a device_cleared entry from Central's
// monotonic revocation log. Client-key rotation emits it for each listed Host
// so Access removes the Host-scoped Device tombstone and the rotated
// installation can re-pair; ordinary revocation is unchanged. The store is
// idempotent when no tombstone exists, and any store failure stays an error so
// the cursor stalls instead of advancing past a fence that was not cleared.
func (s *Service) ClearDeviceRevocationFromLog(ctx context.Context, workspaceID, hostID, deviceID string, minKeyGeneration int64) error {
	if s == nil {
		return errors.New("external: service is required")
	}
	if workspaceID == "" || hostID == "" || deviceID == "" {
		return errors.New("external: device_cleared entry requires workspace, host and device ids")
	}
	if s.deviceGrants == nil {
		return fmt.Errorf("%w: device grant store is unavailable", ErrEnforcementUnavailable)
	}
	if err := s.deviceGrants.ClearCloudDeviceRevocation(ctx, workspaceID, hostID, deviceID, minKeyGeneration); err != nil {
		return fmt.Errorf("external: enforce device_cleared entry: %w", mapStoreError(err))
	}
	return nil
}
