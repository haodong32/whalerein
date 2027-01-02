package store

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"github.com/jackc/pgx/v5"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
	"google.golang.org/protobuf/proto"
	"time"
	"unicode"
	"unicode/utf8"
)

// Host display metadata wire bounds, shared by the HostReady write and the
// pre-pair directory read.
const (
	maxHostDisplayNameBytes = 64
	maxHostOSFamilyBytes    = 16
)

// EnsureHost inserts a host on its first WebSocket authentication and refreshes
// its last-seen timestamp afterwards. Presence still comes only from the
// relay, never from this timestamp.
func (s *Store) EnsureHost(ctx context.Context, hostID string) (Host, error) {
	if hostID == "" {
		return Host{}, errors.New("host_id is required")
	}
	if _, err := s.db.Exec(ctx, `
		INSERT INTO hosts (host_id) VALUES (?1)
		ON CONFLICT (host_id) DO NOTHING`, hostID); err != nil {
		return Host{}, fmt.Errorf("ensure host: %w", err)
	}
	return s.GetHost(ctx, hostID)
}

// GetHost reads one host.
func (s *Store) GetHost(ctx context.Context, hostID string) (Host, error) {
	row := s.db.QueryRow(ctx, `
		SELECT host_id, fingerprint, protocol_version, created_at, updated_at
		FROM hosts WHERE host_id = ?1`, hostID)
	return scanHost(row)
}

