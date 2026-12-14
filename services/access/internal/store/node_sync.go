package store

// Durable state for the node sync channel. Cloud owns desired state; Access
// persists every received command before applying it, acks only after the
// durable apply, and keeps node-originated events and requests until the
// account service returns a receipt. The applied map and its per-kind digests
// let Cloud repair lost state with a snapshot.

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"strconv"
	"time"

	"github.com/jackc/pgx/v5"
)

// Node sync inbox command states.
const (
	NodeSyncCommandPending = "pending"
	NodeSyncCommandApplied = "applied"
	NodeSyncCommandStale   = "stale"
	NodeSyncCommandRefused = "refused"
	NodeSyncCommandFailed  = "failed"
)

// Node sync outbox states.
const (
	NodeSyncOutboxPending   = "pending"
	NodeSyncOutboxSending   = "sending"
	NodeSyncOutboxDelivered = "delivered"
	NodeSyncOutboxAcked     = "acked"
	NodeSyncOutboxExpired   = "expired"
)

// NodeSyncInboxItem is one revisioned command received from the account
// service. ItemID identifies the delivery; the revision identifies the desired
// resource state.
type NodeSyncInboxItem struct {
	ItemID     string
	Kind       string
	ResourceID string
	Revision   uint64
	Payload    []byte
	State      string
	AckPending bool
	Receipt    []byte
	Error      string
	ReceivedAt time.Time
	AppliedAt  time.Time
}

// NodeSyncOutboxItem is one node-originated event or request. Requests carry a
// deadline; events are retried with the same EventID until Cloud returns an
// event result.
type NodeSyncOutboxItem struct {
	EventID       string
	Kind          string
	Payload       []byte
	State         string
	Request       bool
	Deadline      time.Time
	CreatedAt     time.Time
	LastAttemptAt time.Time
	Attempts      int
	LastError     string
}

// NodeSyncApplied is one durable applied revision.
type NodeSyncApplied struct {
	Kind       string
	ResourceID string
	Revision   uint64
	// ExpiresAt is zero for persistent resources (workspace blocks) and the
	// resource deadline for ephemeral ones (session permits).
	ExpiresAt time.Time
}

// SaveNodeSyncCommand persists a received command before its handler runs. A
// redelivery of the same item marks the ack pending again without discarding
// the recorded state, so an already applied command is never applied twice.
func (s *Store) SaveNodeSyncCommand(ctx context.Context, item NodeSyncInboxItem) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if item.ItemID == "" || item.Kind == "" || item.ResourceID == "" {
		return errors.New("save node sync command: item, kind and resource id are required")
	}
	receivedAt := item.ReceivedAt
	if receivedAt.IsZero() {
		receivedAt = time.Now().UTC()
	}
	_, err := s.db.Exec(ctx, `
		INSERT INTO node_sync_inbox
		    (item_id, kind, resource_id, revision, payload, state, ack_pending, received_at)
		VALUES (?1,?2,?3,?4,?5,?6,1,?7)
		ON CONFLICT (item_id) DO UPDATE SET ack_pending=1`,
		item.ItemID, item.Kind, item.ResourceID, int64(item.Revision), item.Payload,
		NodeSyncCommandPending, receivedAt)
	if err != nil {
		return fmt.Errorf("save node sync command: %w", err)
	}
	return nil
}

// NodeSyncAppliedRevision returns the durable revision for one resource.
func (s *Store) NodeSyncAppliedRevision(ctx context.Context, kind, resourceID string) (uint64, bool, error) {
	if s == nil || s.db == nil {
		return 0, false, ErrUnavailable
	}
	var revision int64
	err := s.db.QueryRow(ctx,
		`SELECT revision FROM node_sync_applied WHERE kind=?1 AND resource_id=?2`,
		kind, resourceID).Scan(&revision)
	if errors.Is(err, pgx.ErrNoRows) {
		return 0, false, nil
	}
	if err != nil {
		return 0, false, fmt.Errorf("read node sync applied revision: %w", err)
	}
	return uint64(revision), true, nil
}

