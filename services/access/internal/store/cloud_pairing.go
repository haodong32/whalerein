package store

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

// CloudPairingHashTag distinguishes portable authorization records from
// Standalone invitation SHA-256 digests without exposing a redeemable token.
const CloudPairingHashTag byte = 1

// ErrCloudGrantMissing distinguishes an authorized empty grant from a missing Host.
var ErrCloudGrantMissing = errors.New("cloud device grant is missing")

func IsCloudPairingHash(hash []byte) bool {
	return len(hash) == 33 && hash[0] == CloudPairingHashTag
}

func lockCloudHost(ctx context.Context, tx pgx.Tx, hostID string) error {
	_, err := tx.Exec(ctx, `SELECT ?1 /* pg_advisory_xact_lock */`, hostID)
	return err
}

func verifyCloudPairing(ctx context.Context, tx pgx.Tx, op *PairingOperation, hostID, deviceID string) error {
	if op.CloudSessionID != "" {
		if err := lockActiveDeviceSession(ctx, tx, op.CloudSessionID, deviceID, op.CloudWorkspaceID, servingDeviceSessionAuthority(ctx)); err != nil {
			if errors.Is(err, ErrDeviceSessionEnded) {
				return ErrPairingFenced
			}
			return err
		}
		var bound bool
		err := tx.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM pairing_device_sessions
			WHERE claim_id=?1 AND session_id=?2 AND host_id=?3 AND device_id=?4
			AND authority_revision=(SELECT authority_revision FROM device_sessions WHERE session_id=?2))`,
			op.ClaimID, op.CloudSessionID, hostID, deviceID).Scan(&bound)
		if err != nil {
			return err
		}
		if !bound {
			return ErrPairingFenced
		}
	}
	var eligible bool
	eligibility := `
		SELECT EXISTS(SELECT 1 FROM external_enrollments
			WHERE host_id=?1 AND workspace_id=?3 AND enrollment_revision=?4 AND state='enrollment_ready' AND disabled_at IS NULL)
		AND NOT EXISTS(SELECT 1 FROM external_device_revocations r
			WHERE r.host_id=?1 AND r.device_id=?2
			  AND (r.generation = 0 OR r.generation = (SELECT generation FROM external_enrollments WHERE host_id=?1)))
		AND NOT EXISTS(SELECT 1 FROM external_device_key_fences f
			WHERE f.workspace_id=?3 AND f.host_id=?1 AND f.device_id=?2 AND ?5 < f.min_key_generation)`
	if op.CloudSessionID == "" {
		eligibility += ` AND NOT EXISTS(SELECT 1 FROM grants WHERE host_id=?1 AND device_id=?2)`
	} else {
		// A new pairing may replace a grant that is revoked (its revocation
		// fence and key generation are checked above and must already be
		// cleared for a deliberate re-enrollment), belongs to a superseded
		// enrollment generation, or is an unconfirmed grant incarnation whose
		// App session is terminal. A live confirmed grant for the current
		// generation still blocks replacement, and exact Host acknowledgments
		// for stale incarnations continue to fence delayed work.
		eligibility += ` AND NOT EXISTS(SELECT 1 FROM grants g WHERE g.host_id=?1 AND g.device_id=?2
			AND g.revoked_at IS NULL
			AND (g.enrollment_generation = COALESCE((SELECT generation FROM external_enrollments WHERE host_id=?1), -1)
			     OR g.enrollment_generation = 0)
			AND NOT EXISTS (
				SELECT 1 FROM pairing_outcomes o
				JOIN pairing_device_sessions p ON p.claim_id=o.claim_id
				JOIN device_sessions prior ON prior.session_id=p.session_id
				WHERE o.host_id=g.host_id AND o.device_id=g.device_id AND o.grant_generation=g.grant_generation
				  AND NOT (o.host_confirmed AND o.host_confirmation_verified AND o.commit_binding_verified)
				  AND (prior.revoked OR p.expires_at<=(unixepoch()*1000) OR prior.authority_revision<>p.authority_revision
				       OR p.authority_revision<>(SELECT authority_revision FROM device_sessions WHERE session_id=?6))
			))`
	}
	args := []any{hostID, deviceID, op.CloudWorkspaceID, op.CloudEnrollmentRevision, op.CloudDeviceKeyGeneration}
	if op.CloudSessionID != "" {
		args = append(args, op.CloudSessionID)
	}
	err := tx.QueryRow(ctx, eligibility, args...).Scan(&eligible)
	if err != nil {
		return err
	}
	if !eligible {
		return ErrPairingFenced
	}
	return nil
}

// CloudDeviceGrantSnapshot summarizes one scoped Cloud device grant or
// revocation fence for heartbeat state reporting.
type CloudDeviceGrantSnapshot struct {
	WorkspaceID        string
	HostID             string
	DeviceID           string
	EnrollmentRevision string
	State              string
	Confirmed          bool
}

// ListCloudDeviceGrantSnapshots returns every scoped Cloud device grant or
// explicit revocation fence currently stored on this node.
func (s *Store) ListCloudDeviceGrantSnapshots(ctx context.Context) ([]CloudDeviceGrantSnapshot, error) {
	if s == nil || s.db == nil {
		return nil, errors.New("store: no database pool")
	}
	return listCloudDeviceGrantSnapshots(ctx, s.db)
}

func listCloudDeviceGrantSnapshots(ctx context.Context, q rowQuerier) ([]CloudDeviceGrantSnapshot, error) {
	rows, err := q.Query(ctx, `
		WITH pairs AS (
			SELECT e.workspace_id, e.host_id, e.enrollment_revision, e.generation, e.state AS enrollment_state, e.disabled_at, g.device_id
			FROM external_enrollments e
			JOIN grants g ON g.host_id = e.host_id
			  AND (g.enrollment_generation = e.generation OR g.enrollment_generation = 0)
			UNION
			SELECT e.workspace_id, e.host_id, e.enrollment_revision, e.generation, e.state AS enrollment_state, e.disabled_at, r.device_id
			FROM external_enrollments e
			JOIN external_device_revocations r ON r.host_id = e.host_id AND (r.generation = e.generation OR r.generation = 0)
		)
		SELECT p.workspace_id, p.host_id, p.device_id, p.enrollment_revision,
			CASE
				WHEN EXISTS (SELECT 1 FROM external_device_revocations r
					WHERE r.host_id=p.host_id AND r.device_id=p.device_id
					  AND (r.generation=p.generation OR r.generation=0)
					  AND (r.generation=0 OR r.enforced_at IS NOT NULL)) THEN 'revoked'
				WHEN EXISTS (SELECT 1 FROM external_device_revocations r
					WHERE r.host_id=p.host_id AND r.device_id=p.device_id
					  AND (r.generation=p.generation OR r.generation=0)) THEN 'pending'
				WHEN g.revoked_at IS NOT NULL THEN 'revoked'
				WHEN g.device_id IS NULL THEN 'revoked'
				WHEN EXISTS (SELECT 1 FROM pairing_outcomes o
					WHERE o.host_id=p.host_id AND o.device_id=g.device_id
					AND o.grant_generation=g.grant_generation AND o.host_confirmed
					AND o.host_confirmation_verified AND o.commit_binding_verified AND octet_length(o.token_hash)=33)
					THEN 'ready'
				ELSE 'pending'
			END AS grant_state,
			CASE
				WHEN p.enrollment_state='enrollment_ready' AND p.disabled_at IS NULL
					AND g.device_id IS NOT NULL AND g.revoked_at IS NULL
					AND NOT EXISTS (SELECT 1 FROM external_device_revocations r
						WHERE r.host_id=p.host_id AND r.device_id=p.device_id
						  AND (r.generation=p.generation OR r.generation=0))
					AND EXISTS (SELECT 1 FROM pairing_outcomes o
						WHERE o.host_id=p.host_id AND o.device_id=g.device_id
						AND o.grant_generation=g.grant_generation AND o.host_confirmed
						AND o.host_confirmation_verified AND o.commit_binding_verified AND octet_length(o.token_hash)=33)
					THEN 1
				ELSE 0
			END AS confirmed
		FROM pairs p
		LEFT JOIN grants g ON g.host_id=p.host_id AND g.device_id=p.device_id
		ORDER BY p.workspace_id, p.host_id, p.device_id`)
	if err != nil {
		return nil, fmt.Errorf("list cloud device grant snapshots: %w", err)
	}
	defer rows.Close()
	out := make([]CloudDeviceGrantSnapshot, 0)
	for rows.Next() {
		var item CloudDeviceGrantSnapshot
		var confirmed int
		if err := rows.Scan(&item.WorkspaceID, &item.HostID, &item.DeviceID, &item.EnrollmentRevision, &item.State, &confirmed); err != nil {
			return nil, fmt.Errorf("scan cloud device grant snapshot: %w", err)
		}
		item.Confirmed = confirmed != 0
		out = append(out, item)
	}
	return out, rows.Err()
}

// CloudDeviceGrantStatus observes one scoped grant or an explicit revocation
// fence. Pending distinguishes committed grants from confirmed Host activation
// and durable revocation intents from acknowledged Access enforcement.
func (s *Store) CloudDeviceGrantStatus(ctx context.Context, workspaceID, hostID, deviceID string) (string, error) {
	var status *string
	err := s.db.QueryRow(ctx, `
		SELECT CASE
			WHEN EXISTS (SELECT 1 FROM external_device_revocations r
				WHERE r.host_id=e.host_id AND r.device_id=?3
				  AND (r.generation=0 OR r.generation=e.generation)
				  AND (r.generation=0 OR r.enforced_at IS NOT NULL)) THEN 'revoked'
			WHEN EXISTS (SELECT 1 FROM external_device_revocations r
				WHERE r.host_id=e.host_id AND r.device_id=?3
				  AND (r.generation=0 OR r.generation=e.generation)) THEN 'pending'
			WHEN g.revoked_at IS NOT NULL THEN 'revoked'
			WHEN g.device_id IS NULL THEN NULL
			WHEN EXISTS (SELECT 1 FROM pairing_outcomes p
				WHERE p.host_id=e.host_id AND p.device_id=g.device_id
				AND p.grant_generation=g.grant_generation AND p.host_confirmed
				AND p.host_confirmation_verified AND p.commit_binding_verified AND octet_length(p.token_hash)=33)
				THEN 'ready'
			ELSE 'pending'
		END
		FROM external_enrollments e
		LEFT JOIN grants g ON g.host_id=e.host_id AND g.device_id=?3
		  AND (g.enrollment_generation=e.generation OR g.enrollment_generation=0)
		WHERE e.workspace_id=?1 AND e.host_id=?2`, workspaceID, hostID, deviceID).Scan(&status)
	if err != nil {
		return "", wrapRequestScan(err)
	}
	if status == nil {
		return "", ErrCloudGrantMissing
	}
	return *status, nil
}

// HostClientIDs returns confirmed, current grants for the exact enrollment.
func (s *Store) HostClientIDs(ctx context.Context, workspaceID, hostID, revision string) ([]string, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT g.device_id
		FROM external_enrollments e
		LEFT JOIN grant_authority g ON g.host_id=e.host_id AND g.active
		  AND e.state='enrollment_ready' AND e.disabled_at IS NULL
		  AND EXISTS (SELECT 1 FROM pairing_outcomes p
			WHERE p.host_id=g.host_id AND p.device_id=g.device_id AND p.grant_generation=g.grant_generation
			  AND p.host_confirmed AND p.host_confirmation_verified AND p.commit_binding_verified
			  AND octet_length(p.token_hash)=33)
		WHERE e.workspace_id=?1 AND e.host_id=?2 AND e.enrollment_revision=?3
		ORDER BY g.device_id`, workspaceID, hostID, revision)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var ids []string
	found := false
	for rows.Next() {
		found = true
		var id *string
		if err := rows.Scan(&id); err != nil {
			return nil, err
		}
		if id != nil {
			ids = append(ids, *id)
		}
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if !found {
		return nil, ErrNotFound
	}
	return ids, nil
}

