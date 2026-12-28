package store

import (
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// TestSplitSQLiteStatementsKeepsQuotedSeparatorsAndDropsComments pins the
// statement splitter used to resume a partially applied additive migration: a
// semicolon inside a quoted literal, quoted identifier or line comment must not
// split the statement, comments must not reach SQLite, and a bare minus sign is
// not the start of a comment.
func TestSplitSQLiteStatementsKeepsQuotedSeparatorsAndDropsComments(t *testing.T) {
	raw := strings.Join([]string{
		"-- leading comment; not a statement",
		"ALTER TABLE requests ADD COLUMN enrollment_generation INTEGER; -- trailing comment",
		"CREATE INDEX requests_generation ON requests(a, 'b;c');",
		`INSERT INTO t VALUES ('it''s; fine', "dq;""x", ` + "`bt;x`" + `, [br;x]);`,
		"SELECT 1 - 2;",
		"",
	}, "\n")
	want := []string{
		"ALTER TABLE requests ADD COLUMN enrollment_generation INTEGER",
		"CREATE INDEX requests_generation ON requests(a, 'b;c')",
		`INSERT INTO t VALUES ('it''s; fine', "dq;""x", ` + "`bt;x`" + `, [br;x])`,
		"SELECT 1 - 2",
	}
	got := splitSQLiteStatements(raw)
	if len(got) != len(want) {
		t.Fatalf("statements = %#v, want %#v", got, want)
	}
	for index := range want {
		if got[index] != want[index] {
			t.Fatalf("statement %d = %q, want %q", index, got[index], want[index])
		}
	}
}

// TestSQLiteAddColumnTargetRequiresAlterTableAddColumn proves only a real
// ALTER TABLE ... ADD COLUMN statement is treated as an additive column, so the
// resume path skips an already-present column and still runs every other
// statement.
func TestSQLiteAddColumnTargetRequiresAlterTableAddColumn(t *testing.T) {
	if _, _, ok := sqliteAddColumnTarget("SELECT 1"); ok {
		t.Fatal("a short non-ALTER statement was recognized as an added column")
	}
	table, column, ok := sqliteAddColumnTarget("ALTER TABLE `Hosts` ADD COLUMN \"Disabled_At\" INTEGER")
	if !ok || table != "hosts" || column != "disabled_at" {
		t.Fatalf("target = %q.%q ok=%v, want hosts.disabled_at", table, column, ok)
	}
}

// TestLegacyPartialMigrationResumeSkipsExistingColumnsAndFailsClosed proves a
// released additive migration whose ledger row is missing is resumed statement
// by statement: an already-present column is skipped, the remaining statements
// still run, and an inspection or resume failure surfaces instead of being
// reported as a repaired migration.
func TestLegacyPartialMigrationResumeSkipsExistingColumnsAndFailsClosed(t *testing.T) {
	ctx := context.Background()
	const name = "003_requests_enrollment_generation.sql"
	const body = "ALTER TABLE requests ADD COLUMN enrollment_generation INTEGER;\n" +
		"CREATE INDEX requests_generation ON requests(enrollment_generation);"

	t.Run("column inspection failure fails closed", func(t *testing.T) {
		boom := errors.New("pragma read failed")
		tx := &externalTx{queryRowFn: func(context.Context, string, ...any) pgx.Row { return externalRow{err: boom} }}
		repaired, err := applyLegacyPartialSQLiteMigration(ctx, tx, name, body)
		if repaired || !errors.Is(err, boom) || !strings.Contains(err.Error(), "inspect legacy column") {
			t.Fatalf("inspection failure = repaired=%v err=%v", repaired, err)
		}
	})

	t.Run("resumed statement failure fails closed", func(t *testing.T) {
		boom := errors.New("resume failed")
		tx := &externalTx{
			queryRowFn: func(context.Context, string, ...any) pgx.Row {
				return externalRow{values: []any{1}}
			},
			execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
				return pgconn.CommandTag{}, boom
			},
		}
		repaired, err := applyLegacyPartialSQLiteMigration(ctx, tx, name, body)
		if repaired || !errors.Is(err, boom) || !strings.Contains(err.Error(), "resume legacy migration statement") {
			t.Fatalf("resume failure = repaired=%v err=%v", repaired, err)
		}
	})

	t.Run("existing column is skipped and the rest resumes", func(t *testing.T) {
		var executed []string
		tx := &externalTx{
			queryRowFn: func(context.Context, string, ...any) pgx.Row { return externalRow{values: []any{1}} },
			execFn: func(_ context.Context, sql string, _ ...any) (pgconn.CommandTag, error) {
				executed = append(executed, sql)
				return pgconn.NewCommandTag("UPDATE 1"), nil
			},
		}
		repaired, err := applyLegacyPartialSQLiteMigration(ctx, tx, name, body)
		if err != nil || !repaired {
			t.Fatalf("resume = repaired=%v err=%v", repaired, err)
		}
		if len(executed) != 1 || !strings.HasPrefix(executed[0], "CREATE INDEX") {
			t.Fatalf("executed statements = %#v, want only the pending index", executed)
		}
	})
}