// FinishNodeSyncCommand records the outcome of one durable apply and leaves the
// acknowledgement pending for the next sync. Advancing the applied map happens
// in the same transaction as the inbox state change.
func (s *Store) FinishNodeSyncCommand(ctx context.Context, itemID, kind, resourceID string,
	revision uint64, state string, receipt []byte, applyError string, expiresAt time.Time) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	switch state {
	case NodeSyncCommandApplied, NodeSyncCommandStale, NodeSyncCommandRefused, NodeSyncCommandFailed:
	default:
		return fmt.Errorf("finish node sync command: invalid state %q", state)
	}
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return fmt.Errorf("finish node sync command: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	now := time.Now().UTC()
	tag, err := tx.Exec(ctx, `
		UPDATE node_sync_inbox
		SET state=?2, ack_pending=1, receipt=?3, error=?4, applied_at=?5
		WHERE item_id=?1 AND state=?6`,
		itemID, state, receipt, applyError, now, NodeSyncCommandPending)
	if err != nil {
		return fmt.Errorf("finish node sync command: %w", err)
	}
	if tag.RowsAffected() != 1 {
		var existing string
		err := tx.QueryRow(ctx, `SELECT state FROM node_sync_inbox WHERE item_id=?1`, itemID).Scan(&existing)
		if errors.Is(err, pgx.ErrNoRows) {
			return fmt.Errorf("finish node sync command: item %q is not in the inbox", itemID)
		}
		if err != nil {
			return fmt.Errorf("finish node sync command: %w", err)
		}
		// Already finished: preserve the original terminal state and receipt so
		// a redelivered command never wipes a persisted receipt before ack.
		if err := tx.Commit(ctx); err != nil {
			return fmt.Errorf("finish node sync command: %w", err)
		}
		return nil
	}
	if state == NodeSyncCommandApplied {
		if _, err := tx.Exec(ctx, `
			INSERT INTO node_sync_applied (kind, resource_id, revision, updated_at, expires_at)
			VALUES (?1,?2,?3,?4,?5)
			ON CONFLICT (kind, resource_id) DO UPDATE SET
			    revision=excluded.revision, updated_at=excluded.updated_at,
			    expires_at=excluded.expires_at
			WHERE excluded.revision > node_sync_applied.revision`,
			kind, resourceID, int64(revision), now, nodeSyncExpiryMs(expiresAt)); err != nil {
			return fmt.Errorf("finish node sync command: %w", err)
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("finish node sync command: %w", err)
	}
	return nil
}

// AdvanceNodeSyncApplied replaces the applied revision for one resource when
// the supplied revision is newer. It is used by snapshot repair, which has no
// inbox item to acknowledge.
func (s *Store) AdvanceNodeSyncApplied(ctx context.Context, kind, resourceID string, revision uint64, expiresAt time.Time) (bool, error) {
	if s == nil || s.db == nil {
		return false, ErrUnavailable
	}
	if kind == "" || resourceID == "" {
		return false, errors.New("advance node sync applied: kind and resource id are required")
	}
	tag, err := s.db.Exec(ctx, `
		INSERT INTO node_sync_applied (kind, resource_id, revision, updated_at, expires_at)
		VALUES (?1,?2,?3,?4,?5)
		ON CONFLICT (kind, resource_id) DO UPDATE SET
		    revision=excluded.revision, updated_at=excluded.updated_at,
		    expires_at=excluded.expires_at
		WHERE excluded.revision > node_sync_applied.revision`,
		kind, resourceID, int64(revision), time.Now().UTC(), nodeSyncExpiryMs(expiresAt))
	if err != nil {
		return false, fmt.Errorf("advance node sync applied: %w", err)
	}
	return tag.RowsAffected() == 1, nil
}

func nodeSyncExpiryMs(expiresAt time.Time) int64 {
	if expiresAt.IsZero() {
		return 0
	}
	if ms := expiresAt.UnixMilli(); ms > 0 {
		return ms
	}
	return 0
}

// NodeSyncPendingAcks lists durable acknowledgements not yet sent. A command
// still in the pending state was persisted but its handler has not recorded a
// terminal outcome (for example, the process stopped after the insert). It is
// deliberately not ackable: Cloud keeps the outbox row unacknowledged and
// redelivers it, and the redelivery applies the command exactly once. Acking a
// pending row would tell Cloud the desired state was applied when it was not.
func (s *Store) NodeSyncPendingAcks(ctx context.Context, limit int) ([]NodeSyncInboxItem, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	if limit <= 0 {
		limit = 100
	}
	rows, err := s.db.Query(ctx, `
		SELECT item_id, kind, resource_id, revision, payload, state, receipt, error, received_at
		FROM node_sync_inbox
		WHERE ack_pending=1 AND state <> 'pending'
		ORDER BY received_at, item_id
		LIMIT ?1`, limit)
	if err != nil {
		return nil, fmt.Errorf("list node sync acks: %w", err)
	}
	defer rows.Close()
	items := make([]NodeSyncInboxItem, 0)
	for rows.Next() {
		var item NodeSyncInboxItem
		var revision int64
		if err := rows.Scan(&item.ItemID, &item.Kind, &item.ResourceID, &revision, &item.Payload,
			&item.State, &item.Receipt, &item.Error, &item.ReceivedAt); err != nil {
			return nil, fmt.Errorf("scan node sync ack: %w", err)
		}
		item.Revision = uint64(revision)
		item.AckPending = true
		items = append(items, item)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list node sync acks: %w", err)
	}
	return items, nil
}

// MarkNodeSyncAcksSent clears the ack marker after a successful sync.
func (s *Store) MarkNodeSyncAcksSent(ctx context.Context, itemIDs []string) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if len(itemIDs) == 0 {
		return nil
	}
	if _, err := s.db.Exec(ctx,
		`UPDATE node_sync_inbox SET ack_pending=0 WHERE item_id IN (SELECT value FROM json_each(?1))`, jsonList(itemIDs)); err != nil {
		return fmt.Errorf("mark node sync acks sent: %w", err)
	}
	return nil
}

