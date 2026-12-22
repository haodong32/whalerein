package store

import (
	"context"
	"fmt"
	"strconv"
	"time"

	"github.com/jackc/pgx/v5"
)

// ForeignHostRemoval is a host_removed entry observed while the Host was not
// enrolled on this Access node. Once a target migration later lands here, the
// tombstone still fences a delayed recovery authorization for the removed
// enrollment.
type ForeignHostRemoval struct {
	RemovalOperationID    string
	HostID                string
	WorkspaceID           string
	EnrollmentOperationID string
	EnrollmentRevision    string
	RemovedAt             time.Time
}

// RecordForeignHostRemoval persists an idempotent host_removed tombstone for a
// Host that was served by another Access node. The removal operation id keys
// the row; replaying the same entry is a verified no-op, while a divergent
// replay for the same operation id fails closed.
func (s *Store) RecordForeignHostRemoval(
	ctx context.Context,
	hostID string,
	removalOperationID string,
	target *RemovalTarget,
	at time.Time,
) error {
	if hostID == "" || removalOperationID == "" {
		return nil
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	workspaceID, enrollmentOperationID, enrollmentRevision := "", "", ""
	if target != nil {
		workspaceID = target.WorkspaceID
		enrollmentOperationID = target.EnrollmentOperationID
		enrollmentRevision = target.EnrollmentRevision
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin record foreign host removal: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if err := lockHostScope(ctx, tx, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `
		INSERT INTO external_foreign_host_removals
			(removal_operation_id, host_id, workspace_id, enrollment_operation_id,
			 enrollment_revision, removed_at)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6)
		ON CONFLICT (removal_operation_id) DO NOTHING`,
		removalOperationID, hostID, workspaceID, enrollmentOperationID,
		enrollmentRevision, at.UTC()); err != nil {
		return fmt.Errorf("record foreign host removal: %w", err)
	}
	var storedHost, storedWorkspace, storedOperation, storedRevision string
	if err := tx.QueryRow(ctx, `
		SELECT host_id, workspace_id, enrollment_operation_id, enrollment_revision
		FROM external_foreign_host_removals WHERE removal_operation_id = ?1`,
		removalOperationID).Scan(&storedHost, &storedWorkspace, &storedOperation, &storedRevision); err != nil {
		return fmt.Errorf("load foreign host removal: %w", err)
	}
	if storedHost != hostID || storedWorkspace != workspaceID ||
		storedOperation != enrollmentOperationID || storedRevision != enrollmentRevision {
		return ErrTargetMismatch
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit foreign host removal: %w", err)
	}
	return nil
}

// rowsQuerier is the multi-row read surface shared by the pool and a
// transaction.
type rowsQuerier interface {
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
}

// TargetBootstrapRemovalCover reports whether a persisted host removal fences a
// target bootstrap for the given original enrollment operation and revision.
// Both foreign tombstones and local removal rows are considered: a Host removed
// here and later evicted must not be recreated from a delayed authorization.
func (s *Store) TargetBootstrapRemovalCover(
	ctx context.Context,
	hostID string,
	enrollmentOperationID string,
	enrollmentRevision string,
) (bool, error) {
	if hostID == "" {
		return false, nil
	}
	return targetBootstrapRemovalCovered(ctx, s.db, hostID, enrollmentOperationID, enrollmentRevision)
}

func targetBootstrapRemovalCovered(
	ctx context.Context,
	q rowsQuerier,
	hostID string,
	enrollmentOperationID string,
	enrollmentRevision string,
) (bool, error) {
	rows, err := q.Query(ctx, `
		SELECT enrollment_operation_id, enrollment_revision
		FROM external_foreign_host_removals WHERE host_id = ?1
		UNION ALL
		SELECT enrollment_operation_id, enrollment_revision
		FROM external_removals WHERE host_id = ?1`, hostID)
	if err != nil {
		return false, fmt.Errorf("query host removals: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var removedOperation, removedRevision string
		if err := rows.Scan(&removedOperation, &removedRevision); err != nil {
			return false, fmt.Errorf("scan host removal: %w", err)
		}
		if removalCoversTargetBootstrap(removedOperation, removedRevision,
			enrollmentOperationID, enrollmentRevision) {
			return true, nil
		}
	}
	if err := rows.Err(); err != nil {
		return false, fmt.Errorf("read host removals: %w", err)
	}
	return false, nil
}

// removalCoversTargetBootstrap fails closed unless the authorization proves a
// newer generation than the removal: its original enrollment operation must
// differ and its numeric revision must be strictly higher. Equal, lower,
// matching-operation, legacy bodyless and unparseable revisions are covered.
func removalCoversTargetBootstrap(
	removedOperation string,
	removedRevision string,
	enrollmentOperationID string,
	enrollmentRevision string,
) bool {
	if removedOperation != "" && enrollmentOperationID != "" &&
		removedOperation == enrollmentOperationID {
		return true
	}
	removed, removedErr := strconv.ParseUint(removedRevision, 10, 64)
	candidate, candidateErr := strconv.ParseUint(enrollmentRevision, 10, 64)
	if removedErr == nil && candidateErr == nil && candidate > removed {
		return false
	}
	return true
}
