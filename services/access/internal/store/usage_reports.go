package store

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"

	"github.com/jackc/pgx/v5"
)

const (
	usageReportSequenceKey    = "usage.report_sequence"
	usageReportIncarnationKey = "usage.report_incarnation"
	usageReportPendingKey     = "usage.report_pending"
)

// PendingUsageSample is one frozen per-workspace, per-meter window of an
// in-flight usage report. It mirrors the wire sample so a replayed batch is
// byte-for-byte the payload Central may already have booked.
type PendingUsageSample struct {
	WorkspaceID       string `json:"workspaceId"`
	Meter             string `json:"meter"`
	BytesIn           uint64 `json:"bytesIn"`
	BytesOut          uint64 `json:"bytesOut"`
	WindowStartUnixMs int64  `json:"windowStartUnixMs"`
	WindowEndUnixMs   int64  `json:"windowEndUnixMs"`
}

// PendingUsageReport is the durable outbox record of one usage batch that was
// persisted before it was sent to Central. It carries the batch identity it was
// claimed under, so a restarted node replays this exact payload under the same
// (incarnation, seq) instead of reporting fresh samples under an identity
// Central already booked.
type PendingUsageReport struct {
	Incarnation string               `json:"incarnation"`
	Seq         uint64               `json:"seq"`
	Samples     []PendingUsageSample `json:"samples"`
}

// PendingUsageReport returns the durable batch kept for replay after a failed
// or lost usage report. ok is false when no batch is pending.
func (s *Store) PendingUsageReport(ctx context.Context) (PendingUsageReport, bool, error) {
	var raw string
	err := s.db.QueryRow(ctx, `SELECT value FROM app_settings WHERE key = ?1`, usageReportPendingKey).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		return PendingUsageReport{}, false, nil
	}
	if err != nil {
		return PendingUsageReport{}, false, err
	}
	var pending PendingUsageReport
	if err := json.Unmarshal([]byte(raw), &pending); err != nil {
		return PendingUsageReport{}, false, fmt.Errorf("usage report pending batch: %w", err)
	}
	if pending.Incarnation == "" || pending.Seq == 0 || len(pending.Samples) == 0 {
		return PendingUsageReport{}, false, fmt.Errorf("usage report pending batch: incomplete record")
	}
	return pending, true, nil
}

// SavePendingUsageReport persists one frozen batch and its claimed identity
// before the batch is sent. The caller clears it only after Central accepted the
// batch and the durable sequence advanced.
func (s *Store) SavePendingUsageReport(ctx context.Context, pending PendingUsageReport) error {
	raw, err := json.Marshal(pending)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(ctx,
		`INSERT INTO app_settings(key,value) VALUES (?1,?2)
		 ON CONFLICT (key) DO UPDATE SET value = excluded.value`,
		usageReportPendingKey, string(raw))
	return err
}

// DeletePendingUsageReport drops the durable replay record once the batch no
// longer needs to be retried.
func (s *Store) DeletePendingUsageReport(ctx context.Context) error {
	_, err := s.db.Exec(ctx, `DELETE FROM app_settings WHERE key = ?1`, usageReportPendingKey)
	return err
}

// UsageReportIncarnation returns the durable node incarnation that scopes the
// report sequence. A node database rebuild creates a fresh incarnation, so
// Central can no longer mistake new batches for retries of old ones.
func (s *Store) UsageReportIncarnation(ctx context.Context) (string, error) {
	var raw string
	err := s.db.QueryRow(ctx, `SELECT value FROM app_settings WHERE key = ?1`, usageReportIncarnationKey).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		incarnation, err := newUsageIncarnation()
		if err != nil {
			return "", err
		}
		if _, err := s.db.Exec(ctx,
			`INSERT INTO app_settings(key,value) VALUES (?1,?2) ON CONFLICT (key) DO NOTHING`,
			usageReportIncarnationKey, incarnation); err != nil {
			return "", err
		}
		// Another writer may have won the race; read the durable value.
		err = s.db.QueryRow(ctx, `SELECT value FROM app_settings WHERE key = ?1`, usageReportIncarnationKey).Scan(&raw)
		if err != nil {
			return "", err
		}
		return raw, nil
	}
	if err != nil {
		return "", err
	}
	return raw, nil
}