// CloudDeviceRevocation is the durable, frozen state of one console device
// grant revocation. A retry re-issues exactly these generations and never
// revokes a newer enrollment generation.
type CloudDeviceRevocation struct {
	HostID                     string
	DeviceID                   string
	EnrollmentGeneration       int64
	GrantGeneration            uint64
	RevocationGeneration       uint64
	DeviceRevocationGeneration uint64
	Exists                     bool
	Enforced                   bool
	AppliedConnection          *ConnectionRef
}

// Scope freezes this receipt into the one internal revocation scope. The
// revocation generation advances by one because the durable revoke commits
// before the WebSocket fence is installed.
func (r CloudDeviceRevocation) Scope() RevocationScope {
	enrollmentGeneration := uint64(0)
	if r.EnrollmentGeneration > 0 {
		enrollmentGeneration = uint64(r.EnrollmentGeneration)
	}
	grant := ScopeGrant{
		HostID:                     r.HostID,
		DeviceID:                   r.DeviceID,
		EnrollmentGeneration:       enrollmentGeneration,
		GrantGeneration:            r.GrantGeneration,
		RevocationGeneration:       r.RevocationGeneration + 1,
		DeviceRevocationGeneration: r.DeviceRevocationGeneration,
	}
	return RevocationScope{
		HostID:               r.HostID,
		DeviceID:             r.DeviceID,
		EnrollmentGeneration: enrollmentGeneration,
		Grants:               []ScopeGrant{grant},
	}
}

