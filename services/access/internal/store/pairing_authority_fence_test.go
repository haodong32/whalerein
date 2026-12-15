package store

import (
	"context"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// The pairing activation trigger compares the transaction-scoped serving
// authority, so the outcome read path must apply it exactly like the confirm
// path does. Otherwise a concurrent session renewal can activate a grant that
// the renewed authority should have fenced.
func TestPairingOutcomeAppliesTheServingAuthority(t *testing.T) {
	var applied []string
	tx := &scriptedTx{
		queryRowFn: func(context.Context, string, ...any) pgx.Row {
			return syntheticRow{err: pgx.ErrNoRows}
		},
		execFn: func(_ context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
			if strings.Contains(sql, "whalerein.session_authority") {
				applied = append(applied, args[0].(string))
			}
			return updateTag(1), nil
		},
	}
	db := &fakeDB{t: t, beginFn: func(context.Context) (pgx.Tx, error) { return tx, nil }}
	s := newStore(db)
	ctx := WithDeviceSessionAuthority(context.Background(), "revision-7")
	if _, err := s.PairingOutcome(ctx, "claim", "device"); err == nil {
		t.Fatal("missing outcome row must not be reported as active")
	}
	if len(applied) != 1 || applied[0] != "revision-7" {
		t.Fatalf("serving authority applications = %v, want [revision-7]", applied)
	}
}
