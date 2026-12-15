package store

import (
	"context"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
)

// WorkspaceForDevice resolves one device's workspace through an active grant
// and that grant's Host enrollment. It is the narrow attribution seam for the
// usage meter; the SQL stays in the store.
//
// A hostID narrows the lookup when the device connection is bound to one Host;
// an empty hostID accepts any active grant for the device.
//
// A device authorized by a signed permit has no local grant row on a migrated
// Host, so a missing grant falls back to its unexpired, unrevoked
// device_sessions.workspace_id. Without that fallback quota blocks, relay usage
// and object metering would silently attribute nothing for those devices.
// ErrNotFound reports a device with no active grant and no live session.
func (s *Store) WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error) {
	if deviceID == "" {
		return "", ErrNotFound
	}
	query := `SELECT e.workspace_id
		FROM grant_authority g JOIN external_enrollments e ON e.host_id = g.host_id
		WHERE g.device_id = ?1 AND g.active`
	args := []any{deviceID}
	if hostID != "" {
		query += ` AND g.host_id = ?2`
		args = append(args, hostID)
	}
	query += ` ORDER BY g.updated_at DESC, g.host_id LIMIT 1`
	var workspace string
	err := s.db.QueryRow(ctx, query, args...).Scan(&workspace)
	if errors.Is(err, pgx.ErrNoRows) {
		workspace, err = s.sessionWorkspaceForDevice(ctx, hostID, deviceID)
	}
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return "", ErrNotFound
		}
		return "", fmt.Errorf("workspace for device: %w", err)
	}
	if workspace == "" {
		return "", ErrNotFound
	}
	return workspace, nil
}

// sessionWorkspaceForDevice is the permit-authorized fallback. When the
// connection names a Host that is locally enrolled, a session in that Host's
// workspace wins; otherwise the newest live session decides. The order is
// deterministic so attribution does not flap between two workspaces.
func (s *Store) sessionWorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error) {
	var workspace string
	err := s.db.QueryRow(ctx, `
		SELECT s.workspace_id
		FROM device_sessions s
		WHERE s.device_id=?1 AND NOT s.revoked AND s.expires_at>(unixepoch()*1000)
			AND s.workspace_id IS NOT NULL AND s.workspace_id<>''
		ORDER BY CASE WHEN ?2<>'' AND EXISTS (
			SELECT 1 FROM external_enrollments e
			WHERE e.host_id=?2 AND e.workspace_id=s.workspace_id
				AND e.state='enrollment_ready' AND e.disabled_at IS NULL
		) THEN 0 ELSE 1 END,
		s.expires_at DESC, s.session_id
		LIMIT 1`, deviceID, hostID).Scan(&workspace)
	return workspace, err
}