// BeginCloudDeviceRevocation records a workspace-scoped fence before any live
// enforcement and returns the frozen generations. It shares the Host lock with
// Cloud pairing commit and disable. A retry with the same enrollment generation
// returns the stored scope instead of re-freezing a newer grant.
func (s *Store) BeginCloudDeviceRevocation(ctx context.Context, workspaceID, hostID, deviceID string, now time.Time) (CloudDeviceRevocation, error) {
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return CloudDeviceRevocation{}, err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if err := lockCloudHost(ctx, tx, hostID); err != nil {
		return CloudDeviceRevocation{}, err
	}
	var enrollmentGeneration int64
	err = tx.QueryRow(ctx, `
		SELECT generation FROM external_enrollments
		WHERE workspace_id=?1 AND host_id=?2`, workspaceID, hostID).Scan(&enrollmentGeneration)
	if errors.Is(err, pgx.ErrNoRows) {
		return CloudDeviceRevocation{}, ErrNotFound
	}
	if err != nil {
		return CloudDeviceRevocation{}, err
	}
	if _, err = tx.Exec(ctx, `INSERT INTO external_device_revocations
			(host_id,device_id,generation,revoked_at,
			 grant_generation,revocation_generation,device_revocation_generation)
		SELECT ?1,?2,?3,?4,
		       COALESCE(g.grant_generation,0),
		       COALESCE(g.revocation_generation,0),
		       COALESCE(d.revocation_generation,0)
		FROM external_enrollments e
		LEFT JOIN grants g ON g.host_id=?1 AND g.device_id=?2
		LEFT JOIN devices d ON d.device_id=?2
		WHERE e.host_id=?1
		ON CONFLICT(host_id,device_id,generation) DO NOTHING`,
		hostID, deviceID, enrollmentGeneration, now); err != nil {
		return CloudDeviceRevocation{}, fmt.Errorf("record Device revocation: %w", err)
	}
	revocation, err := loadCloudDeviceRevocation(ctx, tx, hostID, deviceID, enrollmentGeneration)
	if err != nil {
		return CloudDeviceRevocation{}, err
	}
	if err := tx.Commit(ctx); err != nil {
		return CloudDeviceRevocation{}, err
	}
	return revocation, nil
}

