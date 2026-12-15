package store

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/hex"
	"errors"
	"strconv"
)

const (
	usageReportSequenceKey    = "usage.report_sequence"
	usageReportIncarnationKey = "usage.report_incarnation"
)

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
// sequence, which Central signals with 409 when it sees a rollback.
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
	if err := tx.Commit(ctx); err != nil {
		return "", err
	}
	return incarnation, nil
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