// NodeSyncAppliedEntries returns the complete durable applied map in kind and
// resource order.
func (s *Store) NodeSyncAppliedEntries(ctx context.Context) ([]NodeSyncApplied, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	rows, err := s.db.Query(ctx,
		`SELECT kind, resource_id, revision, expires_at FROM node_sync_applied ORDER BY kind, resource_id`)
	if err != nil {
		return nil, fmt.Errorf("list node sync applied: %w", err)
	}
	defer rows.Close()
	entries := make([]NodeSyncApplied, 0)
	for rows.Next() {
		var entry NodeSyncApplied
		var revision, expiresAt int64
		if err := rows.Scan(&entry.Kind, &entry.ResourceID, &revision, &expiresAt); err != nil {
			return nil, fmt.Errorf("scan node sync applied: %w", err)
		}
		entry.Revision = uint64(revision)
		if expiresAt > 0 {
			entry.ExpiresAt = time.UnixMilli(expiresAt).UTC()
		}
		entries = append(entries, entry)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list node sync applied: %w", err)
	}
	return entries, nil
}

// NodeSyncDigest returns the deterministic digest of one kind's applied map and
// persists it in the cursor table. The digest is SHA-256 over the sorted
// resource IDs and revisions, so it is identical across restarts and does not
// depend on query order.
func (s *Store) NodeSyncDigest(ctx context.Context, kind string) (string, error) {
	if s == nil || s.db == nil {
		return "", ErrUnavailable
	}
	if kind == "" {
		return "", errors.New("node sync digest: kind is required")
	}
	now := time.Now().UTC()
	rows, err := s.db.Query(ctx,
		`SELECT resource_id, revision FROM node_sync_applied
		 WHERE kind=?1 AND (expires_at <= 0 OR expires_at > ?2)
		 ORDER BY resource_id`, kind, now.UnixMilli())
	if err != nil {
		return "", fmt.Errorf("compute node sync digest: %w", err)
	}
	defer rows.Close()
	hash := sha256.New()
	for rows.Next() {
		var resourceID string
		var revision int64
		if err := rows.Scan(&resourceID, &revision); err != nil {
			return "", fmt.Errorf("scan node sync digest: %w", err)
		}
		_, _ = hash.Write([]byte(resourceID))
		_, _ = hash.Write([]byte("|"))
		_, _ = hash.Write([]byte(strconv.FormatInt(revision, 10)))
		_, _ = hash.Write([]byte{'\n'})
	}
	if err := rows.Err(); err != nil {
		return "", fmt.Errorf("compute node sync digest: %w", err)
	}
	digest := hex.EncodeToString(hash.Sum(nil))
	if _, err := s.db.Exec(ctx, `
		INSERT INTO node_sync_cursor (kind, digest, updated_at) VALUES (?1,?2,?3)
		ON CONFLICT (kind) DO UPDATE SET digest=excluded.digest, updated_at=excluded.updated_at`,
		kind, digest, time.Now().UTC()); err != nil {
		return "", fmt.Errorf("store node sync digest: %w", err)
	}
	return digest, nil
}

