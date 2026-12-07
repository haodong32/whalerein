package meter

import "context"

// RecordRelayBytes adds HTTPS relay body bytes that the caller already
// attributed to workspace. It folds the bytes into the open
// (workspace, relay, UTC minute) window that the durable report drains, so
// HTTPS and MQTT usage share one accounting path.
//
// It never creates a workspace and never invents traffic: an empty workspace,
// a zero byte count and a nil meter are no-ops. The call is safe for
// concurrent use and is deliberately independent of quota or block state.
func (m *Meter) RecordRelayBytes(_ context.Context, workspace string, in, out uint64) {
	if m == nil || workspace == "" || (in == 0 && out == 0) {
		return
	}
	now := m.now().UTC()
	m.mu.Lock()
	m.addLocked(workspace, in, out, now)
	m.mu.Unlock()
}

// WorkspaceForDevice resolves one authenticated Device identity to the
// workspace that owns its relay traffic: the Device's active grant joined to
// that grant's Host enrollment. An empty hostID accepts any active grant.
//
// A nil meter, missing resolver or empty device resolves to no workspace so a
// caller treats the traffic as unattributed.
func (m *Meter) WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error) {
	if m == nil || m.resolver == nil || deviceID == "" {
		return "", nil
	}
	return m.resolver.WorkspaceForDevice(ctx, hostID, deviceID)
}

// WorkspaceForHost resolves one enrolled Host to its workspace through the
// current enrollment. A nil meter, missing resolver or empty host resolves to
// no workspace.
func (m *Meter) WorkspaceForHost(ctx context.Context, hostID string) (string, error) {
	if m == nil || m.resolver == nil || hostID == "" {
		return "", nil
	}
	enrollment, err := m.resolver.Enrollment(ctx, hostID)
	if err != nil {
		return "", err
	}
	return enrollment.WorkspaceID, nil
}
