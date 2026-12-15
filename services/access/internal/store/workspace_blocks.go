package store

// Durable quota block state. Cloud decides the block list; Access persists it
// before acknowledging the command and enforces it locally. A row exists for
// every (workspace, meter) the node has ever applied, including lifted blocks,
// so a delayed clear can be fenced by that row's revision.

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

// WorkspaceBlock is one quota decision for one workspace and meter. Until is
// zero for a lifted block. Revision is the Cloud-issued global revision that
// produced this row.
type WorkspaceBlock struct {
	WorkspaceID string
	Meter       string
	Blocked     bool
	Reason      string
	Until       time.Time
	Revision    uint64
	UpdatedAt   time.Time
}

// ApplyWorkspaceBlock persists one decision when its revision is newer than the
// stored revision for the same (workspace, meter). Cloud revisions are global
// but delivery can interleave, so a global fence would silently drop a valid
// block for a second workspace. A stale revision is ignored without an error;
// the row write is atomic, so a crash can never acknowledge a revision whose
// row is missing.
func (s *Store) ApplyWorkspaceBlock(ctx context.Context, block WorkspaceBlock) (bool, error) {
	if s == nil || s.db == nil {
		return false, ErrUnavailable
	}
	if block.WorkspaceID == "" || block.Meter == "" {
		return false, errors.New("apply workspace block: workspace and meter are required")
	}
	if block.Revision == 0 {
		return false, errors.New("apply workspace block: revision is required")
	}
	if block.Blocked && block.Until.IsZero() {
		return false, errors.New("apply workspace block: a blocked entry requires an until")
	}
	updatedAt := block.UpdatedAt
	if updatedAt.IsZero() {
		updatedAt = time.Now().UTC()
	}
	until := block.Until
	if !block.Blocked {
		// A lift carries no deadline; keeping the old value would make a
		// blocked=false row look active to a naive reader.
		until = time.Time{}
		block.Reason = ""
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return false, fmt.Errorf("apply workspace block: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	var current int64
	err = tx.QueryRow(ctx,
		`SELECT revision FROM workspace_blocks WHERE workspace_id=?1 AND meter=?2 /* FOR UPDATE */`,
		block.WorkspaceID, block.Meter).Scan(&current)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return false, fmt.Errorf("apply workspace block: read revision: %w", err)
	}
	if err == nil && block.Revision <= uint64(current) {
		if err := tx.Commit(ctx); err != nil {
			return false, fmt.Errorf("apply workspace block: %w", err)
		}
		return false, nil
	}
	untilMillis := int64(0)
	if !until.IsZero() {
		untilMillis = until.UnixMilli()
	}
	if _, err := tx.Exec(ctx, `
		INSERT INTO workspace_blocks
		    (workspace_id, meter, blocked, reason, until_ms, revision, updated_at)
		VALUES (?1,?2,?3,?4,?5,?6,?7)
		ON CONFLICT (workspace_id, meter) DO UPDATE SET
		    blocked=excluded.blocked, reason=excluded.reason, until_ms=excluded.until_ms,
		    revision=excluded.revision, updated_at=excluded.updated_at`,
		block.WorkspaceID, block.Meter, block.Blocked, block.Reason, untilMillis,
		int64(block.Revision), updatedAt); err != nil {
		return false, fmt.Errorf("apply workspace block: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return false, fmt.Errorf("apply workspace block: %w", err)
	}
	return true, nil
}

// WorkspaceBlocks loads every durable block row, including lifted and expired
// entries. The enforcement worker needs them to clear principals and to fence
// clears with the row's revision.
func (s *Store) WorkspaceBlocks(ctx context.Context) ([]WorkspaceBlock, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	rows, err := s.db.Query(ctx, `
		SELECT workspace_id, meter, blocked, reason, until_ms, revision, updated_at
		FROM workspace_blocks ORDER BY workspace_id, meter`)
	if err != nil {
		return nil, fmt.Errorf("load workspace blocks: %w", err)
	}
	defer rows.Close()
	var blocks []WorkspaceBlock
	for rows.Next() {
		block, err := scanWorkspaceBlock(rows)
		if err != nil {
			return nil, err
		}
		blocks = append(blocks, block)
	}
	return blocks, rows.Err()
}

// ActiveWorkspaceBlocks lists unexpired blocks for one meter. Expired rows are
// invisible even when the cleanup tick has not run yet.
func (s *Store) ActiveWorkspaceBlocks(ctx context.Context, meter string, now time.Time) ([]WorkspaceBlock, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	rows, err := s.db.Query(ctx, `
		SELECT workspace_id, meter, blocked, reason, until_ms, revision, updated_at
		FROM workspace_blocks
		WHERE meter=?1 AND blocked=1 AND until_ms>?2
		ORDER BY workspace_id`, meter, now)
	if err != nil {
		return nil, fmt.Errorf("load active workspace blocks: %w", err)
	}
	defer rows.Close()
	var blocks []WorkspaceBlock
	for rows.Next() {
		block, err := scanWorkspaceBlock(rows)
		if err != nil {
			return nil, err
		}
		blocks = append(blocks, block)
	}
	return blocks, rows.Err()
}

// ActiveWorkspaceBlock returns the unexpired block for one workspace and meter.
func (s *Store) ActiveWorkspaceBlock(ctx context.Context, workspaceID, meter string, now time.Time) (WorkspaceBlock, bool, error) {
	if s == nil || s.db == nil {
		return WorkspaceBlock{}, false, ErrUnavailable
	}
	if workspaceID == "" || meter == "" {
		return WorkspaceBlock{}, false, nil
	}
	block, err := scanWorkspaceBlock(s.db.QueryRow(ctx, `
		SELECT workspace_id, meter, blocked, reason, until_ms, revision, updated_at
		FROM workspace_blocks
		WHERE workspace_id=?1 AND meter=?2 AND blocked=1 AND until_ms>?3`,
		workspaceID, meter, now))
	if errors.Is(err, pgx.ErrNoRows) {
		return WorkspaceBlock{}, false, nil
	}
	if err != nil {
		return WorkspaceBlock{}, false, err
	}
	return block, true, nil
}

// DropExpiredWorkspaceBlocks deletes blocks whose absolute deadline has passed.
// Lifted rows stay: their revision is still used to fence a delayed clear.
func (s *Store) DropExpiredWorkspaceBlocks(ctx context.Context, now time.Time) (int64, error) {
	if s == nil || s.db == nil {
		return 0, ErrUnavailable
	}
	tag, err := s.db.Exec(ctx,
		`DELETE FROM workspace_blocks WHERE blocked=1 AND until_ms<=?1`, now)
	if err != nil {
		return 0, fmt.Errorf("drop expired workspace blocks: %w", err)
	}
	return tag.RowsAffected(), nil
}

// ActiveWorkspaceDeviceIDs lists the device principals with a live grant in one
// workspace, plus devices that hold an unexpired, unrevoked permit session in
// it. Migrated Hosts have no local grant row, so the session fallback is what
// lets a workspace block kick those Devices. Hosts are deliberately absent: a
// relay block never cuts a Host.
func (s *Store) ActiveWorkspaceDeviceIDs(ctx context.Context, workspaceID string) ([]string, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	if workspaceID == "" {
		return nil, nil
	}
	rows, err := s.db.Query(ctx, `
		SELECT device_id FROM (
			SELECT g.device_id
			FROM grant_authority g JOIN external_enrollments e ON e.host_id = g.host_id
			WHERE e.workspace_id=?1 AND g.active
			UNION
			SELECT s.device_id
			FROM device_sessions s
			WHERE s.workspace_id=?1 AND NOT s.revoked AND s.expires_at>(unixepoch()*1000)
				AND s.device_id IS NOT NULL AND s.device_id<>''
		)
		ORDER BY device_id`, workspaceID)
	if err != nil {
		return nil, fmt.Errorf("list workspace devices: %w", err)
	}
	defer rows.Close()
	var devices []string
	for rows.Next() {
		var deviceID string
		if err := rows.Scan(&deviceID); err != nil {
			return nil, err
		}
		devices = append(devices, deviceID)
	}
	return devices, rows.Err()
}

// ActiveWorkspaceSessionIDs lists the live managed App sessions in one
// workspace. A managed session's WebSocket username carries the session id, not
// the device id, so it needs its own principal.
func (s *Store) ActiveWorkspaceSessionIDs(ctx context.Context, workspaceID string, now time.Time) ([]string, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	if workspaceID == "" {
		return nil, nil
	}
	rows, err := s.db.Query(ctx, `
		SELECT session_id FROM device_sessions
		WHERE workspace_id=?1 AND NOT revoked AND expires_at>?2
		ORDER BY session_id`, workspaceID, now)
	if err != nil {
		return nil, fmt.Errorf("list workspace sessions: %w", err)
	}
	defer rows.Close()
	var sessions []string
	for rows.Next() {
		var sessionID string
		if err := rows.Scan(&sessionID); err != nil {
			return nil, err
		}
		sessions = append(sessions, sessionID)
	}
	return sessions, rows.Err()
}

func scanWorkspaceBlock(row interface {
	Scan(...any) error
}) (WorkspaceBlock, error) {
	var (
		block       WorkspaceBlock
		untilMillis int64
		revision    int64
	)
	if err := row.Scan(&block.WorkspaceID, &block.Meter, &block.Blocked, &block.Reason,
		&untilMillis, &revision, &block.UpdatedAt); err != nil {
		return WorkspaceBlock{}, err
	}
	if untilMillis > 0 {
		block.Until = time.UnixMilli(untilMillis).UTC()
	}
	if revision > 0 {
		block.Revision = uint64(revision)
	}
	return block, nil
}
