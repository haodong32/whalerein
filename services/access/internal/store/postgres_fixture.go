package store

import (
	"bytes"
	"context"
	"crypto/sha256"
	"embed"
	"errors"
	"fmt"
	"strings"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

//go:embed migrations/*.sql
var migrationFS embed.FS

const migrationLockKey int64 = 0x5748524143434553 // "WHRACCES"

// OpenPostgres is retained only for explicit PostgreSQL migration fixtures.
// Runtime configuration never selects it: an Access node always opens SQLite.
func OpenPostgres(ctx context.Context, databaseURL string) (*Store, error) {
	return openPostgres(ctx, databaseURL)
}

const (
	// dataPoolFloor keeps ordinary request concurrency from reducing the data
	// pool to pgx's CPU-derived minimum. The mixed-load benchmark runs four
	// history readers and one attachment reader alongside Watch traffic.
	dataPoolFloor = 16
	// controlPoolMax reserves a small, independent connection budget for
	// pairing and other control-plane writes under data-plane saturation.
	controlPoolMax = 4
)

func dataPoolSize(configured int32) int32 {
	if configured < dataPoolFloor {
		return dataPoolFloor
	}
	return configured
}

// Open parses a DSN, opens separate data and control pools, and verifies
// connectivity. The DSN controls the data pool; a bounded control pool is
// opened from the same DSN so control writes never queue behind data reads.
func openPostgres(ctx context.Context, databaseURL string) (*Store, error) {
	cfg, err := pgxpool.ParseConfig(databaseURL)
	if err != nil {
		// pgx parse errors can include user-supplied connection identity.
		return nil, errors.New("parse database_path: invalid connection configuration")
	}
	cfg.MaxConns = dataPoolSize(cfg.MaxConns)
	pool, err := pgxpool.NewWithConfig(ctx, cfg)
	if err != nil {
		return nil, fmt.Errorf("open database: %w", err)
	}
	controlCfg := cfg.Copy()
	controlCfg.MaxConns = controlPoolMax
	if controlCfg.MinConns > controlPoolMax {
		controlCfg.MinConns = controlPoolMax
	}
	control, err := pgxpool.NewWithConfig(ctx, controlCfg)
	if err != nil {
		pool.Close()
		return nil, fmt.Errorf("open control database: %w", err)
	}
	store := &Store{db: pool, control: control}
	if err := store.Ping(ctx); err != nil {
		store.Close()
		return nil, err
	}
	return store, nil
}

// NewWithPool wraps an existing pool. It is intended for component tests and
// for callers that already own the pool.
func NewWithPool(pool *pgxpool.Pool) *Store {
	if pool == nil {
		return &Store{}
	}
	return newStore(pool)
}

// Pool exposes the underlying pool for component tests.
func (s *Store) Pool() *pgxpool.Pool {
	pool, _ := s.db.(*pgxpool.Pool)
	return pool
}

// Migrate selects the migration ledger for a store opened by a test fixture.
func (s *Store) Migrate(ctx context.Context) error {
	if s != nil && s.sqlite {
		return s.MigrateSQLite(ctx)
	}
	return migrate(ctx, s.poolBegin)
}

// migrate applies the embedded ledger and schema atomically under a database lock.
func migrate(ctx context.Context, begin func(context.Context) (pgx.Tx, error)) error {
	entries, err := migrationFS.ReadDir("migrations")
	if err != nil {
		return fmt.Errorf("read migrations: %w", err)
	}
	tx, err := begin(ctx)
	if err != nil {
		return fmt.Errorf("begin migration: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if _, err := tx.Exec(ctx, "SELECT pg_advisory_xact_lock($1)", migrationLockKey); err != nil {
		return fmt.Errorf("lock migrations: %w", err)
	}
	if _, err := tx.Exec(ctx, `CREATE TABLE IF NOT EXISTS schema_migrations (
 name text PRIMARY KEY, checksum bytea NOT NULL, applied_at timestamptz NOT NULL DEFAULT now())`); err != nil {
		return fmt.Errorf("create migration ledger: %w", err)
	}
	// A binary older than the database must not start against an unknown schema.
	rows, err := tx.Query(ctx, "SELECT name FROM schema_migrations")
	if err != nil {
		return err
	}
	known := make(map[string]bool)
	for _, entry := range entries {
		known[entry.Name()] = true
	}
	unknown := false
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			rows.Close()
			return err
		}
		unknown = unknown || !known[name]
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return err
	}
	if unknown {
		return errors.New("database contains a newer migration; upgrade Access")
	}
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasSuffix(entry.Name(), ".sql") {
			continue
		}
		raw, err := migrationFS.ReadFile("migrations/" + entry.Name())
		if err != nil {
			return fmt.Errorf("read migration %s: %w", entry.Name(), err)
		}
		checksum := sha256.Sum256(raw)
		var applied []byte
		err = tx.QueryRow(ctx, "SELECT checksum FROM schema_migrations WHERE name=$1", entry.Name()).Scan(&applied)
		if err == nil {
			if !bytes.Equal(applied, checksum[:]) {
				return fmt.Errorf("migration checksum changed: %s", entry.Name())
			}
			continue
		}
		if !errors.Is(err, pgx.ErrNoRows) {
			return err
		}
		for _, statement := range splitStatements(string(raw)) {
			if _, err := tx.Exec(ctx, statement); err != nil {
				return fmt.Errorf("apply migration %s: %w", entry.Name(), err)
			}
		}
		if _, err := tx.Exec(ctx, "INSERT INTO schema_migrations(name,checksum) VALUES ($1,$2)", entry.Name(), checksum[:]); err != nil {
			return err
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit migration: %w", err)
	}
	return nil
}

// splitStatements splits a controlled migration file into complete statements.
// It is aware of SQL single-quoted strings and line comments so semicolons in
// comments do not produce partial statements.
func splitStatements(raw string) []string {
	var out []string
	var b strings.Builder
	inSingle := false
	for i := 0; i < len(raw); {
		c := raw[i]
		if inSingle {
			b.WriteByte(c)
			if c == '\'' {
				if i+1 < len(raw) && raw[i+1] == '\'' {
					b.WriteByte(raw[i+1])
					i += 2
					continue
				}
				inSingle = false
			}
			i++
			continue
		}
		switch {
		case c == '\'':
			inSingle = true
			b.WriteByte(c)
			i++
		case c == '-' && i+1 < len(raw) && raw[i+1] == '-':
			end := strings.IndexByte(raw[i:], '\n')
			if end < 0 {
				b.WriteString(raw[i:])
				i = len(raw)
				continue
			}
			b.WriteString(raw[i : i+end])
			i += end
		case c == ';':
			if statement := strings.TrimSpace(b.String()); statement != "" {
				out = append(out, statement)
			}
			b.Reset()
			i++
		default:
			b.WriteByte(c)
			i++
		}
	}
	if statement := strings.TrimSpace(b.String()); statement != "" {
		out = append(out, statement)
	}
	return out
}