// RotateUsageReportIncarnation stores a fresh incarnation and resets the
// sequence, which Central signals with 409 when it sees a rollback. A pending
// batch kept for replay is rebased onto the fresh incarnation at sequence one
// inside the same transaction, so a crash during rotation cannot leave the
// durable pending identity colliding with the rejected one.
func (s *Store) RotateUsageReportIncarnation(ctx context.Context) (string, error) {
	incarnation, err := newUsageIncarnation()
	if err != nil {
		return "", err
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return "", err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if _, err := tx.Exec(ctx,
		`INSERT INTO app_settings(key,value) VALUES (?1,?2)
		 ON CONFLICT (key) DO UPDATE SET value = excluded.value`,
		usageReportIncarnationKey, incarnation); err != nil {
		return "", err
	}
	if _, err := tx.Exec(ctx,
		`INSERT INTO app_settings(key,value) VALUES (?1,'0')
		 ON CONFLICT (key) DO UPDATE SET value = '0'`,
		usageReportSequenceKey); err != nil {
		return "", err
	}
	if err := rebasePendingUsageReport(ctx, tx, incarnation); err != nil {
		return "", err
	}
	if err := tx.Commit(ctx); err != nil {
		return "", err
	}
	return incarnation, nil
}

// rebasePendingUsageReport moves a retained pending batch onto the fresh
// incarnation at sequence one. When no batch is pending it is a no-op.
func rebasePendingUsageReport(ctx context.Context, tx pgx.Tx, incarnation string) error {
	var raw string
	err := tx.QueryRow(ctx, `SELECT value FROM app_settings WHERE key = ?1`, usageReportPendingKey).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		return nil
	}
	if err != nil {
		return err
	}
	var pending PendingUsageReport
	if err := json.Unmarshal([]byte(raw), &pending); err != nil {
		return fmt.Errorf("usage report pending batch: %w", err)
	}
	pending.Incarnation = incarnation
	pending.Seq = 1
	encoded, err := json.Marshal(pending)
	if err != nil {
		return err
	}
	_, err = tx.Exec(ctx, `UPDATE app_settings SET value = ?1 WHERE key = ?2`, string(encoded), usageReportPendingKey)
	return err
}

func newUsageIncarnation() (string, error) {
	value := make([]byte, 8)
	if _, err := rand.Read(value); err != nil {
		return "", err
	}
	return hex.EncodeToString(value), nil
}

// UsageReportSequence returns the last durable per-node usage report sequence.
// A fresh node starts at zero and the first report uses one.
func (s *Store) UsageReportSequence(ctx context.Context) (uint64, error) {
	var raw string
	err := s.db.QueryRow(ctx, `SELECT value FROM app_settings WHERE key = ?1`, usageReportSequenceKey).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		return 0, nil
	}
	if err != nil {
		return 0, err
	}
	sequence, err := strconv.ParseUint(raw, 10, 64)
	if err != nil {
		return 0, err
	}
	return sequence, nil
}

// AdvanceUsageReportSequence records a sequence that Central accepted. It only
// moves forward, so a duplicate acknowledgement cannot rewind the counter.
func (s *Store) AdvanceUsageReportSequence(ctx context.Context, sequence uint64) error {
	_, err := s.db.Exec(ctx,
		`INSERT INTO app_settings(key,value) VALUES (?1,?2)
		 ON CONFLICT (key) DO UPDATE SET value =
		   CASE WHEN CAST(excluded.value AS INTEGER) > CAST(app_settings.value AS INTEGER)
		        THEN excluded.value ELSE app_settings.value END`,
		usageReportSequenceKey, strconv.FormatUint(sequence, 10))
	return err
}
