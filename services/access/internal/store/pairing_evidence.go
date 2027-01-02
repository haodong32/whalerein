package store

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// PairingEvidence is the durable COMMIT outbox and evidence for one pairing
// operation. It replaces the PAIRING_AUTHORIZE row that used to live in the
// generic requests table: the notice is forwarded to the Host from here and the
// Host acknowledgement is stored back here.
type PairingEvidence struct {
	OperationID  string
	RequestID    string
	TokenHash    []byte
	HostID       string
	DeviceID     string
	Fingerprint  string
	AuthHash     []byte
	Protocol     uint32
	Notice       []byte
	Result       []byte
	Status       whalereinv1.OnlineStatus
	ErrorCode    whalereinv1.ErrorCode
	ErrorMessage string
	Attempts     int
	NextForward  time.Time
	SessionID    string
	SessionAuth  string
	TraceID      string
	CreatedAt    time.Time
	UpdatedAt    time.Time
	ExpiresAt    time.Time
}

const pairingEvidenceColumns = `operation_id, request_id, token_hash, host_id, device_id, fingerprint, auth_hash,
	protocol_version, notice, result, status, error_code, error_message, attempts, next_forward_at,
	COALESCE(device_session_id,''), COALESCE(device_session_authority,''), trace_id, created_at, updated_at, expires_at`

func scanPairingEvidence(row pgx.Row) (PairingEvidence, error) {
	var ev PairingEvidence
	var status string
	var code int32
	err := row.Scan(&ev.OperationID, &ev.RequestID, &ev.TokenHash, &ev.HostID, &ev.DeviceID, &ev.Fingerprint,
		&ev.AuthHash, &ev.Protocol, &ev.Notice, &ev.Result, &status, &code, &ev.ErrorMessage, &ev.Attempts,
		&ev.NextForward, &ev.SessionID, &ev.SessionAuth, &ev.TraceID, &ev.CreatedAt, &ev.UpdatedAt, &ev.ExpiresAt)
	if err != nil {
		return PairingEvidence{}, wrapRequestScan(err)
	}
	ev.Status = parseStatus(status)
	ev.ErrorCode = whalereinv1.ErrorCode(code)
	return ev, nil
}

// insertPairingEvidenceTx records the COMMIT evidence in the same transaction
// that activates the grant.
func insertPairingEvidenceTx(ctx context.Context, tx pgx.Tx, ev PairingEvidence) error {
	_, err := tx.Exec(ctx, `INSERT INTO pairing_evidence (
		operation_id, request_id, token_hash, host_id, device_id, fingerprint, auth_hash,
		protocol_version, notice, status, next_forward_at, device_session_id, device_session_authority,
		trace_id, created_at, updated_at, expires_at
	) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'received',?10,
		NULLIF(?11,''),
		CASE WHEN ?11='' THEN NULL ELSE (SELECT authority_revision FROM device_sessions WHERE session_id=?11) END,
		?12,?13,?13,?14)`,
		ev.OperationID, ev.RequestID, ev.TokenHash, ev.HostID, ev.DeviceID, ev.Fingerprint, ev.AuthHash,
		ev.Protocol, ev.Notice, ev.CreatedAt, ev.SessionID, ev.TraceID, ev.CreatedAt, ev.ExpiresAt)
	return err
}

// PairingEvidence loads one evidence row by request id.
func (s *Store) PairingEvidence(ctx context.Context, requestID string) (PairingEvidence, error) {
	row := s.db.QueryRow(ctx, `SELECT `+pairingEvidenceColumns+` FROM pairing_evidence WHERE request_id=?1`, requestID)
	return scanPairingEvidence(row)
}

// ClaimDuePairingEvidence leases due pending evidence rows for forwarding.
func (s *Store) ClaimDuePairingEvidence(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]PairingEvidence, error) {
	if limit <= 0 {
		return nil, nil
	}
	query := `
		WITH due AS (
			SELECT operation_id FROM pairing_evidence
			WHERE status = 'received' AND next_forward_at <= ?1 AND expires_at > ?1
			ORDER BY next_forward_at
			LIMIT ?2
		)
		UPDATE pairing_evidence AS e
		SET next_forward_at = ?3, attempts = e.attempts + 1, updated_at = ?1
		FROM due /* FOR UPDATE SKIP LOCKED */
		WHERE e.operation_id = due.operation_id
		RETURNING ` + pairingEvidenceColumns
	rows, err := s.db.Query(ctx, query, now, limit, now.Add(lease))
	if err != nil {
		return nil, fmt.Errorf("claim pairing evidence: %w", err)
	}
	defer rows.Close()
	out := make([]PairingEvidence, 0, limit)
	for rows.Next() {
		ev, err := scanPairingEvidence(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, ev)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("claim pairing evidence: %w", err)
	}
	return out, nil
}

// RetryPairingEvidence schedules the next delivery attempt. Pairing COMMIT
// evidence retries until its deadline and is never failed by attempt count.
func (s *Store) RetryPairingEvidence(ctx context.Context, requestID string, now, next time.Time) error {
	_, err := s.db.Exec(ctx, `UPDATE pairing_evidence SET next_forward_at=?2, updated_at=?3 WHERE request_id=?1 AND status='received'`, requestID, next, now)
	return err
}

// PairingEvidenceResult is one Host acknowledgement for a pairing COMMIT.
type PairingEvidenceResult struct {
	RequestID    string
	Status       whalereinv1.OnlineStatus
	ErrorCode    whalereinv1.ErrorCode
	ErrorMessage string
	Result       []byte
	At           time.Time
}

// ApplyPairingEvidenceResult stores the Host acknowledgement exactly once,
// under the same conditional-transition rule as command results.
func (s *Store) ApplyPairingEvidenceResult(ctx context.Context, upd PairingEvidenceResult) (bool, error) {
	cmd, err := s.db.Exec(ctx, `UPDATE pairing_evidence
		SET status=?2, error_code=?3, error_message=?4, result=?5, updated_at=?6
		WHERE request_id=?1 AND status='received' AND expires_at>?6`,
		upd.RequestID, StatusName(upd.Status), int32(upd.ErrorCode), upd.ErrorMessage, upd.Result, upd.At)
	if err != nil {
		return false, err
	}
	return cmd.RowsAffected() == 1, nil
}

// PublishDuringPairingEvidence applies the same managed-session fence to the
// evidence outbox that requests use for command delivery. The read-only
// verification transaction is closed before publish runs so network I/O never
// holds the SQLite connection.
func (s *Store) PublishDuringPairingEvidence(ctx context.Context, requestID string, publish func() error) error {
	var sessionID, authority *string
	var deviceID string
	err := s.poolQueryRow(ctx, `SELECT device_session_id,device_session_authority,device_id FROM pairing_evidence WHERE request_id=?1`, requestID).Scan(&sessionID, &authority, &deviceID)
	if errors.Is(err, pgx.ErrNoRows) {
		return ErrNotFound
	}
	if err != nil {
		return err
	}
	if sessionID == nil {
		return publish()
	}
	current := servingDeviceSessionAuthority(ctx)
	if authority == nil || (current != "" && *authority != current) {
		return ErrDeviceSessionEnded
	}
	if err := s.verifyPairingEvidencePublish(ctx, *sessionID, deviceID, *authority); err != nil {
		return err
	}
	return publish()
}

func (s *Store) verifyPairingEvidencePublish(ctx context.Context, sessionID, deviceID, authority string) error {
	tx, err := s.poolReadBegin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	return lockActiveDeviceSession(ctx, tx, sessionID, deviceID, "", authority)
}