// UpdateHostMetadata stores the host fingerprint and protocol version observed
// during a completed pairing flow.
func (s *Store) UpdateHostMetadata(ctx context.Context, hostID, fingerprint string, protocolVersion uint32, at time.Time) error {
	cmd, err := s.db.Exec(ctx, `
		UPDATE hosts SET fingerprint = ?2, protocol_version = ?3, updated_at = ?4
		WHERE host_id = ?1`, hostID, fingerprint, int32(protocolVersion), at)
	if err != nil {
		return fmt.Errorf("update host metadata: %w", err)
	}
	if cmd.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

// SetHostDirectory persists the Host-owned display metadata reported in
// HostReady. The values are bounded and control-character-free, and an empty
// value is stored as given so the Host can clear its own directory entry.
// A missing host returns ErrNotFound.
func (s *Store) SetHostDirectory(ctx context.Context, hostID, displayName, osFamily string) error {
	if !validHostDirectoryText(displayName, maxHostDisplayNameBytes) ||
		!validHostDirectoryText(osFamily, maxHostOSFamilyBytes) {
		return fmt.Errorf("set host directory: %w", ErrInvalidHostDirectory)
	}
	cmd, err := s.db.Exec(ctx, `
		UPDATE hosts SET display_name = ?2, os_family = ?3, updated_at = (unixepoch()*1000)
		WHERE host_id = ?1`, hostID, displayName, osFamily)
	if err != nil {
		return fmt.Errorf("set host directory: %w", err)
	}
	if cmd.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

// SetHostSummary updates the directory only for a new signed observation.
// An equal timestamp is a retry and retains the original receipt time.
func (s *Store) SetHostSummary(ctx context.Context, hostID string, generation uint64, summary routeproof.Summary, receivedAt time.Time) (bool, error) {
	cmd, err := s.db.Exec(ctx, `
		UPDATE hosts SET summary_authority_id=?2, summary_display_name=?3, summary_generation=?4,
			summary_at_unix_ms=?5, summary_received_at_unix_ms=?6, agent_count=?7, connected_clients=?8
		WHERE host_id=?1 AND (summary_generation < ?4 OR
			(summary_generation = ?4 AND summary_at_unix_ms < ?5))`,
		hostID, summary.AuthorityID, summary.DisplayName, int64(generation),
		summary.AtUnixMs, receivedAt.UnixMilli(), int64(summary.AgentCount), int64(summary.ConnectedClients))
	if err != nil {
		return false, fmt.Errorf("persist host summary: %w", err)
	}
	return cmd.RowsAffected() == 1, nil
}

// HostDirectory returns the display metadata for the exact unfinished
// invitation identified by tokenHash. It reads hosts and pairing_tokens only:
// no grant, route, account or credential state is touched or returned. A
// used, expired, wrong-host or unknown token returns ErrNotFound.
func (s *Store) HostDirectory(ctx context.Context, hostID string, tokenHash []byte, now time.Time) (HostDirectory, error) {
	if hostID == "" || len(tokenHash) != sha256.Size {
		return HostDirectory{}, ErrNotFound
	}
	var directory HostDirectory
	err := s.db.QueryRow(ctx, `
		SELECT h.host_id, h.display_name, h.os_family
		FROM hosts h
		JOIN pairing_tokens t ON t.host_id = h.host_id
		WHERE t.token_hash = ?1
		  AND t.host_id = ?2
		  AND t.used_at IS NULL
		  AND t.expires_at > ?3`,
		tokenHash, hostID, now).Scan(&directory.HostID, &directory.DisplayName, &directory.OSFamily)
	if err != nil {
		return HostDirectory{}, wrapRequestScan(err)
	}
	return directory, nil
}

// validHostDirectoryText enforces the display-metadata contract: a byte
// bound, valid UTF-8 and no control characters. Empty is valid because a Host
// may not have set a display name yet.
func validHostDirectoryText(value string, maxBytes int) bool {
	if len(value) > maxBytes || !utf8.ValidString(value) {
		return false
	}
	for _, character := range value {
		if unicode.IsControl(character) {
			return false
		}
	}
	return true
}

// SetHostAuthorizationKey stores the hybrid Host identity once.
// A different key presented later is rejected. A missing host returns ErrNotFound.
func (s *Store) SetHostAuthorizationKey(ctx context.Context, hostID string, publicKey []byte) error {
	if hostID == "" || len(publicKey) != identity.PublicKeySize {
		return fmt.Errorf("set host authorization key: %w", ErrNotFound)
	}
	cmd, err := s.db.Exec(ctx, `
		UPDATE hosts SET hybrid_authorization_public_key = ?2
		WHERE host_id = ?1 AND hybrid_authorization_public_key IS NULL
		  AND (
		      (relay_credential_hash IS NOT NULL AND disabled_at IS NULL)
		      OR EXISTS (
		          SELECT 1 FROM external_enrollments e WHERE e.host_id = hosts.host_id
		      )
		  )`, hostID, publicKey)
	if err != nil {
		return fmt.Errorf("set host authorization key: %w", err)
	}
	if cmd.RowsAffected() == 1 {
		return nil
	}
	var existing []byte
	err = s.db.QueryRow(ctx, `
		SELECT hybrid_authorization_public_key FROM hosts WHERE host_id = ?1`, hostID).Scan(&existing)
	if err != nil {
		if errors.Is(wrapRequestScan(err), ErrNotFound) {
			return ErrNotFound
		}
		return fmt.Errorf("read host authorization key: %w", err)
	}
	if len(existing) == 0 {
		// The host row exists but has no live enrollment authority: either the
		// managed enrollment was evicted or the legacy Host was disabled.
		return ErrNotFound
	}
	if !bytes.Equal(existing, publicKey) {
		return ErrConflict
	}
	return nil
}

// HostAuthorizationKey returns the registered hybrid identity.
// A missing host or a host that has not registered a key returns ErrNotFound.
func (s *Store) HostAuthorizationKey(ctx context.Context, hostID string) ([]byte, error) {
	var key []byte
	// A removed or disabled enrollment must not keep acting through the legacy
	// Host signature key. Standalone hosts have no external enrollment row, so
	// the Host whitelist is enforced by the hosts.disabled_at column that only
	// the Standalone admin plane sets; managed rows leave it NULL and keep the
	// external_enrollments lifecycle check unchanged.
	err := s.db.QueryRow(ctx, `
		SELECT h.hybrid_authorization_public_key FROM hosts h
		WHERE h.host_id = ?1
		  AND h.disabled_at IS NULL
		  AND (
			NOT EXISTS (SELECT 1 FROM external_enrollments e WHERE e.host_id = h.host_id)
			OR EXISTS (
				SELECT 1 FROM external_enrollments e
				WHERE e.host_id = h.host_id
				  AND e.disabled_at IS NULL
				  AND e.state <> 'enrollment_disabled')
		  )`, hostID).Scan(&key)
	if err != nil {
		if errors.Is(wrapRequestScan(err), ErrNotFound) {
			return nil, ErrNotFound
		}
		return nil, fmt.Errorf("read host authorization key: %w", err)
	}
	if len(key) != identity.PublicKeySize {
		return nil, ErrNotFound
	}
	return key, nil
}

func scanHost(row interface{ Scan(...any) error }) (Host, error) {
	var host Host
	var protocol int32
	err := row.Scan(&host.HostID, &host.Fingerprint, &protocol, &host.CreatedAt, &host.UpdatedAt)
	if err != nil {
		return Host{}, wrapRequestScan(err)
	}
	host.ProtocolVersion = uint32(protocol)
	return host, nil
}

// ListAuthorizedHosts returns every host with a live grant or active Cloud
// workspace session for the device.
func (s *Store) ListAuthorizedHosts(ctx context.Context, deviceID string) ([]Host, error) {
	rows, err := s.db.Query(ctx, `
		SELECT h.host_id, h.fingerprint, h.protocol_version, h.created_at, h.updated_at
		FROM hosts h
		WHERE EXISTS (
			SELECT 1 FROM grant_authority g
			WHERE g.host_id = h.host_id AND g.device_id = ?1 AND g.active
		) OR EXISTS (
			SELECT 1 FROM external_enrollments e
			JOIN device_sessions s ON s.workspace_id = e.workspace_id
			WHERE e.host_id = h.host_id AND s.device_id = ?1
			  AND e.state = 'enrollment_ready' AND e.disabled_at IS NULL
			  AND NOT s.revoked AND s.expires_at > (unixepoch()*1000)
			  AND NOT EXISTS (
				  SELECT 1 FROM external_device_revocations r
				  WHERE r.host_id = e.host_id AND r.device_id = s.device_id AND (r.generation = 0 OR r.generation = e.generation)
			  )
			  AND NOT EXISTS (
				  SELECT 1 FROM grant_authority g
				  WHERE g.host_id = e.host_id AND g.device_id = s.device_id AND NOT g.active
			  )
			  AND `+sessionDeviceRevocationFenceSQL+`
		)
		ORDER BY h.host_id`, deviceID)
	if err != nil {
		return nil, fmt.Errorf("list authorized hosts: %w", err)
	}
	defer rows.Close()
	hosts := make([]Host, 0)
	for rows.Next() {
		host, err := scanHost(rows)
		if err != nil {
			return nil, err
		}
		hosts = append(hosts, host)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list authorized hosts: %w", err)
	}
	return hosts, nil
}

const hostPageFields = `SELECT h.host_id, h.fingerprint, h.protocol_version, h.created_at, h.updated_at,
	h.summary_display_name, h.agent_count, h.connected_clients, h.summary_received_at_unix_ms`

// ListAuthorizedHostsPage returns one bounded page of the hosts a device may
// access. Ordering by host_id makes limit/offset paging stable.
func (s *Store) ListAuthorizedHostsPage(ctx context.Context, deviceID string, limit, offset int) ([]Host, error) {
	return s.listHostsPage(ctx, limit, offset, hostPageFields+`
		FROM hosts h
		JOIN grant_authority g ON g.host_id = h.host_id
		WHERE g.device_id = ?1 AND g.active
		ORDER BY h.host_id
		LIMIT ?2 OFFSET ?3`, deviceID, limit, offset)
}

// ListDeviceSessionHostsPage applies the managed session scope before paging.
func (s *Store) ListDeviceSessionHostsPage(ctx context.Context, permission DeviceSession, limit, offset int) ([]Host, error) {
	return s.listHostsPage(ctx, limit, offset, hostPageFields+deviceSessionHostScope+`
		ORDER BY e.host_id LIMIT ?4 OFFSET ?5`,
		permission.DeviceID, permission.KeyFingerprint, permission.WorkspaceID, limit, offset)
}

func (s *Store) listHostsPage(ctx context.Context, limit, offset int, query string, args ...any) ([]Host, error) {
	if limit <= 0 {
		return nil, errors.New("list authorized hosts: limit must be positive")
	}
	if offset < 0 {
		return nil, errors.New("list authorized hosts: offset must not be negative")
	}
	rows, err := s.db.Query(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("list authorized hosts: %w", err)
	}
	defer rows.Close()
	hosts := make([]Host, 0, limit)
	for rows.Next() {
		var host Host
		var protocol int32
		if err := rows.Scan(&host.HostID, &host.Fingerprint, &protocol, &host.CreatedAt, &host.UpdatedAt,
			&host.DisplayName, &host.AgentCount, &host.ConnectedClients, &host.SummaryReceivedAtUnixMs); err != nil {
			return nil, wrapRequestScan(err)
		}
		host.ProtocolVersion = uint32(protocol)
		hosts = append(hosts, host)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list authorized hosts: %w", err)
	}
	return hosts, nil
}

// ActiveDeviceByAuthHash finds a device by the SHA-256 of its transport token,
// requiring at least one live grant.
func (s *Store) ActiveDeviceByAuthHash(ctx context.Context, authHash []byte) (Device, error) {
	row := s.db.QueryRow(ctx, `
		SELECT d.device_id, d.public_key_fingerprint, c.auth_hash, d.created_at, d.updated_at
        FROM device_credentials c JOIN devices d ON d.device_id=c.device_id
        WHERE c.auth_hash=?1
		  AND EXISTS (SELECT 1 FROM grant_authority g WHERE g.device_id = d.device_id AND g.active)
		  AND NOT EXISTS (
			SELECT 1 FROM pairing_outcomes p
			WHERE p.device_id=d.device_id AND p.auth_hash=c.auth_hash AND (octet_length(p.token_hash)=33 OR p.grant_id IS NOT NULL)
			AND NOT (p.host_confirmed AND p.host_confirmation_verified AND p.commit_binding_verified)
		  )`,
		authHash)
	return scanDevice(row)
}

// DeviceByID reads a device regardless of grant state.
func (s *Store) DeviceByID(ctx context.Context, deviceID string) (Device, error) {
	row := s.db.QueryRow(ctx, `
		SELECT d.device_id, d.public_key_fingerprint,
            (SELECT c.auth_hash FROM device_credentials c WHERE c.device_id=d.device_id ORDER BY c.created_at DESC,c.auth_hash LIMIT 1),
            d.created_at,d.updated_at FROM devices d WHERE d.device_id=?1`, deviceID)
	return scanDevice(row)
}

func scanDevice(row interface{ Scan(...any) error }) (Device, error) {
	var device Device
	err := row.Scan(&device.DeviceID, &device.PublicKeyFingerprint, &device.AuthHash,
		&device.CreatedAt, &device.UpdatedAt)
	if err != nil {
		return Device{}, wrapRequestScan(err)
	}
	return device, nil
}

// HasActiveGrant reports whether the device currently may access the host.
func (s *Store) HasActiveGrant(ctx context.Context, hostID, deviceID string) (bool, error) {
	var exists bool
	err := s.db.QueryRow(ctx, `
		SELECT EXISTS (
			SELECT 1 FROM grant_authority
			WHERE host_id = ?1 AND device_id = ?2 AND active
		)`, hostID, deviceID).Scan(&exists)
	if err != nil {
		return false, fmt.Errorf("check grant: %w", err)
	}
	return exists, nil
}

// CreatePairedDevice writes devices and grants in one transaction after the
// host confirmed FINISH. Each pairing adds a credential without invalidating
// other live Host enrollments and explicitly renews this Host/device grant.
func (s *Store) CreatePairedDevice(ctx context.Context, hostID, deviceID, publicKeyFingerprint string, authHash []byte, at time.Time) error {
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin register device: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	if err := writePairedDevice(ctx, tx, hostID, deviceID, publicKeyFingerprint, authHash, 0, at); err != nil {
		return err
	}

	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit register device: %w", err)
	}
	return nil
}

// RevokeGrant marks one host's grant revoked after an authorized owner action.
// Failed pairing transactions roll back and never invoke this operation.
func (s *Store) RevokeGrant(ctx context.Context, hostID, deviceID string, at time.Time) error {
	return revokeGrant(ctx, s.poolBegin, hostID, deviceID, at)
}

func revokeGrant(ctx context.Context, begin func(context.Context) (pgx.Tx, error), hostID, deviceID string, at time.Time) error {
	tx, err := begin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if _, err := tx.Exec(ctx, `SELECT ?1 /* pg_advisory_xact_lock */`, deviceID); err != nil {
		return err
	}
	var lockedID string
	if err := tx.QueryRow(ctx, "SELECT device_id FROM devices WHERE device_id=?1 /* FOR UPDATE */", deviceID).Scan(&lockedID); err != nil {
		return wrapRequestScan(err)
	}
	cmd, err := tx.Exec(ctx, `
		UPDATE grants SET revoked_at = COALESCE(revoked_at, ?3), updated_at = ?3, revocation_generation = revocation_generation + 1
		WHERE host_id = ?1 AND device_id = ?2`, hostID, deviceID, at)
	if err != nil {
		return fmt.Errorf("revoke grant: %w", err)
	}
	if cmd.RowsAffected() == 0 {
		// Already revoked is an acceptable compensation result.
		var exists bool
		if err := tx.QueryRow(ctx, `
			SELECT EXISTS (SELECT 1 FROM grants WHERE host_id = ?1 AND device_id = ?2)`,
			hostID, deviceID).Scan(&exists); err != nil {
			return fmt.Errorf("check grant for revoke: %w", err)
		}
		if !exists {
			return ErrNotFound
		}
	}
	if _, err := tx.Exec(ctx, `DELETE FROM device_credentials WHERE device_id=?1 AND NOT EXISTS(SELECT 1 FROM grants WHERE device_id=?1 AND revoked_at IS NULL)`, deviceID); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// RevokeGrantGeneration revokes only the frozen grant generation. A delayed
// retry after re-pairing leaves the newer generation untouched and reports
// false. It is idempotent for the same generation.
func (s *Store) RevokeGrantGeneration(ctx context.Context, hostID, deviceID string, grantGeneration uint64, at time.Time) (bool, error) {
	return s.revokeGrantGeneration(ctx, hostID, deviceID, "", grantGeneration, at, nil)
}

// RevokeExactGrant revokes an Access grant only when the signed Host-owned ID
// and Access generation identify the same durable outcome.
func (s *Store) RevokeExactGrant(ctx context.Context, hostID, deviceID, grantID string, grantGeneration uint64, at time.Time, beforeWrite func()) (bool, error) {
	if grantID == "" || grantGeneration == 0 {
		return false, ErrConflict
	}
	return s.revokeGrantGeneration(ctx, hostID, deviceID, grantID, grantGeneration, at, beforeWrite)
}

func (s *Store) revokeGrantGeneration(ctx context.Context, hostID, deviceID, grantID string, grantGeneration uint64, at time.Time, beforeWrite func()) (bool, error) {
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return false, err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if _, err := tx.Exec(ctx, `SELECT ?1 /* pg_advisory_xact_lock */`, deviceID); err != nil {
		return false, err
	}
	var lockedID string
	if err := tx.QueryRow(ctx, "SELECT device_id FROM devices WHERE device_id=?1 /* FOR UPDATE */", deviceID).Scan(&lockedID); err != nil {
		if grantID != "" && errors.Is(err, pgx.ErrNoRows) {
			return false, tx.Commit(ctx)
		}
		return false, wrapRequestScan(err)
	}
	if grantID != "" {
		var exact bool
		if err := tx.QueryRow(ctx, `SELECT EXISTS(
			SELECT 1 FROM grants g JOIN pairing_outcomes p
				ON p.host_id=g.host_id AND p.device_id=g.device_id AND p.grant_generation=g.grant_generation
			WHERE g.host_id=?1 AND g.device_id=?2 AND g.grant_generation=?3 AND p.grant_id=?4)`,
			hostID, deviceID, int64(grantGeneration), grantID).Scan(&exact); err != nil {
			return false, fmt.Errorf("check exact grant: %w", err)
		}
		if !exact {
			return false, tx.Commit(ctx)
		}
	}
	if beforeWrite != nil {
		// The device transaction serializes authorization replacement while
		// the caller fences in-process dispatch for the matched grant.
		beforeWrite()
	}
	cmd, err := tx.Exec(ctx, `
		UPDATE grants
		SET revoked_at = COALESCE(revoked_at, ?4), updated_at = ?4,
		    revocation_generation = CASE WHEN revoked_at IS NULL THEN revocation_generation + 1 ELSE revocation_generation END
		WHERE host_id = ?1 AND device_id = ?2 AND grant_generation = ?3`,
		hostID, deviceID, int64(grantGeneration), at)
	if err != nil {
		return false, fmt.Errorf("revoke grant generation: %w", err)
	}
	if cmd.RowsAffected() == 0 {
		return false, tx.Commit(ctx)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM device_credentials WHERE device_id=?1 AND NOT EXISTS(SELECT 1 FROM grants WHERE device_id=?1 AND revoked_at IS NULL)`, deviceID); err != nil {
		return false, err
	}
	return true, tx.Commit(ctx)
}

// RevokeDeviceGrants revokes every live grant of a device in one transaction.
// It returns the affected host ids and whether the device exists. The ACL is
// database-derived, so the revocation is effective at commit.
func (s *Store) RevokeDeviceGrants(ctx context.Context, deviceID string, at time.Time) ([]string, bool, error) {
	return revokeDeviceGrants(ctx, s.poolBegin, deviceID, at)
}

func revokeDeviceGrants(ctx context.Context, begin func(context.Context) (pgx.Tx, error), deviceID string, at time.Time) ([]string, bool, error) {
	if at.IsZero() {
		at = time.Now().UTC()
	}
	tx, err := begin(ctx)
	if err != nil {
		return nil, false, fmt.Errorf("begin revoke device: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	// All pairing and global-revocation paths acquire the same device fence first.
	if _, err := tx.Exec(ctx, `SELECT ?1 /* pg_advisory_xact_lock */`, deviceID); err != nil {
		return nil, false, err
	}
	// A migrated session-only Device has no local devices row, but its live
	// managed session authorizes it on this node. Recognize either shape as an
	// existing Device so the route can revoke it (and repeated revocation stays
	// idempotent once the durable row below exists).
	var exists bool
	if err := tx.QueryRow(ctx, `
		SELECT EXISTS(SELECT 1 FROM devices WHERE device_id=?1)
		    OR EXISTS(SELECT 1 FROM device_sessions
		              WHERE device_id=?1 AND NOT revoked AND expires_at > ?2)`,
		deviceID, at).Scan(&exists); err != nil {
		return nil, false, fmt.Errorf("check device: %w", err)
	}
	if !exists {
		return nil, false, nil
	}

	// Materialize or advance the durable device fence. A session-only Device
	// gets a devices row on its first global revocation so the fence survives
	// the session tombstone and later session fallback cannot re-admit the
	// Device without a new active grant. An existing row keeps its fingerprint.
	if _, err := tx.Exec(ctx, `
		INSERT INTO devices (device_id, public_key_fingerprint, revocation_generation)
		VALUES (?1, '', 1)
		ON CONFLICT (device_id) DO UPDATE
			SET revocation_generation = devices.revocation_generation + 1`, deviceID); err != nil {
		return nil, true, err
	}
	// Global revocation terminates every managed App session of this Device in
	// the same transaction. A managed session is the fallback authority for a
	// migrated pair with no local grants row; leaving it live kept the Device
	// authorized after DELETE. Sibling devices are untouched.
	if _, err := tx.Exec(ctx, `UPDATE device_sessions SET revoked=1 WHERE device_id=?1 AND NOT revoked`, deviceID); err != nil {
		return nil, true, err
	}
	rows, err := tx.Query(ctx, `
		SELECT DISTINCT host_id FROM grants
		WHERE device_id = ?1 AND revoked_at IS NULL ORDER BY host_id`, deviceID)
	if err != nil {
		return nil, true, fmt.Errorf("list device grants: %w", err)
	}
	hosts := make([]string, 0)
	for rows.Next() {
		var hostID string
		if err := rows.Scan(&hostID); err != nil {
			rows.Close()
			return nil, true, err
		}
		hosts = append(hosts, hostID)
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return nil, true, fmt.Errorf("list device grants: %w", err)
	}
	if _, err := tx.Exec(ctx, `UPDATE grants SET revoked_at = ?2, updated_at = ?2
		WHERE device_id = ?1 AND revoked_at IS NULL`, deviceID, at); err != nil {
		return nil, true, fmt.Errorf("revoke device grants: %w", err)
	}
	if _, err := tx.Exec(ctx, "DELETE FROM device_credentials WHERE device_id=?1", deviceID); err != nil {
		return nil, true, err
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, true, fmt.Errorf("commit revoke device: %w", err)
	}
	return hosts, true, nil
}

// PendingRevocations returns every unacknowledged revocation for a host.
func (s *Store) PendingRevocations(ctx context.Context, hostID string) ([]Revocation, error) {
	rows, err := s.db.Query(ctx, `
		SELECT device_id, revoked_at, grant_generation FROM grants
		WHERE host_id = ?1 AND revoked_at IS NOT NULL AND replayed_at IS NULL
		ORDER BY revoked_at, device_id`, hostID)
	if err != nil {
		return nil, fmt.Errorf("list pending revocations: %w", err)
	}
	defer rows.Close()
	out := make([]Revocation, 0)
	for rows.Next() {
		var rev Revocation
		if err := rows.Scan(&rev.DeviceID, &rev.RevokedAt, &rev.GrantGeneration); err != nil {
			return nil, err
		}
		rev.HostID = hostID
		out = append(out, rev)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list pending revocations: %w", err)
	}
	return out, nil
}

// MarkRevocationsReplayed records the host acknowledgement. Only revocations
// that were already pending at the acknowledgement time are cleared, so a
// concurrent re-revocation stays pending.
func (s *Store) MarkRevocationsReplayed(ctx context.Context, hostID string, deviceIDs []string, revokedBefore, at time.Time, generations map[string]uint64) error {
	if len(deviceIDs) == 0 {
		return nil
	}
	for _, deviceID := range deviceIDs {
		_, err := s.db.Exec(ctx, `UPDATE grants SET replayed_at=?4,updated_at=?4
            WHERE host_id=?1 AND device_id=?2 AND revoked_at IS NOT NULL
              AND replayed_at IS NULL AND revoked_at <= ?3 AND grant_generation=?5`,
			hostID, deviceID, revokedBefore, at, generations[deviceID])
		if err != nil {
			return fmt.Errorf("mark revocations replayed: %w", err)
		}
	}
	return nil
}

// CountActiveGrants is a small component-test and diagnostics helper.
func (s *Store) CountActiveGrants(ctx context.Context, deviceID string) (int, error) {
	var count int
	err := s.db.QueryRow(ctx, `
		SELECT count(*) FROM grants WHERE device_id = ?1 AND revoked_at IS NULL`, deviceID).Scan(&count)
	if err != nil {
		return 0, fmt.Errorf("count active grants: %w", err)
	}
	return count, nil
}

// writePairedDevice never rebinds an existing device ID to another public key.
// A grant only pins the current key while it is live authority: an unrevoked
// grant from a superseded enrollment generation (left in place by eviction) is
// not live and must not block a rotated or repaired installation.
func writePairedDevice(ctx context.Context, tx pgx.Tx, hostID, deviceID, publicKeyFingerprint string, authHash []byte, enrollmentGeneration int64, at time.Time) error {
	if command, err := tx.Exec(ctx, `
		INSERT INTO devices (device_id, public_key_fingerprint, created_at, updated_at)
        VALUES (?1, ?2, ?3, ?3)
		ON CONFLICT (device_id) DO UPDATE
		SET public_key_fingerprint = EXCLUDED.public_key_fingerprint,
		    updated_at = EXCLUDED.updated_at
        WHERE devices.public_key_fingerprint = EXCLUDED.public_key_fingerprint
           OR NOT EXISTS (
               SELECT 1 FROM grants g
               WHERE g.device_id = EXCLUDED.device_id AND g.revoked_at IS NULL
                 AND (g.enrollment_generation = 0 OR EXISTS (
                     SELECT 1 FROM external_enrollments e
                     WHERE e.host_id = g.host_id AND e.generation = g.enrollment_generation
                       AND e.state = 'enrollment_ready' AND e.disabled_at IS NULL)))`,
		deviceID, publicKeyFingerprint, at); err != nil {
		if isUniqueViolation(err) {
			return fmt.Errorf("register device: %w", ErrConflict)
		}
		return fmt.Errorf("register device: %w", err)
	} else if command.RowsAffected() == 0 {
		return ErrConflict
	}

	// A repair of the only Host rotates credentials. Other live Hosts retain
	// their device credentials until an explicit global revocation.
	if _, err := tx.Exec(ctx, `DELETE FROM device_credentials WHERE device_id=?1 AND NOT EXISTS(
        SELECT 1 FROM grants WHERE device_id=?1 AND host_id<>?2 AND revoked_at IS NULL)`, deviceID, hostID); err != nil {
		return err
	}
	if command, err := tx.Exec(ctx, `INSERT INTO device_credentials(auth_hash,device_id,created_at) VALUES(?1,?2,?3)
        ON CONFLICT(auth_hash) DO UPDATE SET device_id=EXCLUDED.device_id WHERE device_credentials.device_id=EXCLUDED.device_id`, authHash, deviceID, at); err != nil {
		return fmt.Errorf("store device credential: %w", err)
	} else if command.RowsAffected() != 1 {
		return ErrConflict
	}

	if _, err := tx.Exec(ctx, `
		INSERT INTO grants (host_id, device_id, created_at, updated_at, revoked_at, replayed_at, grant_generation, enrollment_generation)
		VALUES (?1, ?2, ?3, ?3, NULL, NULL, 1, ?4)
		ON CONFLICT (host_id, device_id) DO UPDATE
		SET updated_at = EXCLUDED.updated_at, revoked_at = NULL, replayed_at = NULL,
		    grant_generation = grants.grant_generation + 1,
		    enrollment_generation = EXCLUDED.enrollment_generation`,
		hostID, deviceID, at, enrollmentGeneration); err != nil {
		return fmt.Errorf("create grant: %w", err)
	}

	return nil
}

func verifyPairingFences(ctx context.Context, tx pgx.Tx, operation *PairingOperation, hostID, deviceID string) (bool, error) {
	var err error
	if _, err = tx.Exec(ctx, `SELECT ?1 /* pg_advisory_xact_lock */`, deviceID); err != nil {
		return false, err
	}
	var generation, captured, hostGeneration, hostCaptured int64
	var finished []byte
	err = tx.QueryRow(ctx, `SELECT COALESCE((SELECT revocation_generation FROM devices WHERE device_id=?1),0)`, deviceID).Scan(&generation)
	if err != nil {
		return false, err
	}
	err = tx.QueryRow(ctx, `SELECT device_generation,host_generation,finish_hash FROM pairing_operations WHERE claim_id=?1 AND device_id=?2 AND host_id=?3`, operation.ClaimID, deviceID, hostID).Scan(&captured, &hostCaptured, &finished)
	if err != nil {
		return false, err
	}
	if len(finished) != 0 {
		return false, nil
	}
	err = tx.QueryRow(ctx, `SELECT COALESCE((SELECT revocation_generation FROM grants WHERE host_id=?1 AND device_id=?2),0)`, hostID, deviceID).Scan(&hostGeneration)
	if err != nil {
		return false, err
	}
	if generation != captured || hostGeneration != hostCaptured {
		return false, ErrPairingFenced
	}
	return true, nil
}

// CommitPairing consumes the invitation and activates the device/grant in one
// transaction. Failure never rotates an existing credential or revokes a grant.
// On success, notice.Body is filled with the same generation bound into its durable outbox row.
func (s *Store) CommitPairing(ctx context.Context, tokenHash []byte, hostID, deviceID, fingerprint string, authHash []byte, at time.Time, notice *whalereinv1.HostRequest, operation *PairingOperation) (bool, error) {
	return commitPairing(ctx, s.poolBegin, tokenHash, hostID, deviceID, fingerprint, authHash, at, notice, operation)
}

func commitPairing(ctx context.Context, begin func(context.Context) (pgx.Tx, error), tokenHash []byte, hostID, deviceID, fingerprint string, authHash []byte, at time.Time, notice *whalereinv1.HostRequest, operation *PairingOperation) (bool, error) {
	// Every durable grant must derive from a fenced HELLO operation.
	if operation == nil {
		return false, ErrConflict
	}
	var response whalereinv1.PairingClaimResponse
	if operation != nil {
		var claim whalereinv1.PairingClaim
		if notice == nil || proto.Unmarshal(operation.FinishResponse, &response) != nil || proto.Unmarshal(notice.Body, &claim) != nil ||
			response.DeviceToken != "" || len(operation.FinishHash) != 32 || response.ClaimId != operation.ClaimID ||
			claim.ClaimId != operation.ClaimID || response.HostId != hostID || response.DeviceId != deviceID ||
			response.Phase != whalereinv1.PairingPhase_PAIRING_PHASE_FINISH || identity.PublicKey(response.DevicePublicKey, response.DevicePqPublicKey) == nil ||
			claim.Phase != whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT || claim.DeviceId != deviceID ||
			claim.TokenHash != "" || !bytes.Equal(claim.DevicePublicKey, response.DevicePublicKey) || !bytes.Equal(claim.DevicePqPublicKey, response.DevicePqPublicKey) ||
			notice.RequestId == "" || notice.ExpiresAtUnixMs <= at.UnixMilli() || claim.ExpiresAtUnixMs < notice.ExpiresAtUnixMs ||
			notice.ProtocolVersion == 0 || notice.ProtocolVersion != response.ProtocolVersion {
			return false, ErrConflict
		}
		if fingerprint != identity.Fingerprint(identity.PublicKey(response.DevicePublicKey, response.DevicePqPublicKey)) {
			return false, ErrConflict
		}
	}
	tx, err := begin(ctx)
	if err != nil {
		return false, err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	cloud := IsCloudPairingHash(tokenHash)
	if cloud {
		if err := lockCloudHost(ctx, tx, hostID); err != nil {
			return false, err
		}
	}
	proceed, err := verifyPairingFences(ctx, tx, operation, hostID, deviceID)
	if err != nil || !proceed {
		return false, err
	}
	if cloud {
		if err := verifyCloudPairing(ctx, tx, operation, hostID, deviceID); err != nil {
			return false, err
		}
	}

	command, err := tx.Exec(ctx, `UPDATE pairing_tokens SET used_at=?2,updated_at=?2 WHERE token_hash=?1 AND host_id=?3 AND used_at IS NULL AND expires_at>?2`, tokenHash, at, hostID)
	if err != nil {
		return false, err
	}
	if command.RowsAffected() != 1 {
		return false, nil
	}
	enrollmentGeneration := int64(0)
	if cloud {
		enrollmentGeneration = revisionGeneration(operation.CloudEnrollmentRevision)
	}
	if err := writePairedDevice(ctx, tx, hostID, deviceID, fingerprint, authHash, enrollmentGeneration, at); err != nil {
		return false, err
	}
	var committedBody []byte
	if notice != nil {
		if notice.HostId != hostID || notice.DeviceId != deviceID || notice.Kind != whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE {
			return false, ErrConflict
		}
		var generation uint64
		if err := tx.QueryRow(ctx, "SELECT grant_generation FROM grants WHERE host_id=?1 AND device_id=?2", hostID, deviceID).Scan(&generation); err != nil {
			return false, err
		}
		var claim whalereinv1.PairingClaim
		if err := proto.Unmarshal(notice.Body, &claim); err != nil {
			return false, ErrConflict
		}
		claim.GrantGeneration = generation
		committedBody, err = proto.Marshal(&claim)
		if err != nil {
			return false, err
		}
		// The COMMIT evidence lives in pairing_evidence, which is also the
		// durable outbox for the Host notice. It is written in the same
		// transaction that activates the grant, so operation and evidence can
		// never diverge.
		if err := insertPairingEvidenceTx(ctx, tx, PairingEvidence{
			OperationID: operation.ClaimID, RequestID: notice.RequestId,
			TokenHash: tokenHash, HostID: hostID, DeviceID: deviceID, Fingerprint: fingerprint,
			AuthHash: authHash, Protocol: notice.ProtocolVersion, Notice: committedBody,
			SessionID: operation.CloudSessionID, TraceID: notice.TraceId,
			CreatedAt: at, UpdatedAt: at, ExpiresAt: time.UnixMilli(notice.ExpiresAtUnixMs),
		}); err != nil {
			return false, err
		}
	}
	if operation != nil {
		op := operation
		var generation uint64
		if err := tx.QueryRow(ctx, "SELECT grant_generation FROM grants WHERE host_id=?1 AND device_id=?2", hostID, deviceID).Scan(&generation); err != nil {
			return false, err
		}
		cmd, err := tx.Exec(ctx, `UPDATE pairing_operations SET finish_hash=?2,finish_response=?3,commit_request_id=?4,grant_generation=?5,auth_hash=?6
            WHERE claim_id=?1 AND token_hash=?7 AND host_id=?8 AND device_id=?9 AND finish_hash IS NULL AND expires_at>?10`,
			op.ClaimID, op.FinishHash, op.FinishResponse, notice.RequestId, generation, authHash, tokenHash, hostID, deviceID, at)
		if err != nil {
			return false, err
		}
		if cmd.RowsAffected() != 1 {
			return false, ErrConflict
		}
		_, err = tx.Exec(ctx, `INSERT INTO pairing_outcomes(claim_id,token_hash,host_id,device_id,finish_hash,grant_generation,auth_hash,commit_request_id,device_public_key,protocol_version,commit_binding_verified)
		  VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,true)`, op.ClaimID, tokenHash, hostID, deviceID, op.FinishHash, generation, authHash, notice.RequestId, identity.PublicKey(response.DevicePublicKey, response.DevicePqPublicKey), response.ProtocolVersion)
		if err != nil {
			return false, err
		}
		// Bind the Host-approved ID before activation so an intervening
		// revocation can fence this exact generation.
		if response.GrantId != "" {
			if _, err := tx.Exec(ctx, "UPDATE pairing_outcomes SET grant_id=?2 WHERE claim_id=?1", op.ClaimID, response.GrantId); err != nil {
				return false, err
			}
		}
	}
	// The device fence and other PostgreSQL row locks may have delayed this
	// transaction after the caller sampled its clock. Check real database time
	// immediately before commit so the original deadlines cannot be extended.
	var databaseNow, tokenExpiry, operationExpiry time.Time
	if err := tx.QueryRow(ctx, `SELECT (unixepoch()*1000),t.expires_at,p.expires_at
		FROM pairing_tokens t JOIN pairing_operations p ON p.token_hash=t.token_hash
		WHERE t.token_hash=?1 AND t.host_id=?2 AND p.claim_id=?3 AND p.host_id=?2 AND p.device_id=?4`, tokenHash, hostID, operation.ClaimID, deviceID).Scan(&databaseNow, &tokenExpiry, &operationExpiry); err != nil {
		return false, err
	}
	if databaseNow.Before(at) {
		databaseNow = at
	}
	// A database clock behind Access must not extend the caller's deadline.
	if applicationNow := time.Now().UTC(); databaseNow.Before(applicationNow) {
		databaseNow = applicationNow
	}
	if !databaseNow.Before(tokenExpiry) || (cloud && !databaseNow.Before(operation.CloudAuthorizationExpiry)) {
		return false, ErrPairingInvitationExpired
	}
	if !databaseNow.Before(operationExpiry) || databaseNow.UnixMilli() >= notice.ExpiresAtUnixMs {
		return false, ErrPairingIntentExpired
	}
	if err := tx.Commit(ctx); err != nil {
		return false, err
	}
	// The direct publish must carry exactly the generation persisted in the outbox.
	if notice != nil {
		notice.Body = committedBody
	}
	return true, nil
}

// AdmissionGrant is the authorization record the realtime admission cache
// needs. Generation values let callers detect superseded loads and revocations.
type AdmissionGrant struct {
	HostID                     string
	DeviceID                   string
	Active                     bool
	GrantGeneration            uint64
	RevocationGeneration       uint64
	DeviceRevocationGeneration uint64
	// EnrollmentGeneration is the managed Host enrollment this grant belongs
	// to. Zero is the Standalone generation.
	EnrollmentGeneration uint64
}

// AdmissionGrantFor reads one grant revision, including revoked rows so a
// stale cache entry cannot be mistaken for current authority. In Cloud mode,
// when no local grant row exists (e.g. after a Host migrates to this node),
// an active workspace-matched Device Session authorizes the Host unless
// explicitly revoked.
func (s *Store) AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (AdmissionGrant, error) {
	row := s.poolQueryRow(ctx, `
		SELECT g.host_id, g.device_id, g.active, g.grant_generation,
		       g.revocation_generation, d.revocation_generation, g.enrollment_generation
		FROM grant_authority g JOIN devices d ON d.device_id = g.device_id
		WHERE g.host_id = ?1 AND g.device_id = ?2`, hostID, deviceID)
	grant, err := scanAdmissionGrant(row)
	if err == nil {
		return grant, nil
	}
	if !errors.Is(err, ErrNotFound) {
		return AdmissionGrant{}, err
	}
	wsRow := s.poolQueryRow(ctx, `
		SELECT e.host_id, s.device_id, 1, 1, 0, 0, e.generation
		FROM external_enrollments e
		JOIN device_sessions s ON s.workspace_id = e.workspace_id
		WHERE e.host_id = ?1 AND s.device_id = ?2
		  AND e.state = 'enrollment_ready' AND e.disabled_at IS NULL
		  AND NOT s.revoked AND s.expires_at > (unixepoch()*1000)
		  AND NOT EXISTS (
			  SELECT 1 FROM external_device_revocations r
			  WHERE r.host_id = e.host_id AND r.device_id = s.device_id AND (r.generation = 0 OR r.generation = e.generation)
		  )
		  AND `+sessionDeviceRevocationFenceSQL+`
		LIMIT 1`, hostID, deviceID)
	return scanAdmissionGrant(wsRow)
}

// ListAdmissionGrants reads every grant revision for startup and periodic
// reconciliation, including live session-only fallback rows that
// AdmissionGrantFor authorizes when no local grant row exists. Rows are ordered
// for deterministic tests.
func (s *Store) ListAdmissionGrants(ctx context.Context) ([]AdmissionGrant, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT g.host_id, g.device_id, g.active, g.grant_generation,
		       g.revocation_generation, d.revocation_generation, g.enrollment_generation
		FROM grant_authority g JOIN devices d ON d.device_id = g.device_id
		UNION
		SELECT e.host_id, s.device_id, 1, 1, 0, 0, e.generation
		FROM external_enrollments e
		JOIN device_sessions s ON s.workspace_id = e.workspace_id
		WHERE e.state = 'enrollment_ready' AND e.disabled_at IS NULL
		  AND NOT s.revoked AND s.expires_at > (unixepoch()*1000)
		  AND NOT EXISTS (
			  SELECT 1 FROM grants g JOIN devices d ON d.device_id = g.device_id
			  WHERE g.host_id = e.host_id AND g.device_id = s.device_id
		  )
		  AND NOT EXISTS (
			  SELECT 1 FROM external_device_revocations r
			  WHERE r.host_id = e.host_id AND r.device_id = s.device_id
			    AND (r.generation = 0 OR r.generation = e.generation)
		  )
		  AND `+sessionDeviceRevocationFenceSQL+`
		ORDER BY 1, 2`)
	if err != nil {
		return nil, fmt.Errorf("list admission grants: %w", err)
	}
	defer rows.Close()
	grants := make([]AdmissionGrant, 0)
	for rows.Next() {
		grant, err := scanAdmissionGrant(rows)
		if err != nil {
			return nil, err
		}
		grants = append(grants, grant)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list admission grants: %w", err)
	}
	return grants, nil
}

func scanAdmissionGrant(row interface{ Scan(...any) error }) (AdmissionGrant, error) {
	var grant AdmissionGrant
	err := row.Scan(&grant.HostID, &grant.DeviceID, &grant.Active, &grant.GrantGeneration,
		&grant.RevocationGeneration, &grant.DeviceRevocationGeneration, &grant.EnrollmentGeneration)
	if err != nil {
		return AdmissionGrant{}, wrapRequestScan(err)
	}
	return grant, nil
}

// ListHostGrants reads every grant revision for one Host, including live
// session-only fallback rows, with the same authority and revocation rules as
// AdmissionGrantFor. Host WebSocket policy projection uses it to authorize
// direct device-scoped previews, and ReconcileHost uses it to warm the grant
// cache.
func (s *Store) ListHostGrants(ctx context.Context, hostID string) ([]AdmissionGrant, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT g.host_id, g.device_id, g.active, g.grant_generation,
		       g.revocation_generation, d.revocation_generation, g.enrollment_generation
		FROM grant_authority g JOIN devices d ON d.device_id = g.device_id
		WHERE g.host_id = ?1
		UNION
		SELECT e.host_id, s.device_id, 1, 1, 0, 0, e.generation
		FROM external_enrollments e
		JOIN device_sessions s ON s.workspace_id = e.workspace_id
		WHERE e.host_id = ?1
		  AND e.state = 'enrollment_ready' AND e.disabled_at IS NULL
		  AND NOT s.revoked AND s.expires_at > (unixepoch()*1000)
		  AND NOT EXISTS (
			  SELECT 1 FROM grants g JOIN devices d ON d.device_id = g.device_id
			  WHERE g.host_id = e.host_id AND g.device_id = s.device_id
		  )
		  AND NOT EXISTS (
			  SELECT 1 FROM external_device_revocations r
			  WHERE r.host_id = e.host_id AND r.device_id = s.device_id
			    AND (r.generation = 0 OR r.generation = e.generation)
		  )
		  AND `+sessionDeviceRevocationFenceSQL+`
		ORDER BY 2`, hostID)
	if err != nil {
		return nil, fmt.Errorf("list host grants: %w", err)
	}
	defer rows.Close()
	grants := make([]AdmissionGrant, 0)
	for rows.Next() {
		grant, err := scanAdmissionGrant(rows)
		if err != nil {
			return nil, err
		}
		grants = append(grants, grant)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list host grants: %w", err)
	}
	return grants, nil
}

// ListDeviceGrants reads every grant revision for one device. Relay policy
// projection uses it when a device connects.
func (s *Store) ListDeviceGrants(ctx context.Context, deviceID string) ([]AdmissionGrant, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT g.host_id, g.device_id, g.active, g.grant_generation,
		       g.revocation_generation, d.revocation_generation, g.enrollment_generation
		FROM grant_authority g JOIN devices d ON d.device_id = g.device_id
		WHERE g.device_id = ?1
		ORDER BY g.host_id`, deviceID)
	if err != nil {
		return nil, fmt.Errorf("list device grants: %w", err)
	}
	defer rows.Close()
	grants := make([]AdmissionGrant, 0)
	for rows.Next() {
		grant, err := scanAdmissionGrant(rows)
		if err != nil {
			return nil, err
		}
		grants = append(grants, grant)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list device grants: %w", err)
	}
	return grants, nil
}
