package external

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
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
// same removal is handled by the store, which returns the frozen row; a target
// mismatch or an operation conflict is a real divergence and must fail closed
// instead of being reported as applied and never retried.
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
		// fence.
		type foreignHostRemovalStore interface {
			RecordForeignHostRemoval(ctx context.Context, hostID, removalOperationID string, target *store.RemovalTarget, at time.Time) error
		}
		if fs, ok := s.store.(foreignHostRemovalStore); ok {
			if recErr := fs.RecordForeignHostRemoval(ctx, hostID, operationID,
				(*store.RemovalTarget)(target), s.now()); recErr != nil {
				return fmt.Errorf("external: record foreign host removal: %w", recErr)
			}
		}
		// A bootstrap may have committed between RemoveHost's ErrNotFound and
		// the tombstone write. Re-run the same removal once now that the
		// tombstone is durable: if a local enrollment appeared, disable it; if
		// not, the tombstone fences any later target bootstrap.
		if _, retryErr := s.RemoveHost(ctx, hostID, request); retryErr != nil && !errors.Is(retryErr, ErrNotFound) {
			return fmt.Errorf("external: enforce host_removed entry: %w", retryErr)
		}
		return nil
	}
	if err != nil {
		return fmt.Errorf("external: enforce host_removed entry: %w", err)
	}
	return nil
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
func (s *Service) ClearDeviceRevocationFromLog(ctx context.Context, workspaceID, hostID, deviceID string) error {
	if s == nil {
		return errors.New("external: service is required")
	}
	if workspaceID == "" || hostID == "" || deviceID == "" {
		return errors.New("external: device_cleared entry requires workspace, host and device ids")
	}
	if s.deviceGrants == nil {
		return fmt.Errorf("%w: device grant store is unavailable", ErrEnforcementUnavailable)
	}
	if err := s.deviceGrants.ClearCloudDeviceRevocation(ctx, workspaceID, hostID, deviceID); err != nil {
		return fmt.Errorf("external: enforce device_cleared entry: %w", mapStoreError(err))
	}
	return nil
}