// NodeSyncDigests computes one digest per known kind. Kinds that only have a
// cursor row keep reporting the digest of an empty map so Cloud can still see
// that the node's state for them is empty.
func (s *Store) NodeSyncDigests(ctx context.Context) (map[string]string, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	rows, err := s.db.Query(ctx, `
		SELECT kind FROM node_sync_applied
		UNION
		SELECT kind FROM node_sync_cursor
		ORDER BY kind`)
	if err != nil {
		return nil, fmt.Errorf("list node sync digest kinds: %w", err)
	}
	kinds := make([]string, 0)
	for rows.Next() {
		var kind string
		if err := rows.Scan(&kind); err != nil {
			rows.Close()
			return nil, fmt.Errorf("scan node sync digest kind: %w", err)
		}
		kinds = append(kinds, kind)
	}
	if err := rows.Err(); err != nil {
		rows.Close()
		return nil, fmt.Errorf("list node sync digest kinds: %w", err)
	}
	rows.Close()
	digests := make(map[string]string, len(kinds))
	for _, kind := range kinds {
		digest, err := s.NodeSyncDigest(ctx, kind)
		if err != nil {
			return nil, err
		}
		digests[kind] = digest
	}
	return digests, nil
}

// EnqueueNodeSyncOutboxItem persists one event or request with a stable id. A
// repeated id is a no-op, so a restart or retry never duplicates work.
func (s *Store) EnqueueNodeSyncOutboxItem(ctx context.Context, item NodeSyncOutboxItem) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if item.EventID == "" || item.Kind == "" || len(item.Payload) == 0 {
		return errors.New("enqueue node sync outbox: id, kind and payload are required")
	}
	createdAt := item.CreatedAt
	if createdAt.IsZero() {
		createdAt = time.Now().UTC()
	}
	deadline := item.Deadline
	if deadline.IsZero() {
		deadline = time.UnixMilli(0).UTC()
	}
	_, err := s.db.Exec(ctx, `
		INSERT INTO node_sync_outbox
		    (event_id, kind, payload, state, request, deadline_at, created_at, attempts, last_error)
		VALUES (?1,?2,?3,?4,?5,?6,?7,0,'')
		ON CONFLICT (event_id) DO NOTHING`,
		item.EventID, item.Kind, item.Payload, NodeSyncOutboxPending,
		item.Request, deadline, createdAt)
	if err != nil {
		return fmt.Errorf("enqueue node sync outbox: %w", err)
	}
	return nil
}

