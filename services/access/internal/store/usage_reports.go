package store

import (
	"context"
	"database/sql"
	"errors"
	"strconv"
)

const usageReportSequenceKey = "usage.report_sequence"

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
