package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

// RemovalTarget is the immutable binding a removal is allowed to disable.
type RemovalTarget struct {
	WorkspaceID           string
	EnrollmentOperationID string
	EnrollmentRevision    string
}

// matched reports whether a stored engagement is exactly this target.
func (t RemovalTarget) matched(other RemovalTarget) bool {
	return t.WorkspaceID == other.WorkspaceID &&
		t.EnrollmentOperationID == other.EnrollmentOperationID &&
		t.EnrollmentRevision == other.EnrollmentRevision
}

// DisabledEnrollment is the durable outcome of one Host removal. Revocations
// maps each device whose grant this removal revoked to its grant generation, so
// a retry can re-issue exactly the stored RevokeHost denials.
type DisabledEnrollment struct {
	HostID             string
	RemovalOperationID string
	Target             RemovalTarget
	// Generation is the frozen enrollment generation of the removal.
	Generation  uint64
	DisabledAt  time.Time
	EnforcedAt  *time.Time
	Revocations map[string]uint64
}

// removalRow is the stored removal record.
type removalRow struct {
	RemovalOperationID    string
	HostID                string
	WorkspaceID           string
	EnrollmentOperationID string
	EnrollmentRevision    string
	Generation            int64
	DisabledAt            time.Time
	EnforcedAt            *time.Time
	Revocations           map[string]uint64
}

// DisableEnrollment durably disables one enrollment and revokes every live
// grant for that Host in one transaction. It is the legacy bodyless entry:
// a repeated call returns the original disabled_at and an empty revocation set.
func (s *Store) DisableEnrollment(ctx context.Context, hostID string, at time.Time) (DisabledEnrollment, error) {
	return s.DisableEnrollmentWithTarget(ctx, hostID, "", nil, at)
}

