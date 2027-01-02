package store

import (
	"context"
	"errors"
	"time"

	"github.com/jackc/pgx/v5"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// DeviceSession describes one installed regional permission.
type DeviceSession struct {
	ID, WorkspaceID, RegionID, DeviceID, KeyFingerprint, AuthorityRevision string
	CredentialHash                                                         []byte
	ProofPublicKey                                                         []byte
	Revision                                                               int64
	ExpiresAt                                                              time.Time
}

// sessionDeviceRevocationFenceSQL fences every session-only fallback path for
// a Device that was globally revoked on this node (devices.revocation_generation
// advanced). It is used where a local grant row would otherwise be the only
// authority: AdmissionGrantFor/ListAdmissionGrants/ListHostGrants session
// fallback, payload session authority and request stamp fallback. A repaired
// Device is authorized through its new active grant row, never by reviving
// fallback for sibling Hosts. The alias s must name device_sessions.
const sessionDeviceRevocationFenceSQL = `NOT EXISTS (
	SELECT 1 FROM devices dv
	WHERE dv.device_id = s.device_id AND dv.revocation_generation > 0)`

// sessionDeviceRepairFenceSQL fences a managed session whose Device was
// globally revoked unless an active local grant re-admits the Device. It is
// used only for whole-session validity (ActiveDeviceSession and the queued-work
// lock), where a confirmed repair pairing on any Host yields a valid global
// session; per-Host authority (deviceSessionHostScope, requests.go) uses a
// host-scoped lift so a repair on one Host never reopens a sibling Host. A
// revoked old session stays dead because session revocation is checked
// separately, and a session-only Device with no local grant stays fenced. The
// alias s must name device_sessions.
const sessionDeviceRepairFenceSQL = `NOT EXISTS (
	SELECT 1 FROM devices dv
	WHERE dv.device_id = s.device_id AND dv.revocation_generation > 0
	  AND NOT EXISTS (SELECT 1 FROM grant_authority ag
	                  WHERE ag.device_id = s.device_id AND ag.active))`

// DeviceSessionPairing is the durable state of one pairing bound to the
// current Device session. GrantID is populated only for a ready outcome whose
// Host-owned grant is still active; a terminal or pending outcome never
// exposes a stale grant identity.
type DeviceSessionPairing struct {
	State   string
	GrantID string
}

// AdmitDeviceSession caches the verified claims of one signed permit. The
// permit is the single source of authority; this row is only the local
// admission record that request and pairing transactions can read. A newer
// permit for the same session replaces the credential digest, while a revoked
// session or a different identity can never be revived by a replayed permit.
func (s *Store) AdmitDeviceSession(ctx context.Context, permission DeviceSession, now time.Time) error {
	if !permission.ExpiresAt.After(now) || permission.Revision <= 0 || len(permission.CredentialHash) != 32 {
		return ErrNotFound
	}
	tag, err := s.db.Exec(ctx, `
		INSERT INTO device_sessions (session_id,workspace_id,region_id,device_id,key_fingerprint,
			authority_revision, credential_hash,revision,expires_at,proof_public_key,revoked)
		VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0)
		ON CONFLICT (session_id) DO UPDATE SET revision=excluded.revision,expires_at=excluded.expires_at,
			authority_revision=excluded.authority_revision, credential_hash=excluded.credential_hash
		WHERE NOT device_sessions.revoked
			AND device_sessions.workspace_id=excluded.workspace_id
			AND device_sessions.region_id=excluded.region_id
			AND device_sessions.device_id=excluded.device_id
			AND device_sessions.key_fingerprint=excluded.key_fingerprint
			AND (device_sessions.revision < excluded.revision OR
		         (device_sessions.revision=excluded.revision AND device_sessions.expires_at=excluded.expires_at
				 AND device_sessions.authority_revision=excluded.authority_revision))`,
		permission.ID, permission.WorkspaceID, permission.RegionID, permission.DeviceID,
		permission.KeyFingerprint, permission.AuthorityRevision, permission.CredentialHash, permission.Revision,
		permission.ExpiresAt, permission.ProofPublicKey)
	if err == nil && tag.RowsAffected() == 0 {
		return ErrPairingFenced
	}
	return err
}

// RevokeDeviceSession creates a durable, terminal fence, even for an unknown session.
func (s *Store) RevokeDeviceSession(ctx context.Context, id string, revision int64) error {
	_, err := s.db.Exec(ctx, `
		INSERT INTO device_sessions (session_id,revision,revoked) VALUES (?1,?2,true)
		ON CONFLICT (session_id) DO UPDATE SET revision=max(device_sessions.revision,excluded.revision),revoked=true`, id, revision)
	return err
}

// DeviceSessionByCredential validates the credential without requiring a grant.
// A first-time Device must authenticate before its initial pairing.
func (s *Store) DeviceSessionByCredential(ctx context.Context, digest []byte, now time.Time) (DeviceSession, error) {
	return scanDeviceSession(s.db.QueryRow(ctx, `
		SELECT session_id,workspace_id,region_id,device_id,key_fingerprint,authority_revision,revision,expires_at,proof_public_key
		FROM device_sessions WHERE credential_hash=?1 AND NOT revoked AND expires_at>?2`, digest, now))
}

// ActiveDeviceSession checks the installed permission for live use.
func (s *Store) ActiveDeviceSession(ctx context.Context, id string, now time.Time) (DeviceSession, error) {
	return scanDeviceSession(s.db.QueryRow(ctx, `
		SELECT s.session_id,s.workspace_id,s.region_id,s.device_id,s.key_fingerprint,s.authority_revision,s.revision,s.expires_at,s.proof_public_key
		FROM device_sessions s WHERE s.session_id=?1 AND NOT s.revoked AND s.expires_at>?2
		  AND `+sessionDeviceRepairFenceSQL, id, now))
}

func scanDeviceSession(row interface{ Scan(...any) error }) (DeviceSession, error) {
	var permission DeviceSession
	err := row.Scan(&permission.ID, &permission.WorkspaceID, &permission.RegionID, &permission.DeviceID,
		&permission.KeyFingerprint, &permission.AuthorityRevision, &permission.Revision, &permission.ExpiresAt,
		&permission.ProofPublicKey)
	return permission, wrapRequestScan(err)
}

// deviceSessionHostScope is shared by policy projection and Host paging.
// In Cloud/External mode, a Central-signed Device Session authorizes any ready
// Host enrolled in the same workspace unless explicitly revoked or key-mismatched.
const deviceSessionHostScope = ` FROM external_enrollments e
		JOIN hosts h ON h.host_id=e.host_id
		WHERE e.workspace_id=?3 AND e.state='enrollment_ready' AND e.disabled_at IS NULL
		AND NOT EXISTS (SELECT 1 FROM external_device_revocations r
			WHERE r.host_id=e.host_id AND r.device_id=?1 AND (r.generation=0 OR r.generation=e.generation))
		AND NOT EXISTS (SELECT 1 FROM grant_authority g
			WHERE g.host_id=e.host_id AND g.device_id=?1 AND NOT g.active)
		AND NOT EXISTS (SELECT 1 FROM devices dv
			WHERE dv.device_id=?1 AND dv.revocation_generation>0
			  AND NOT EXISTS (SELECT 1 FROM grant_authority ag
			                  WHERE ag.host_id=e.host_id AND ag.device_id=?1 AND ag.active))
		AND NOT EXISTS (SELECT 1 FROM devices d
			WHERE d.device_id=?1 AND d.public_key_fingerprint<>'' AND d.public_key_fingerprint<>?2)`

// DeviceSessionHosts restricts the Device's access to the permit's workspace
// and the enrolled key. A Device ID alone never establishes session authority.
func (s *Store) DeviceSessionHosts(ctx context.Context, permission DeviceSession) (map[string]bool, error) {
	rows, err := s.poolQuery(ctx, `SELECT e.host_id`+deviceSessionHostScope, permission.DeviceID, permission.KeyFingerprint, permission.WorkspaceID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	hosts := make(map[string]bool)
	for rows.Next() {
		var host string
		if err := rows.Scan(&host); err != nil {
			return nil, err
		}
		hosts[host] = true
	}
	return hosts, rows.Err()
}

// DeviceSessionAllowsHost performs a single-row existence check for one Host
// under the managed session's workspace scope, avoiding a full-workspace scan
// and map allocation on the AuthorizeHost hot path.
func (s *Store) DeviceSessionAllowsHost(ctx context.Context, permission DeviceSession, hostID string) (bool, error) {
	var allowed bool
	err := s.poolQueryRow(ctx, `SELECT EXISTS(SELECT 1`+deviceSessionHostScope+` AND e.host_id=?4)`,
		permission.DeviceID, permission.KeyFingerprint, permission.WorkspaceID, hostID).Scan(&allowed)
	return allowed, err
}

// DeviceSessionPairingOutcome reports the pairing bound to the current Device,
// workspace and requested Host, together with the committed Host-owned grant
// identity when the outcome is ready. A missing outcome is distinct from a
// durable terminal fence, even when a renewal or response is in flight.
func (s *Store) DeviceSessionPairingOutcome(ctx context.Context, permission DeviceSession, hostID, claimID string) (DeviceSessionPairing, error) {
	var state, grantID string
	err := s.poolQueryRow(ctx, `
		SELECT CASE
			WHEN e.disabled_at IS NOT NULL OR e.state='enrollment_disabled'
				OR r.host_id IS NOT NULL OR g.revoked_at IS NOT NULL THEN 'terminal'
			WHEN g.device_id IS NOT NULL AND g.enrollment_generation<>e.generation AND g.enrollment_generation<>0 THEN 'terminal'
			WHEN o.claim_id IS NOT NULL AND g.device_id IS NOT NULL AND o.grant_generation<>g.grant_generation THEN 'terminal'
			WHEN o.host_confirmed AND o.host_confirmation_verified AND o.commit_binding_verified
				AND o.grant_generation=g.grant_generation AND g.revoked_at IS NULL THEN 'ready'
			WHEN p.expires_at <= (unixepoch()*1000) OR prior.revoked
				OR p.authority_revision<>?6 OR prior.authority_revision<>p.authority_revision THEN 'terminal'
			ELSE 'pending' END,
			COALESCE(o.grant_id,'')
		FROM pairing_device_sessions p
		JOIN device_sessions prior ON prior.session_id=p.session_id
		JOIN external_enrollments e ON e.host_id=p.host_id AND e.workspace_id=p.workspace_id
		LEFT JOIN pairing_outcomes o ON o.claim_id=p.claim_id
		LEFT JOIN grants g ON g.host_id=p.host_id AND g.device_id=p.device_id
		LEFT JOIN external_device_revocations r ON r.host_id=p.host_id AND r.device_id=p.device_id
			AND (r.generation=e.generation OR r.generation=0)
		WHERE p.claim_id=?1 AND p.host_id=?2 AND p.device_id=?3 AND p.workspace_id=?4
		AND prior.key_fingerprint=?5`, claimID, hostID, permission.DeviceID, permission.WorkspaceID,
		permission.KeyFingerprint, permission.AuthorityRevision).Scan(&state, &grantID)
	if err != nil {
		return DeviceSessionPairing{}, wrapRequestScan(err)
	}
	if state != "ready" {
		grantID = ""
	}
	return DeviceSessionPairing{State: state, GrantID: grantID}, nil
}

// DeviceSessionPairingStatus reports only the state of a pairing bound to the
// current Device, workspace and requested Host.
func (s *Store) DeviceSessionPairingStatus(ctx context.Context, permission DeviceSession, hostID, claimID string) (string, error) {
	outcome, err := s.DeviceSessionPairingOutcome(ctx, permission, hostID, claimID)
	return outcome.State, err
}

// lockActiveDeviceSession serializes admitting new work with explicit
// revocation. The timestamp is evaluated after PostgreSQL obtains the lock.
func lockActiveDeviceSession(ctx context.Context, tx pgx.Tx, id, deviceID, workspaceID, authority string) error {
	var active bool
	err := tx.QueryRow(ctx, `SELECT NOT s.revoked AND s.expires_at>(unixepoch()*1000)
		AND `+sessionDeviceRepairFenceSQL+`
		FROM device_sessions s WHERE s.session_id=?1 AND s.device_id=?2 AND (?3='' OR s.workspace_id=?3)
		AND (?4='' OR s.authority_revision=?4) /* FOR SHARE */`, id, deviceID, workspaceID, authority).Scan(&active)
	if errors.Is(err, pgx.ErrNoRows) || (err == nil && !active) {
		return ErrDeviceSessionEnded
	}
	return err
}

// ErrDeviceSessionEnded means the request's original permission is inactive.
var ErrDeviceSessionEnded = errors.New("device session ended")

// PublishDuringDeviceSession verifies that the request's managed session and
// recorded enrollment generation are still live before invoking publish. The
// read-only verification transaction is always closed before publish runs so
// network I/O never holds the sole SQLite connection or self-deadlocks
// concurrent store reads. Standalone and legacy rows with no session scope
// keep their historical path.
func (s *Store) PublishDuringDeviceSession(ctx context.Context, requestID string, publish func() error) error {
	var sessionID, authority *string
	var hostID, deviceID string
	var kind int
	var enrollment int64
	err := s.poolQueryRow(ctx, `SELECT device_session_id,device_session_authority,host_id,device_id,kind,
		COALESCE(enrollment_generation,0) FROM requests WHERE request_id=?1`, requestID).
		Scan(&sessionID, &authority, &hostID, &deviceID, &kind, &enrollment)
	if err != nil {
		return wrapRequestScan(err)
	}
	if sessionID == nil {
		return publish()
	}
	current := servingDeviceSessionAuthority(ctx)
	if authority == nil || (current != "" && *authority != current) {
		return ErrDeviceSessionEnded
	}
	if err := s.verifyDeviceSessionPublish(ctx, *sessionID, deviceID, hostID, *authority, kind, enrollment); err != nil {
		return err
	}
	return publish()
}

func (s *Store) verifyDeviceSessionPublish(ctx context.Context, sessionID, deviceID, hostID, authority string, kind int, enrollment int64) error {
	tx, err := s.poolReadBegin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if err := lockActiveDeviceSession(ctx, tx, sessionID, deviceID, "", authority); err != nil {
		return err
	}
	if kind != int(whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE) {
		var granted bool
		err := tx.QueryRow(ctx, `SELECT EXISTS (
			SELECT 1 FROM external_enrollments e
			JOIN device_sessions s ON s.workspace_id=e.workspace_id
			LEFT JOIN grants g ON g.host_id=e.host_id AND g.device_id=?2
			WHERE s.session_id=?1 AND e.host_id=?3
			AND e.state='enrollment_ready' AND e.disabled_at IS NULL
			AND NOT EXISTS (SELECT 1 FROM external_device_revocations r
				WHERE r.host_id=e.host_id AND r.device_id=?2 AND (r.generation=0 OR r.generation=e.generation))
			AND NOT EXISTS (SELECT 1 FROM grant_authority ga
				WHERE ga.host_id=e.host_id AND ga.device_id=?2 AND NOT ga.active)
			AND (COALESCE(g.enrollment_generation, e.generation)=?4
			     OR (?4=0 AND COALESCE(g.enrollment_generation, e.generation) IN (0,1))))`,
			sessionID, deviceID, hostID, enrollment).Scan(&granted)
		if err != nil {
			return err
		}
		if !granted {
			return ErrDeviceSessionEnded
		}
	}
	return nil
}

// SessionCancellationReason distinguishes explicit or elapsed session authority
// from client poll inactivity while retaining the same exact journal identity.
func (s *Store) SessionCancellationReason(ctx context.Context, requestID string) (bool, error) {
	var ended bool
	err := s.poolQueryRow(ctx, `SELECT EXISTS(
		SELECT 1 FROM requests r JOIN device_sessions s ON s.session_id=r.device_session_id
		WHERE r.request_id=?1 AND (s.revoked OR s.expires_at<=(unixepoch()*1000)
			OR s.authority_revision IS DISTINCT FROM r.device_session_authority
			OR (?2<>'' AND s.authority_revision<>?2)))`, requestID, servingDeviceSessionAuthority(ctx)).Scan(&ended)
	return ended, err
}

type requestSessionKey struct{}

// WithRequestDeviceSession binds lease extensions to the caller's session.
func WithRequestDeviceSession(ctx context.Context, id string) context.Context {
	if id == "" {
		return ctx
	}
	return context.WithValue(ctx, requestSessionKey{}, id)
}

type sessionAuthorityKey struct{}

// WithDeviceSessionAuthority records this server's serving authority for
// queued forwarding, confirmation and lease reconciliation.
func WithDeviceSessionAuthority(ctx context.Context, revision string) context.Context {
	if revision == "" {
		return ctx
	}
	return context.WithValue(ctx, sessionAuthorityKey{}, revision)
}

func servingDeviceSessionAuthority(ctx context.Context) string {
	authority, _ := ctx.Value(sessionAuthorityKey{}).(string)
	return authority
}

func applyDeviceSessionAuthority(ctx context.Context, tx pgx.Tx) error {
	authority := servingDeviceSessionAuthority(ctx)
	if authority == "" {
		return nil
	}
	_, err := tx.Exec(ctx, `INSERT OR REPLACE INTO app_settings(key,value) VALUES ('whalerein.session_authority',?1)`, authority)
	return err
}

// EarliestSessionExpiry returns the earliest absolute deadline among live
// managed App sessions. It is an aggregate only; no identity is exposed.
func (s *Store) EarliestSessionExpiry(ctx context.Context) (time.Time, bool, error) {
	var expires *time.Time
	if err := s.db.QueryRow(ctx, `SELECT MIN(expires_at) FROM device_sessions
		WHERE NOT revoked AND expires_at IS NOT NULL`).Scan(&expires); err != nil {
		return time.Time{}, false, err
	}
	if expires == nil {
		return time.Time{}, false, nil
	}
	return *expires, true, nil
}

// DeviceSessionHasProof reports whether the exact live session has an
// App-session proof key. Access uses this only to mark Host dispatch policy.
func (s *Store) DeviceSessionHasProof(ctx context.Context, id string) (bool, error) {
	if s == nil || s.db == nil {
		return false, ErrUnavailable
	}
	var expected bool
	err := s.db.QueryRow(ctx, `SELECT NOT revoked AND length(proof_public_key)=32
		FROM device_sessions WHERE session_id=?1`, id).Scan(&expected)
	if err != nil {
		return false, wrapRequestScan(err)
	}
	return expected, nil
}