// ClaimNodeSyncOutbox selects due items and marks them sending in one
// transaction. Polls claim events only; pushes may claim both events and
// requests. The claim keeps a poll and a push from sending the same item
// concurrently while preserving at-least-once delivery on failure.
func (s *Store) ClaimNodeSyncOutbox(ctx context.Context, now time.Time, retry time.Duration,
	includeRequests bool, limit int) ([]NodeSyncOutboxItem, error) {
	if s == nil || s.db == nil {
		return nil, ErrUnavailable
	}
	if limit <= 0 {
		limit = 100
	}
	if retry < 0 {
		retry = 0
	}
	due := now.Add(-retry)
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return nil, fmt.Errorf("claim node sync outbox: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	query := `
		SELECT event_id, kind, payload, state, request, deadline_at, created_at, last_attempt_at, attempts, last_error
		FROM node_sync_outbox
		WHERE state IN (?1,?2) AND last_attempt_at <= ?3 AND (request=0 OR deadline_at > ?4)`
	args := []any{NodeSyncOutboxPending, NodeSyncOutboxDelivered, due, now}
	if !includeRequests {
		query += ` AND request=0`
	}
	query += ` ORDER BY created_at, event_id LIMIT ?5`
	args = append(args, limit)
	rows, err := tx.Query(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("claim node sync outbox: %w", err)
	}
	items := make([]NodeSyncOutboxItem, 0)
	ids := make([]string, 0)
	for rows.Next() {
		var item NodeSyncOutboxItem
		if err := rows.Scan(&item.EventID, &item.Kind, &item.Payload, &item.State, &item.Request,
			&item.Deadline, &item.CreatedAt, &item.LastAttemptAt, &item.Attempts, &item.LastError); err != nil {
			rows.Close()
			return nil, fmt.Errorf("scan node sync outbox: %w", err)
		}
		items = append(items, item)
		ids = append(ids, item.EventID)
	}
	if err := rows.Err(); err != nil {
		rows.Close()
		return nil, fmt.Errorf("claim node sync outbox: %w", err)
	}
	rows.Close()
	if len(ids) == 0 {
		if err := tx.Commit(ctx); err != nil {
			return nil, fmt.Errorf("claim node sync outbox: %w", err)
		}
		return items, nil
	}
	if _, err := tx.Exec(ctx, `
		UPDATE node_sync_outbox SET state=?2, last_attempt_at=?3
		WHERE event_id IN (SELECT value FROM json_each(?1)) AND state IN (?4,?5)`,
		jsonList(ids), NodeSyncOutboxSending, now, NodeSyncOutboxPending, NodeSyncOutboxDelivered); err != nil {
		return nil, fmt.Errorf("claim node sync outbox: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, fmt.Errorf("claim node sync outbox: %w", err)
	}
	for index := range items {
		items[index].State = NodeSyncOutboxSending
	}
	return items, nil
}

// ReleaseNodeSyncOutbox returns failed sends to the pending state and records
// the bounded error text. The next attempt is delayed by the caller's retry
// interval.
func (s *Store) ReleaseNodeSyncOutbox(ctx context.Context, eventIDs []string, now time.Time, message string) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if len(eventIDs) == 0 {
		return nil
	}
	if _, err := s.db.Exec(ctx, `
		UPDATE node_sync_outbox
		SET state=?2, attempts=attempts+1, last_attempt_at=?3, last_error=?4
		WHERE event_id IN (SELECT value FROM json_each(?1)) AND state=?5`,
		jsonList(eventIDs), NodeSyncOutboxPending, now, message, NodeSyncOutboxSending); err != nil {
		return fmt.Errorf("release node sync outbox: %w", err)
	}
	return nil
}

// MarkNodeSyncOutboxDelivered records a successful send that still waits for a
// receipt. The item is retried after the caller's retry interval if Cloud does
// not return an event result or response.
func (s *Store) MarkNodeSyncOutboxDelivered(ctx context.Context, eventIDs []string, now time.Time) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if len(eventIDs) == 0 {
		return nil
	}
	if _, err := s.db.Exec(ctx, `
		UPDATE node_sync_outbox
		SET state=?2, attempts=attempts+1, last_attempt_at=?3
		WHERE event_id IN (SELECT value FROM json_each(?1)) AND state=?4`,
		jsonList(eventIDs), NodeSyncOutboxDelivered, now, NodeSyncOutboxSending); err != nil {
		return fmt.Errorf("mark node sync outbox delivered: %w", err)
	}
	return nil
}

// AckNodeSyncOutbox marks an event or request acked after Cloud returned its
// receipt. The retention prune removes it later.
func (s *Store) AckNodeSyncOutbox(ctx context.Context, eventIDs []string) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if len(eventIDs) == 0 {
		return nil
	}
	if _, err := s.db.Exec(ctx, `
		UPDATE node_sync_outbox SET state=?2 WHERE event_id IN (SELECT value FROM json_each(?1))`,
		jsonList(eventIDs), NodeSyncOutboxAcked); err != nil {
		return fmt.Errorf("ack node sync outbox: %w", err)
	}
	return nil
}

// ExpireNodeSyncRequests removes requests whose deadline has passed. Events do
// not expire and keep retrying.
func (s *Store) ExpireNodeSyncRequests(ctx context.Context, now time.Time) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if _, err := s.db.Exec(ctx, `
		UPDATE node_sync_outbox SET state=?1
		WHERE request=1 AND deadline_at > 0 AND deadline_at <= ?2 AND state IN (?3,?4,?5)`,
		NodeSyncOutboxExpired, now, NodeSyncOutboxPending, NodeSyncOutboxDelivered, NodeSyncOutboxSending); err != nil {
		return fmt.Errorf("expire node sync requests: %w", err)
	}
	return nil
}

// RecoverNodeSyncOutbox returns items stranded by a process crash while they
// were being sent. The same stable ids are retried, so recovery is safe.
func (s *Store) RecoverNodeSyncOutbox(ctx context.Context) error {
	if s == nil || s.db == nil {
		return ErrUnavailable
	}
	if _, err := s.db.Exec(ctx,
		`UPDATE node_sync_outbox SET state=?1 WHERE state=?2`,
		NodeSyncOutboxPending, NodeSyncOutboxSending); err != nil {
		return fmt.Errorf("recover node sync outbox: %w", err)
	}
	return nil
}

// NodeSyncOutboxItemState reads one outbox state for tests and bounded
// diagnostics.
func (s *Store) NodeSyncOutboxItemState(ctx context.Context, eventID string) (string, error) {
	if s == nil || s.db == nil {
		return "", ErrUnavailable
	}
	var state string
	if err := s.db.QueryRow(ctx,
		`SELECT state FROM node_sync_outbox WHERE event_id=?1`, eventID).Scan(&state); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return "", ErrNotFound
		}
		return "", fmt.Errorf("read node sync outbox state: %w", err)
	}
	return state, nil
}

// NodeSyncRetention is how long an acknowledged outbox row or inbox command is
// kept for duplicate suppression before the maintenance loop removes it.
const NodeSyncRetention = 7 * 24 * time.Hour

// PruneNodeSync removes acknowledged outbox rows and inbox commands older than
// retention. Pending work is never touched. The applied map keeps the durable
// revision, and replaying an old keyed event or command is idempotent, so the
// prune does not lose state.
func (s *Store) PruneNodeSync(ctx context.Context, now time.Time, retention time.Duration) (int64, error) {
	if s == nil || s.db == nil {
		return 0, ErrUnavailable
	}
	if retention <= 0 {
		return 0, errors.New("prune node sync: retention must be positive")
	}
	cutoff := now.Add(-retention)
	var removed int64
	result, err := s.db.Exec(ctx, `
		DELETE FROM node_sync_outbox
		WHERE state IN (?1,?2) AND COALESCE(NULLIF(last_attempt_at,0), created_at) < ?3`,
		NodeSyncOutboxAcked, NodeSyncOutboxExpired, cutoff)
	if err != nil {
		return 0, fmt.Errorf("prune node sync outbox: %w", err)
	}
	removed += result.RowsAffected()
	// Usage events older than the retention horizon can no longer be booked:
	// Cloud rejects their windows, so keeping them pending only grows the
	// outbox. Drop them as a terminal local loss instead.
	result, err = s.db.Exec(ctx, `
		DELETE FROM node_sync_outbox
		WHERE state IN (?1,?2) AND kind='usage_batch' AND created_at < ?3`,
		NodeSyncOutboxPending, NodeSyncOutboxDelivered, cutoff)
	if err != nil {
		return 0, fmt.Errorf("prune expired usage events: %w", err)
	}
	removed += result.RowsAffected()
	result, err = s.db.Exec(ctx, `
		DELETE FROM node_sync_inbox WHERE ack_pending=0 AND received_at < ?1`, cutoff)
	if err != nil {
		return 0, fmt.Errorf("prune node sync inbox: %w", err)
	}
	removed += result.RowsAffected()
	result, err = s.db.Exec(ctx, `
		DELETE FROM node_sync_applied WHERE expires_at > 0 AND expires_at < ?1`,
		now.UnixMilli())
	if err != nil {
		return 0, fmt.Errorf("prune expired applied entries: %w", err)
	}
	removed += result.RowsAffected()
	return removed, nil
}