// DisableEnrollmentWithTarget is the durable Host removal. It validates the
// expected binding under the Host lock before any mutation, freezes the target
// and the exact revoked grant generations in a removal row, and is idempotent
// per removal operation id. A retry after the database commit or a lost relay
// acknowledgement returns the stored target and revocations without revoking a
// second time.
func (s *Store) DisableEnrollmentWithTarget(
	ctx context.Context,
	hostID string,
	removalOperationID string,
	expected *RemovalTarget,
	at time.Time,
) (DisabledEnrollment, error) {
	if at.IsZero() {
		at = time.Now().UTC()
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return DisabledEnrollment{}, fmt.Errorf("begin disable enrollment: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	if err := lockHostScope(ctx, tx, hostID); err != nil {
		return DisabledEnrollment{}, err
	}
	var enrollmentOperationID, workspaceID, enrollmentRevision string
	var disabledAt *time.Time
	err = tx.QueryRow(ctx, `
		SELECT operation_id, workspace_id, enrollment_revision, disabled_at
		FROM external_enrollments WHERE host_id = ?1 /* FOR UPDATE */`, hostID).Scan(
		&enrollmentOperationID, &workspaceID, &enrollmentRevision, &disabledAt)
	if errors.Is(err, pgx.ErrNoRows) {
		return DisabledEnrollment{}, ErrNotFound
	}
	if err != nil {
		return DisabledEnrollment{}, fmt.Errorf("load enrollment for disable: %w", err)
	}
	effective := RemovalTarget{
		WorkspaceID:           workspaceID,
		EnrollmentOperationID: enrollmentOperationID,
		EnrollmentRevision:    enrollmentRevision,
	}
	if expected != nil && !expected.matched(effective) {
		return DisabledEnrollment{}, ErrTargetMismatch
	}

	// A retry with the same removal operation id returns the frozen row and
	// lets the caller re-issue exactly the stored denials.
	if removalOperationID != "" {
		stored, loadErr := loadRemoval(ctx, tx, removalOperationID)
		if loadErr != nil && !errors.Is(loadErr, ErrNotFound) {
			return DisabledEnrollment{}, loadErr
		}
		if loadErr == nil {
			if stored.HostID != hostID || (expected != nil && !expected.matched(RemovalTarget{
				WorkspaceID: stored.WorkspaceID, EnrollmentOperationID: stored.EnrollmentOperationID,
				EnrollmentRevision: stored.EnrollmentRevision,
			})) {
				return DisabledEnrollment{}, ErrTargetMismatch
			}
			if err := tx.Commit(ctx); err != nil {
				return DisabledEnrollment{}, fmt.Errorf("commit removal replay: %w", err)
			}
			return disabledFromRemoval(stored), nil
		}
	}

	revocations := map[string]uint64{}
	if disabledAt == nil {
		if err := tx.QueryRow(ctx, `
			UPDATE external_enrollments
			SET disabled_at = ?2, state = 'enrollment_disabled'
			WHERE host_id = ?1
			RETURNING disabled_at`, hostID, at).Scan(&disabledAt); err != nil {
			return DisabledEnrollment{}, fmt.Errorf("disable enrollment: %w", err)
		}
		rows, err := tx.Query(ctx, `
			UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2), updated_at = ?2,
			       revocation_generation = revocation_generation + 1
			WHERE host_id = ?1 AND revoked_at IS NULL
			RETURNING device_id, grant_generation`, hostID, at)
		if err != nil {
			return DisabledEnrollment{}, fmt.Errorf("revoke disabled host grants: %w", err)
		}
		deviceIDs := make([]string, 0)
		for rows.Next() {
			var deviceID string
			var generation uint64
			if err := rows.Scan(&deviceID, &generation); err != nil {
				rows.Close()
				return DisabledEnrollment{}, fmt.Errorf("scan disabled host grant: %w", err)
			}
			revocations[deviceID] = generation
			deviceIDs = append(deviceIDs, deviceID)
		}
		rows.Close()
		if err := rows.Err(); err != nil {
			return DisabledEnrollment{}, fmt.Errorf("revoke disabled host grants: %w", err)
		}
		if len(deviceIDs) > 0 {
			// A device with no live grant must not keep a usable transport
			// credential, matching the ordinary revoke path.
			if _, err := tx.Exec(ctx, `
				DELETE FROM device_credentials
				WHERE device_id IN (SELECT value FROM json_each(?1))
				  AND NOT EXISTS (
					SELECT 1 FROM grants g
					WHERE g.device_id = device_credentials.device_id AND g.revoked_at IS NULL)`, jsonList(deviceIDs)); err != nil {
				return DisabledEnrollment{}, fmt.Errorf("delete disabled host credentials: %w", err)
			}
		}
		if _, err := tx.Exec(ctx, `
			UPDATE external_operations SET outcome = 'enrollment_disabled', updated_at = ?2
			WHERE operation_id = ?1`, enrollmentOperationID, at); err != nil {
			return DisabledEnrollment{}, fmt.Errorf("record enrollment disable: %w", err)
		}
	}

	newID := removalOperationID
	if newID == "" {
		newID = NewOperationID()
	}
	revocationsJSON, err := json.Marshal(revocations)
	if err != nil {
		return DisabledEnrollment{}, fmt.Errorf("record removal revocations: %w", err)
	}
	var frozenID string
	err = tx.QueryRow(ctx, `
		INSERT INTO external_removals
			(removal_operation_id, host_id, workspace_id, enrollment_operation_id,
			 enrollment_revision, generation, disabled_at, revocations)
		SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
		WHERE NOT EXISTS (
			SELECT 1 FROM external_foreign_host_removals
			WHERE removal_operation_id = ?1
			  AND (host_id <> ?2 OR workspace_id <> ?3
			       OR enrollment_operation_id <> ?4 OR enrollment_revision <> ?5))
		ON CONFLICT (removal_operation_id) DO NOTHING
		RETURNING removal_operation_id`,
		newID, hostID, effective.WorkspaceID, effective.EnrollmentOperationID,
		effective.EnrollmentRevision, revisionGeneration(effective.EnrollmentRevision),
		*disabledAt, revocationsJSON).Scan(&frozenID)
	if errors.Is(err, pgx.ErrNoRows) {
		stored, loadErr := loadRemoval(ctx, tx, newID)
		if errors.Is(loadErr, ErrNotFound) {
			// No local row and no insert: an existing foreign tombstone bound
			// this operation id to a different target. One operation id must
			// name one immutable target, so this is a real divergence.
			return DisabledEnrollment{}, ErrTargetMismatch
		}
		if loadErr != nil {
			return DisabledEnrollment{}, loadErr
		}
		if stored.HostID != hostID || (expected != nil && !expected.matched(RemovalTarget{
			WorkspaceID: stored.WorkspaceID, EnrollmentOperationID: stored.EnrollmentOperationID,
			EnrollmentRevision: stored.EnrollmentRevision,
		})) {
			return DisabledEnrollment{}, ErrTargetMismatch
		}
		if err := tx.Commit(ctx); err != nil {
			return DisabledEnrollment{}, fmt.Errorf("commit removal replay: %w", err)
		}
		return disabledFromRemoval(stored), nil
	}
	if err != nil {
		return DisabledEnrollment{}, fmt.Errorf("record removal: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return DisabledEnrollment{}, fmt.Errorf("commit disable enrollment: %w", err)
	}
	return DisabledEnrollment{
		HostID:             hostID,
		RemovalOperationID: newID,
		Target:             effective,
		Generation:         uint64(revisionGeneration(effective.EnrollmentRevision)),
		DisabledAt:         *disabledAt,
		Revocations:        revocations,
	}, nil
}

// MarkRemovalEnforcedAt records a matching WebSocket acknowledgement and the
// exact connection instance it applied to. It only sets the columns once and
// never changes the frozen target or revoked generations.
func (s *Store) MarkRemovalEnforcedAt(ctx context.Context, removalOperationID string, applied *ConnectionRef, at time.Time) error {
	if removalOperationID == "" {
		return errors.New("store: removal operation id is required")
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	var epoch any
	var id any
	if applied != nil && applied.Valid() {
		epoch = applied.Epoch
		id = int64(applied.ID)
	}
	tag, err := s.db.Exec(ctx, `
		UPDATE external_removals
		SET enforced_at = COALESCE(enforced_at, ?2),
		    enforced_connection_epoch = COALESCE(enforced_connection_epoch, ?3),
		    enforced_connection_id = COALESCE(enforced_connection_id, ?4)
		WHERE removal_operation_id = ?1`, removalOperationID, at, epoch, id)
	if err != nil {
		return fmt.Errorf("mark removal enforced: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

// MarkRemovalEnforced records a matching WebSocket acknowledgement. It only sets
// enforced_at once and never changes the frozen target or revoked generations.
func (s *Store) MarkRemovalEnforced(ctx context.Context, removalOperationID string, at time.Time) error {
	if removalOperationID == "" {
		return errors.New("store: removal operation id is required")
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	tag, err := s.db.Exec(ctx, `
		UPDATE external_removals SET enforced_at = COALESCE(enforced_at, ?2)
		WHERE removal_operation_id = ?1`, removalOperationID, at)
	if err != nil {
		return fmt.Errorf("mark removal enforced: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

func loadRemoval(ctx context.Context, q querier, removalOperationID string) (removalRow, error) {
	var removal removalRow
	var revocations []byte
	err := q.QueryRow(ctx, `
		SELECT removal_operation_id, host_id, workspace_id, enrollment_operation_id,
		       enrollment_revision, disabled_at, enforced_at, revocations
		FROM external_removals WHERE removal_operation_id = ?1`, removalOperationID).Scan(
		&removal.RemovalOperationID, &removal.HostID, &removal.WorkspaceID,
		&removal.EnrollmentOperationID, &removal.EnrollmentRevision,
		&removal.DisabledAt, &removal.EnforcedAt, &revocations)
	if errors.Is(err, pgx.ErrNoRows) {
		return removalRow{}, ErrNotFound
	}
	if err != nil {
		return removalRow{}, fmt.Errorf("load removal: %w", err)
	}
	removal.Generation = revisionGeneration(removal.EnrollmentRevision)
	removal.Revocations = map[string]uint64{}
	if len(revocations) > 0 {
		if err := json.Unmarshal(revocations, &removal.Revocations); err != nil {
			return removalRow{}, fmt.Errorf("decode removal revocations: %w", err)
		}
	}
	return removal, nil
}

func loadLatestRemoval(ctx context.Context, q querier, hostID string) (*removalRow, error) {
	var removal removalRow
	var revocations []byte
	err := q.QueryRow(ctx, `
		SELECT removal_operation_id, host_id, workspace_id, enrollment_operation_id,
		       enrollment_revision, disabled_at, enforced_at, revocations
		FROM external_removals WHERE host_id = ?1
		ORDER BY disabled_at DESC, created_at DESC LIMIT 1`, hostID).Scan(
		&removal.RemovalOperationID, &removal.HostID, &removal.WorkspaceID,
		&removal.EnrollmentOperationID, &removal.EnrollmentRevision,
		&removal.DisabledAt, &removal.EnforcedAt, &revocations)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, fmt.Errorf("load latest removal: %w", err)
	}
	removal.Generation = revisionGeneration(removal.EnrollmentRevision)
	removal.Revocations = map[string]uint64{}
	if len(revocations) > 0 {
		if err := json.Unmarshal(revocations, &removal.Revocations); err != nil {
			return nil, fmt.Errorf("decode removal revocations: %w", err)
		}
	}
	return &removal, nil
}

func applyRemoval(enrollment *ExternalEnrollment, removal *removalRow) {
	switch {
	case removal != nil && removal.EnforcedAt != nil:
		enrollment.RemovalState = "enforced"
	case removal != nil:
		enrollment.RemovalState = "pending"
	case enrollment.DisabledAt != nil || enrollment.State == "enrollment_disabled":
		enrollment.RemovalState = "disabled"
	default:
		enrollment.RemovalState = "none"
	}
	if removal != nil {
		enrollment.RemovalOperationID = removal.RemovalOperationID
		enrollment.RemovalEnforcedAt = removal.EnforcedAt
		enrollment.RevocationCount = len(removal.Revocations)
	}
}

func disabledFromRemoval(removal removalRow) DisabledEnrollment {
	revocations := removal.Revocations
	if revocations == nil {
		revocations = map[string]uint64{}
	}
	generation := uint64(0)
	if removal.Generation > 0 {
		generation = uint64(removal.Generation)
	}
	return DisabledEnrollment{
		HostID:             removal.HostID,
		RemovalOperationID: removal.RemovalOperationID,
		Target: RemovalTarget{
			WorkspaceID:           removal.WorkspaceID,
			EnrollmentOperationID: removal.EnrollmentOperationID,
			EnrollmentRevision:    removal.EnrollmentRevision,
		},
		Generation:  generation,
		DisabledAt:  removal.DisabledAt,
		EnforcedAt:  removal.EnforcedAt,
		Revocations: revocations,
	}
}
