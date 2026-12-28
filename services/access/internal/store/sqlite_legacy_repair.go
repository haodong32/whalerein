package store

import (
	"context"
	"fmt"
	"strings"

	"github.com/jackc/pgx/v5"
)

// sqliteAdditiveMigrations lists the released migrations whose non-idempotent
// statements are ADD COLUMN operations. An older, pre-transactional runner
// could commit any prefix of these statements without recording the ledger row.
// When the ledger row is missing but at least one target column already exists,
// the migration is resumed statement by statement: existing columns are skipped
// and every remaining ALTER, index or backfill runs in the same transaction as
// the ledger row. A clean database runs the original migration body unchanged.
var sqliteAdditiveMigrations = map[string][]struct{ table, column string }{
	"003_requests_enrollment_generation.sql": {
		{"requests", "enrollment_generation"},
	},
	"004_payload_auth_mode.sql": {
		{"temporary_ciphertext_objects", "auth_mode"},
		{"temporary_ciphertext_objects", "enrollment_generation_legacy"},
	},
	"007_standalone_host_enrollment.sql": {
		{"hosts", "disabled_at"},
		{"hosts", "relay_credential_hash"},
	},
	"009_revocation_sync_latch.sql": {
		{"revocation_cursor", "ever_synced"},
	},
}

// applyLegacyPartialSQLiteMigration resumes a released additive migration whose
// columns are partially present. It returns false when the migration has no
// additive column state to repair so the caller applies the original body as
// one statement batch.
func applyLegacyPartialSQLiteMigration(ctx context.Context, tx pgx.Tx, name, body string) (bool, error) {
	columns, ok := sqliteAdditiveMigrations[name]
	if !ok {
		return false, nil
	}
	existing := make(map[string]bool, len(columns))
	for _, target := range columns {
		var count int
		// The table name comes from the static migration manifest above, never
		// from a caller or database value.
		if err := tx.QueryRow(ctx, `SELECT count(*) FROM pragma_table_info('`+target.table+`') WHERE name = ?1`, target.column).Scan(&count); err != nil {
			return false, fmt.Errorf("inspect legacy column %s.%s: %w", target.table, target.column, err)
		}
		if count > 0 {
			existing[target.table+"."+target.column] = true
		}
	}
	if len(existing) == 0 {
		return false, nil
	}
	for _, statement := range splitSQLiteStatements(body) {
		if table, column, ok := sqliteAddColumnTarget(statement); ok && existing[table+"."+column] {
			continue
		}
		if _, err := tx.Exec(ctx, statement); err != nil {
			return false, fmt.Errorf("resume legacy migration statement: %w", err)
		}
	}
	return true, nil
}

// sqliteAddColumnTarget recognizes an `ALTER TABLE t ADD COLUMN c ...` statement
// and returns its lowercase table and column names.
func sqliteAddColumnTarget(statement string) (table, column string, ok bool) {
	fields := strings.Fields(statement)
	if len(fields) < 6 {
		return "", "", false
	}
	if !strings.EqualFold(fields[0], "ALTER") ||
		!strings.EqualFold(fields[1], "TABLE") ||
		!strings.EqualFold(fields[3], "ADD") ||
		!strings.EqualFold(fields[4], "COLUMN") {
		return "", "", false
	}
	return strings.ToLower(strings.Trim(fields[2], "`\"[]")),
		strings.ToLower(strings.Trim(fields[5], "`\"[]")), true
}

// splitSQLiteStatements splits a simple SQLite migration script on top-level
// semicolons. It understands line comments, quoted strings and quoted
// identifiers; the additive migrations it is used for contain no procedural
// BEGIN...END blocks. Comments are omitted from the returned statements.
func splitSQLiteStatements(raw string) []string {
	var statements []string
	var current strings.Builder
	flush := func() {
		if statement := strings.TrimSpace(current.String()); statement != "" {
			statements = append(statements, statement)
		}
		current.Reset()
	}
	var singleQuote, doubleQuote, backtick, bracket, lineComment bool
	for index := 0; index < len(raw); index++ {
		character := raw[index]
		if lineComment {
			if character == '\n' {
				lineComment = false
				current.WriteByte('\n')
			}
			continue
		}
		if singleQuote || doubleQuote || backtick || bracket {
			current.WriteByte(character)
			switch {
			case singleQuote && character == '\'':
				if index+1 < len(raw) && raw[index+1] == '\'' {
					index++
					current.WriteByte('\'')
				} else {
					singleQuote = false
				}
			case doubleQuote && character == '"':
				if index+1 < len(raw) && raw[index+1] == '"' {
					index++
					current.WriteByte('"')
				} else {
					doubleQuote = false
				}
			case backtick && character == '`':
				backtick = false
			case bracket && character == ']':
				bracket = false
			}
			continue
		}
		switch character {
		case '-':
			if index+1 < len(raw) && raw[index+1] == '-' {
				index++
				lineComment = true
				continue
			}
			current.WriteByte(character)
		case '\'':
			singleQuote = true
			current.WriteByte(character)
		case '"':
			doubleQuote = true
			current.WriteByte(character)
		case '`':
			backtick = true
			current.WriteByte(character)
		case '[':
			bracket = true
			current.WriteByte(character)
		case ';':
			flush()
		default:
			current.WriteByte(character)
		}
	}
	flush()
	return statements
}
