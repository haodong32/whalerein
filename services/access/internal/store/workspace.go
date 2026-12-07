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
// an empty hostID accepts any active grant for the device. ErrNotFound reports
// a device with no active external grant.
func (s *Store) WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error) {
	if deviceID == "" {
		return "", ErrNotFound
	}
	query := `SELECT e.workspace_id
		FROM grant_authority g JOIN external_enrollments e ON e.host_id = g.host_id
		WHERE g.device_id = $1 AND g.active`
	args := []any{deviceID}
	if hostID != "" {
		query += ` AND g.host_id = $2`
		args = append(args, hostID)
	}
	query += ` ORDER BY g.updated_at DESC, g.host_id LIMIT 1`
	var workspace string
	if err := s.db.QueryRow(ctx, query, args...).Scan(&workspace); err != nil {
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
