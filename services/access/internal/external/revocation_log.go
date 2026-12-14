package external

import (
	"context"
	"encoding/json"
	"errors"
)

// RemoveHostFromLog enforces a host_removed entry from Central's monotonic
// revocation log. It is idempotent and replays safely across restarts.
func (s *Service) RemoveHostFromLog(ctx context.Context, hostID, operationID string, targetJSON json.RawMessage) error {
	if s == nil {
		return errors.New("external: service is required")
	}
	var target *RemovalTarget
	if len(targetJSON) > 0 {
		var parsed RemovalTarget
		if err := json.Unmarshal(targetJSON, &parsed); err != nil {
			return err
		}
		target = &parsed
	}
	if hostID == "" {
		return errors.New("external: host_removed entry requires host id")
	}
	if operationID == "" {
		return errors.New("external: host_removed entry requires operation id")
	}
	_, err := s.RemoveHost(ctx, hostID, RemovalRequest{
		RemovalOperationID: operationID,
		Target:             target,
	})
	return err
}

// RevokeDeviceFromLog enforces a device_revoked entry from Central's monotonic
// revocation log.
func (s *Service) RevokeDeviceFromLog(ctx context.Context, workspaceID, hostID, deviceID string) error {
	if s == nil {
		return errors.New("external: service is required")
	}
	if workspaceID == "" || hostID == "" || deviceID == "" {
		return errors.New("external: device_revoked entry requires workspace, host and device ids")
	}
	return s.RevokeDeviceGrant(ctx, workspaceID, hostID, deviceID)
}