// CompleteCloudDeviceRevocation records successful regional enforcement for the
// current enrollment generation. Deprecated: callers that know the frozen
// generation use CompleteCloudDeviceRevocationAt.
func (s *Store) CompleteCloudDeviceRevocation(ctx context.Context, hostID, deviceID string, now time.Time) error {
	_, err := s.db.Exec(ctx, `UPDATE external_device_revocations SET enforced_at=COALESCE(enforced_at,?3)
		WHERE host_id=?1 AND device_id=?2`, hostID, deviceID, now)
	return err
}

// CompleteCloudDeviceRevocationAt records enforcement evidence for exactly one
// frozen generation. The epoch/id pair is written once and never overwritten.
func (s *Store) CompleteCloudDeviceRevocationAt(ctx context.Context, hostID, deviceID string, enrollmentGeneration int64, applied *ConnectionRef, now time.Time) error {
	var epoch any
	var id any
	if applied != nil && applied.Valid() {
		epoch = applied.Epoch
		id = int64(applied.ID)
	}
	tag, err := s.db.Exec(ctx, `UPDATE external_device_revocations
		SET enforced_at=COALESCE(enforced_at,?4),
		    enforced_connection_epoch=COALESCE(enforced_connection_epoch,?5),
		    enforced_connection_id=COALESCE(enforced_connection_id,?6)
		WHERE host_id=?1 AND device_id=?2 AND generation=?3`,
		hostID, deviceID, enrollmentGeneration, now, epoch, id)
	if err != nil {
		return err
	}
	if tag.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

// ClearCloudDeviceRevocation removes the Host-scoped Device tombstone for one
// rotation-listed Host and Device and, when minKeyGeneration > 0, records a
// monotonic key-generation fence so stale pre-rotation pairing authorizations
// and in-flight FINISH commits for older keys are rejected.
//
// A missing generation (minKeyGeneration <= 0) is rejected fail-closed: a
// device_cleared entry without the rotated key generation cannot record the
// monotonic key-generation fence, so clearing the tombstone would admit stale
// pre-rotation pairing authorizations. Current Central always writes the
// rotated generation (>= 2), so this shape can only come from a malformed entry
// or a legacy Central build. The tradeoff is deliberate: the revocation cursor
// stalls on that entry (failing the page) rather than silently clearing a
// security fence without a replacement, and
// TestDeviceKeyFenceMissingGenerationDocumentsTheGenerationlessEntryPolicy
// pins the rejection and retained tombstone.
func (s *Store) ClearCloudDeviceRevocation(ctx context.Context, workspaceID, hostID, deviceID string, minKeyGeneration int64) error {
	if workspaceID == "" || hostID == "" || deviceID == "" {
		return errors.New("store: clear cloud device revocation requires workspace, host and device ids")
	}
	if minKeyGeneration <= 0 {
		return errors.New("store: clear cloud device revocation requires a positive min key generation")
	}
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return fmt.Errorf("begin clear cloud device revocation: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if err := lockCloudHost(ctx, tx, hostID); err != nil {
		return fmt.Errorf("lock cloud host for clear: %w", err)
	}
	var enrolledWorkspace string
	err = tx.QueryRow(ctx, `SELECT workspace_id FROM external_enrollments WHERE host_id=?1`, hostID).Scan(&enrolledWorkspace)
	switch {
	case err == nil && enrolledWorkspace != workspaceID:
		// The Host belongs to another workspace on this node; clearing its
		// Device fence here would erase another workspace's protection.
		if err := tx.Commit(ctx); err != nil {
			return fmt.Errorf("commit cloud device clear no-op: %w", err)
		}
		return nil
	case err != nil && !errors.Is(err, pgx.ErrNoRows):
		return fmt.Errorf("read enrollment workspace for clear: %w", err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM external_device_revocations WHERE host_id=?1 AND device_id=?2`, hostID, deviceID); err != nil {
		return fmt.Errorf("clear cloud device revocation: %w", err)
	}
	if minKeyGeneration > 0 {
		if _, err := tx.Exec(ctx, `
			INSERT INTO external_device_key_fences (workspace_id, host_id, device_id, min_key_generation, updated_at)
			VALUES (?1, ?2, ?3, ?4, ?5)
			ON CONFLICT(workspace_id, host_id, device_id) DO UPDATE SET
				min_key_generation = MAX(external_device_key_fences.min_key_generation, excluded.min_key_generation),
				updated_at = excluded.updated_at`,
			workspaceID, hostID, deviceID, minKeyGeneration, time.Now().UTC()); err != nil {
			return fmt.Errorf("record device key generation fence: %w", err)
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit cloud device clear: %w", err)
	}
	return nil
}

func loadCloudDeviceRevocation(ctx context.Context, q querier, hostID, deviceID string, enrollmentGeneration int64) (CloudDeviceRevocation, error) {
	var revocation CloudDeviceRevocation
	var enforcedAt *time.Time
	var epoch *string
	var connectionID *int64
	var grantExists bool
	err := q.QueryRow(ctx, `
		SELECT r.host_id, r.device_id, r.generation, r.grant_generation,
		       r.revocation_generation, r.device_revocation_generation, r.enforced_at,
		       r.enforced_connection_epoch, r.enforced_connection_id,
		       EXISTS(SELECT 1 FROM grants g WHERE g.host_id=r.host_id AND g.device_id=r.device_id)
		FROM external_device_revocations r
		WHERE r.host_id=?1 AND r.device_id=?2 AND r.generation=?3`,
		hostID, deviceID, enrollmentGeneration).Scan(
		&revocation.HostID, &revocation.DeviceID, &revocation.EnrollmentGeneration,
		&revocation.GrantGeneration, &revocation.RevocationGeneration,
		&revocation.DeviceRevocationGeneration, &enforcedAt, &epoch, &connectionID, &grantExists)
	if errors.Is(err, pgx.ErrNoRows) {
		return CloudDeviceRevocation{}, ErrNotFound
	}
	if err != nil {
		return CloudDeviceRevocation{}, err
	}
	revocation.Exists = grantExists
	revocation.Enforced = enforcedAt != nil
	if epoch != nil && connectionID != nil {
		revocation.AppliedConnection = &ConnectionRef{Epoch: *epoch, ID: uint64(*connectionID)}
	}
	return revocation, nil
}
