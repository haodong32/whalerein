package store

// SQLite is the only Access runtime storage. The adapter keeps the narrow pgx
// shaped seam the store callers already use, but every query below is native
// SQLite SQL: no dialect translation layer exists.
//
// Concurrency model: Open pins the pool to a single connection
// (SetMaxOpenConns(1)), so statements are serialized. Claims that used
// `FOR UPDATE SKIP LOCKED` keep only a comment as the ordering contract; a
// read-then-write pair still needs to run inside one transaction when its
// correctness depends on it. SQLite >= 3.35 is required for RETURNING and
// json_each-based IN lists.

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"embed"
	"errors"
	"fmt"
	"math"
	"reflect"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	_ "modernc.org/sqlite"
)

// Open opens one node-local SQLite database. The path is a filesystem path,
// never a network DSN: a node with an unreadable disk must fail startup rather
// than silently reach another node's storage.
func Open(ctx context.Context, path string) (*Store, error) {
	if strings.TrimSpace(path) == "" {
		return nil, errors.New("open database: a local SQLite path is required")
	}
	if strings.Contains(path, "://") {
		return nil, errors.New("open database: database_path is not a local SQLite path")
	}
	dsn := "file:" + path + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)&_pragma=synchronous(FULL)&_pragma=foreign_keys(ON)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, fmt.Errorf("open database: %w", err)
	}
	// One connection serializes writers, keeps the transaction-scoped session
	// authority setting visible to the pairing trigger, and turns busy errors
	// into a bounded retry instead of a false durable receipt.
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)
	db.SetConnMaxLifetime(0)
	if err := db.PingContext(ctx); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("ping database: %w", err)
	}
	data := &Store{sqlite: true}
	adapter := &sqliteDatabase{db: db, onBusy: func() { data.busy.Add(1) }}
	data.db = adapter
	data.control = adapter
	return data, nil
}

type sqliteDatabase struct {
	db             *sql.DB
	onBusy         func()
	queryOnlyDirty atomic.Bool
}

func (d *sqliteDatabase) normalize(err error) error {
	normalized := normalizeSQLiteError(err)
	if d.onBusy != nil && errors.Is(normalized, ErrUnavailable) {
		d.onBusy()
	}
	return normalized
}

func (d *sqliteDatabase) Ping(ctx context.Context) error { return d.db.PingContext(ctx) }
func (d *sqliteDatabase) Close()                         { _ = d.db.Close() }

func (d *sqliteDatabase) Query(ctx context.Context, query string, args ...any) (pgx.Rows, error) {
	rows, err := d.db.QueryContext(ctx, query, normalizeArgs(args)...)
	if err != nil {
		return nil, fmt.Errorf("%w [%s]", d.normalize(err), query)
	}
	return &sqliteRows{rows: rows, normalize: d.normalize}, nil
}

func (d *sqliteDatabase) clearQueryOnlyIfDirty(ctx context.Context) {
	// Defense-in-depth: if a prior read-only transaction failed to clear
	// PRAGMA query_only on the sole pooled connection, clear it before
	// executing a write statement or starting a write transaction.
	if d.queryOnlyDirty.Load() {
		if _, err := d.db.ExecContext(ctx, `PRAGMA query_only = OFF`); err == nil {
			d.queryOnlyDirty.Store(false)
		}
	}
}

func (d *sqliteDatabase) QueryRow(ctx context.Context, query string, args ...any) pgx.Row {
	d.clearQueryOnlyIfDirty(ctx)
	return &sqliteRow{row: d.db.QueryRowContext(ctx, query, normalizeArgs(args)...), normalize: d.normalize}
}

func (d *sqliteDatabase) Exec(ctx context.Context, query string, args ...any) (pgconn.CommandTag, error) {
	d.clearQueryOnlyIfDirty(ctx)
	result, err := d.db.ExecContext(ctx, query, normalizeArgs(args)...)
	if err != nil {
		return pgconn.CommandTag{}, fmt.Errorf("%w [%s]", d.normalize(err), query)
	}
	affected, _ := result.RowsAffected()
	return pgconn.NewCommandTag(fmt.Sprintf("UPDATE %d", affected)), nil
}

func (d *sqliteDatabase) Begin(ctx context.Context) (pgx.Tx, error) {
	d.clearQueryOnlyIfDirty(ctx)
	// The PostgreSQL implementation used a transaction-local setting. SQLite
	// has no equivalent, so clear the previous value before a new transaction
	// can observe it; Commit and Rollback clear it again.
	_, _ = d.db.ExecContext(ctx, `DELETE FROM app_settings WHERE key='whalerein.session_authority'`)
	tx, err := d.db.BeginTx(ctx, nil)
	if err != nil {
		return nil, d.normalize(err)
	}
	return &sqliteTx{tx: tx, db: d.db, normalize: d.normalize}, nil
}

// BeginRead starts a read-only transaction without the write-path
// session-authority cleanup. modernc.org/sqlite ignores sql.TxOptions.ReadOnly,
// so the transaction sets PRAGMA query_only=ON on its sole connection and
// resets it on Commit/Rollback; Exec is also rejected before reaching SQLite.
// Commit and Rollback skip the write-transaction authority cleanup.
//
// d.db.Conn(ctx) respects caller cancellation/deadlines while waiting for the
// sole pooled connection, while conn.BeginTx uses context.Background() so
// database/sql's awaitDone goroutine cannot roll back and release that
// connection before resetQueryOnly clears PRAGMA query_only = OFF. Callers
// still pass their own ctx to Query/QueryRow so individual queries cancel
// promptly.
func (d *sqliteDatabase) BeginRead(ctx context.Context) (pgx.Tx, error) {
	conn, err := d.db.Conn(ctx)
	if err != nil {
		return nil, d.normalize(err)
	}
	tx, err := conn.BeginTx(context.Background(), &sql.TxOptions{ReadOnly: true})
	if err != nil {
		_ = conn.Close()
		return nil, d.normalize(err)
	}
	if _, err := tx.ExecContext(ctx, `PRAGMA query_only = ON`); err != nil {
		if _, resetErr := tx.ExecContext(context.Background(), `PRAGMA query_only = OFF`); resetErr != nil {
			d.queryOnlyDirty.Store(true)
		}
		_ = tx.Rollback()
		_ = conn.Close()
		return nil, d.normalize(err)
	}
	return &sqliteTx{
		tx:             tx,
		conn:           conn,
		db:             d.db,
		readOnly:       true,
		normalize:      d.normalize,
		queryOnlyDirty: &d.queryOnlyDirty,
	}, nil
}

type sqliteTx struct {
	pgx.Tx
	tx             *sql.Tx
	conn           *sql.Conn
	db             *sql.DB
	readOnly       bool
	normalize      func(error) error
	queryOnlyDirty *atomic.Bool
}

func (t *sqliteTx) norm(err error) error {
	if err == nil {
		return nil
	}
	if t.normalize != nil {
		return t.normalize(err)
	}
	return normalizeSQLiteError(err)
}

func (t *sqliteTx) Query(ctx context.Context, query string, args ...any) (pgx.Rows, error) {
	rows, err := t.tx.QueryContext(ctx, query, normalizeArgs(args)...)
	if err != nil {
		return nil, fmt.Errorf("%w [%s]", t.norm(err), query)
	}
	return &sqliteRows{rows: rows, normalize: t.normalize}, nil
}

func (t *sqliteTx) QueryRow(ctx context.Context, query string, args ...any) pgx.Row {
	return &sqliteRow{row: t.tx.QueryRowContext(ctx, query, normalizeArgs(args)...), normalize: t.normalize}
}

func (t *sqliteTx) Exec(ctx context.Context, query string, args ...any) (pgconn.CommandTag, error) {
	if t.readOnly {
		return pgconn.CommandTag{}, errors.New("store: write attempted in a read-only transaction")
	}
	result, err := t.tx.ExecContext(ctx, query, normalizeArgs(args)...)
	if err != nil {
		return pgconn.CommandTag{}, fmt.Errorf("%w [%s]", t.norm(err), query)
	}
	affected, _ := result.RowsAffected()
	return pgconn.NewCommandTag(fmt.Sprintf("UPDATE %d", affected)), nil
}

func (t *sqliteTx) closeConn() {
	if t.conn != nil {
		_ = t.conn.Close()
		t.conn = nil
	}
}

func (t *sqliteTx) Commit(ctx context.Context) error {
	if t.readOnly {
		defer t.closeConn()
		// Reset while the transaction still owns the sole pooled connection:
		// a writer waiting for the connection must not inherit query_only=ON.
		if err := t.resetQueryOnly(); err != nil {
			_ = t.tx.Rollback()
			return t.norm(err)
		}
		return t.norm(t.tx.Commit())
	}
	err := t.norm(t.tx.Commit())
	t.clearAuthority()
	return err
}

func (t *sqliteTx) Rollback(ctx context.Context) error {
	if t.readOnly {
		defer t.closeConn()
		resetErr := t.resetQueryOnly()
		rollbackErr := t.norm(t.tx.Rollback())
		if resetErr != nil {
			return errors.Join(t.norm(resetErr), rollbackErr)
		}
		return rollbackErr
	}
	err := t.norm(t.tx.Rollback())
	t.clearAuthority()
	return err
}

// resetQueryOnly clears the connection-scoped read-only pragma after the read
// transaction's reads and before it returns the connection to the pool. The
// reset uses a bounded background context so a canceled caller context cannot
// strand the only pooled connection in query_only mode.
func (t *sqliteTx) resetQueryOnly() error {
	if t.readOnly && t.conn == nil {
		// Already committed/rolled back and returned the pinned connection.
		return nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if _, err := t.tx.ExecContext(ctx, `PRAGMA query_only = OFF`); err != nil {
		// The transaction may already have ended. Clear the pinned connection
		// directly (never via t.db while t.conn still holds MaxOpenConns(1)).
		if t.conn != nil {
			if _, resetErr := t.conn.ExecContext(ctx, `PRAGMA query_only = OFF`); resetErr != nil {
				if t.queryOnlyDirty != nil {
					t.queryOnlyDirty.Store(true)
				}
				return fmt.Errorf("reset read-only transaction: %w (transaction: %v)", resetErr, err)
			}
			return nil
		}
		if t.queryOnlyDirty != nil {
			t.queryOnlyDirty.Store(true)
		}
		return fmt.Errorf("reset read-only transaction: %w", err)
	}
	return nil
}

func (t *sqliteTx) clearAuthority() {
	if t.db == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	_, _ = t.db.ExecContext(ctx, `DELETE FROM app_settings WHERE key='whalerein.session_authority'`)
}

type sqliteRow struct {
	row       *sql.Row
	normalize func(error) error
}

func (r *sqliteRow) Scan(dest ...any) error {
	values := make([]any, len(dest))
	pointers := make([]any, len(dest))
	for i := range values {
		pointers[i] = &values[i]
	}
	if err := r.row.Scan(pointers...); err != nil {
		if errors.Is(err, sql.ErrNoRows) {
			return pgx.ErrNoRows
		}
		if r.normalize != nil {
			return r.normalize(err)
		}
		return normalizeSQLiteError(err)
	}
	return assignValues(dest, values)
}

type errorRow struct{ err error }

func (r errorRow) Scan(...any) error { return r.err }

type sqliteRows struct {
	pgx.Rows
	rows      *sql.Rows
	normalize func(error) error
	values    []any
	err       error
}

func (r *sqliteRows) norm(err error) error {
	if err == nil {
		return nil
	}
	if r.normalize != nil {
		return r.normalize(err)
	}
	return normalizeSQLiteError(err)
}

func (r *sqliteRows) Next() bool {
	if r.err != nil {
		return false
	}
	if !r.rows.Next() {
		r.err = r.norm(r.rows.Err())
		return false
	}
	columns, err := r.rows.Columns()
	if err != nil {
		r.err = r.norm(err)
		return false
	}
	values := make([]any, len(columns))
	pointers := make([]any, len(columns))
	for i := range values {
		pointers[i] = &values[i]
	}
	if err := r.rows.Scan(pointers...); err != nil {
		r.err = r.norm(err)
		return false
	}
	r.values = values
	return true
}

func (r *sqliteRows) Scan(dest ...any) error {
	if r.err != nil {
		return r.err
	}
	return assignValues(dest, r.values)
}

func (r *sqliteRows) Err() error {
	if r.err != nil {
		return r.err
	}
	return r.norm(r.rows.Err())
}
func (r *sqliteRows) Close() { _ = r.rows.Close() }

// assignValues converts SQLite's dynamic values into the Go destinations the
// store uses. Timestamps are Unix milliseconds and booleans are 0/1.
func assignValues(dest []any, values []any) error {
	if len(dest) != len(values) {
		return fmt.Errorf("scan: %d columns into %d destinations", len(values), len(dest))
	}
	for i, target := range dest {
		if err := assignValue(target, values[i]); err != nil {
			return fmt.Errorf("scan column %d: %w", i, err)
		}
	}
	return nil
}

func assignValue(target, value any) error {
	switch typed := target.(type) {
	case *any:
		*typed = value
		return nil
	case *string:
		*typed = stringValue(value)
		return nil
	case *[]byte:
		switch raw := value.(type) {
		case []byte:
			*typed = raw
		case string:
			*typed = []byte(raw)
		case nil:
			*typed = nil
		default:
			*typed = []byte(fmt.Sprint(raw))
		}
		return nil
	case *time.Time:
		parsed, ok := timeValue(value)
		if !ok {
			return fmt.Errorf("not a timestamp: %T", value)
		}
		*typed = parsed
		return nil
	case **time.Time:
		if value == nil {
			*typed = nil
			return nil
		}
		parsed, ok := timeValue(value)
		if !ok {
			return fmt.Errorf("not a timestamp: %T", value)
		}
		*typed = &parsed
		return nil
	case *bool:
		*typed = boolValue(value)
		return nil
	case *int:
		*typed = int(intValue(value))
		return nil
	case *int32:
		*typed = int32(intValue(value))
		return nil
	case *int64:
		*typed = intValue(value)
		return nil
	case *uint32:
		*typed = uint32(uintValue(value))
		return nil
	case *uint64:
		*typed = uintValue(value)
		return nil
	case *float64:
		*typed = floatValue(value)
		return nil
	case *float32:
		*typed = float32(floatValue(value))
		return nil
	}
	// Fall back to reflection for aliases and pointer-to-pointer shapes.
	reflection := reflect.ValueOf(target)
	if reflection.Kind() == reflect.Ptr && !reflection.IsNil() {
		element := reflection.Elem()
		if element.Kind() == reflect.Ptr {
			if value == nil {
				element.SetZero()
				return nil
			}
			inner := reflect.New(element.Type().Elem())
			if err := assignValue(inner.Interface(), value); err != nil {
				return err
			}
			element.Set(inner)
			return nil
		}
		switch element.Kind() {
		case reflect.String:
			element.SetString(stringValue(value))
			return nil
		case reflect.Bool:
			element.SetBool(boolValue(value))
			return nil
		case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
			element.SetInt(intValue(value))
			return nil
		case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
			element.SetUint(uintValue(value))
			return nil
		case reflect.Float32, reflect.Float64:
			element.SetFloat(floatValue(value))
			return nil
		case reflect.Slice:
			if element.Type().Elem().Kind() == reflect.Uint8 {
				raw, _ := value.([]byte)
				element.SetBytes(raw)
				return nil
			}
		}
	}
	return fmt.Errorf("unsupported scan destination %T", target)
}

func stringValue(value any) string {
	switch raw := value.(type) {
	case nil:
		return ""
	case string:
		return raw
	case []byte:
		return string(raw)
	default:
		return fmt.Sprint(raw)
	}
}

func intValue(value any) int64 {
	switch raw := value.(type) {
	case int64:
		return raw
	case int:
		return int64(raw)
	case int32:
		return int64(raw)
	case uint64:
		return int64(raw)
	case float64:
		return int64(raw)
	case bool:
		if raw {
			return 1
		}
		return 0
	case string:
		parsed, _ := strconv.ParseInt(raw, 10, 64)
		return parsed
	case nil:
		return 0
	default:
		return 0
	}
}

func uintValue(value any) uint64 {
	number := intValue(value)
	if number < 0 {
		return uint64(0)
	}
	return uint64(number)
}

func floatValue(value any) float64 {
	switch raw := value.(type) {
	case float64:
		return raw
	case int64:
		return float64(raw)
	case string:
		parsed, _ := strconv.ParseFloat(raw, 64)
		return parsed
	case nil:
		return 0
	default:
		return float64(intValue(raw))
	}
}

func boolValue(value any) bool {
	switch raw := value.(type) {
	case bool:
		return raw
	case int64:
		return raw != 0
	case int:
		return raw != 0
	case string:
		return raw == "1" || strings.EqualFold(raw, "true")
	case []byte:
		return string(raw) == "1" || strings.EqualFold(string(raw), "true")
	default:
		return false
	}
}

func timeValue(value any) (time.Time, bool) {
	switch raw := value.(type) {
	case time.Time:
		return raw.UTC(), true
	case int64:
		return time.UnixMilli(raw).UTC(), true
	case int:
		return time.UnixMilli(int64(raw)).UTC(), true
	case float64:
		return time.UnixMilli(int64(raw)).UTC(), true
	case []byte:
		return parseTimeString(string(raw))
	case string:
		return parseTimeString(raw)
	case nil:
		return time.Time{}, false
	default:
		return time.Time{}, false
	}
}

func parseTimeString(raw string) (time.Time, bool) {
	if raw == "" {
		return time.Time{}, false
	}
	if millis, err := strconv.ParseInt(raw, 10, 64); err == nil {
		return time.UnixMilli(millis).UTC(), true
	}
	for _, layout := range []string{time.RFC3339Nano, "2006-01-02 15:04:05.999999999-07:00", "2006-01-02 15:04:05"} {
		if parsed, err := time.Parse(layout, raw); err == nil {
			return parsed.UTC(), true
		}
	}
	return time.Time{}, false
}

func normalizeSQLiteError(err error) error {
	if err == nil {
		return nil
	}
	message := strings.ToLower(err.Error())
	switch {
	case strings.Contains(message, "database is locked"), strings.Contains(message, "database table is locked"),
		strings.Contains(message, "busy"):
		return fmt.Errorf("%w: %v", ErrUnavailable, err)
	case strings.Contains(message, "database or disk is full"), strings.Contains(message, "disk i/o error"):
		return fmt.Errorf("%w: %v", ErrStorageFull, err)
	case strings.Contains(message, "database disk image is malformed"), strings.Contains(message, "file is not a database"):
		return fmt.Errorf("%w: %v", ErrCorrupt, err)
	case strings.Contains(message, "unique constraint failed"), strings.Contains(message, "constraint failed"):
		return fmt.Errorf("%w: %v", ErrConflict, err)
	}
	return err
}

// ErrUnavailable reports a retryable local storage outage. A caller must never
// turn it into a successful durable receipt.
var ErrUnavailable = errors.New("storage unavailable")

// ErrStorageFull reports a retryable disk-full condition.
var ErrStorageFull = errors.New("storage full")

// ErrCorrupt reports an unreadable local database.
var ErrCorrupt = errors.New("storage corrupt")

func normalizeArgs(args []any) []any {
	values := make([]any, len(args))
	for i, arg := range args {
		values[i] = normalizeArg(arg)
	}
	return values
}

func normalizeArg(value any) any {
	switch typed := value.(type) {
	case time.Duration:
		return typed.Milliseconds()
	case time.Time:
		return typed.UnixMilli()
	case *time.Time:
		if typed == nil {
			return nil
		}
		return typed.UnixMilli()
	case bool:
		if typed {
			return int64(1)
		}
		return int64(0)
	case uint64:
		if typed > math.MaxInt64 {
			return int64(math.MaxInt64)
		}
		return int64(typed)
	case uint32:
		return int64(typed)
	case float32:
		return float64(typed)
	case []any:
		normalized := make([]any, len(typed))
		for i, item := range typed {
			normalized[i] = normalizeArg(item)
		}
		return normalized
	case []string:
		normalized := make([]any, len(typed))
		for i, item := range typed {
			normalized[i] = item
		}
		return normalized
	default:
		return value
	}
}

//go:embed migrations_sqlite/*.sql
var sqliteMigrationFS embed.FS

// MigrateSQLite applies the node-local schema and its checksummed ledger. Each
// migration runs in one SQLite transaction together with its schema_migrations
// row, so a crash or statement failure can never leave the schema ahead of the
// ledger or a multi-statement migration partially applied. Released migrations
// that an older node may have applied partially before recording the ledger
// are completed idempotently by their legacy repair entry.
func (s *Store) MigrateSQLite(ctx context.Context) error {
	if s == nil || !s.sqlite {
		return errors.New("store: SQLite migration requires node-local storage")
	}
	if s == nil || s.db == nil {
		return errors.New("store: no database")
	}
	if _, err := s.db.Exec(ctx, `CREATE TABLE IF NOT EXISTS schema_migrations (
		name TEXT PRIMARY KEY, checksum BLOB NOT NULL, applied_at INTEGER NOT NULL DEFAULT (unixepoch()*1000))`); err != nil {
		return fmt.Errorf("create migration ledger: %w", err)
	}
	entries, err := sqliteMigrationFS.ReadDir("migrations_sqlite")
	if err != nil {
		return fmt.Errorf("read migrations: %w", err)
	}
	// Refuse a database that a newer Access binary migrated in place: an older
	// binary cannot know the schema changes or checksums of migrations it does
	// not embed, so starting would run old code against a newer schema.
	known := make(map[string]bool, len(entries))
	for _, entry := range entries {
		if !entry.IsDir() && strings.HasSuffix(entry.Name(), ".sql") {
			known[entry.Name()] = true
		}
	}
	appliedRows, err := s.db.Query(ctx, `SELECT name FROM schema_migrations ORDER BY name`)
	if err != nil {
		return fmt.Errorf("list applied migrations: %w", err)
	}
	var unknown []string
	for appliedRows.Next() {
		var name string
		if err := appliedRows.Scan(&name); err != nil {
			appliedRows.Close()
			return fmt.Errorf("scan applied migration: %w", err)
		}
		if !known[name] {
			unknown = append(unknown, name)
		}
	}
	appliedRows.Close()
	if err := appliedRows.Err(); err != nil {
		return fmt.Errorf("list applied migrations: %w", err)
	}
	if len(unknown) > 0 {
		return fmt.Errorf("database has unknown newer migration %s: upgrade Access or rebuild the node database; see docs/deploy.md",
			strings.Join(unknown, ", "))
	}
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasSuffix(entry.Name(), ".sql") {
			continue
		}
		raw, err := sqliteMigrationFS.ReadFile("migrations_sqlite/" + entry.Name())
		if err != nil {
			return fmt.Errorf("read migration %s: %w", entry.Name(), err)
		}
		checksum := sha256.Sum256(raw)
		var applied []byte
		err = s.db.QueryRow(ctx, `SELECT checksum FROM schema_migrations WHERE name=?1`, entry.Name()).Scan(&applied)
		if err == nil {
			if !bytes.Equal(applied, checksum[:]) {
				return fmt.Errorf("migration checksum changed for %s: the pre-cutover node database must be rebuilt; see docs/deploy.md", entry.Name())
			}
			continue
		}
		if !errors.Is(err, pgx.ErrNoRows) {
			return err
		}
		if err := s.applySQLiteMigration(ctx, entry.Name(), string(raw), checksum[:]); err != nil {
			return err
		}
	}
	return nil
}

// applySQLiteMigration applies one migration and records its ledger row in the
// same transaction. A failure at any statement or at the ledger insert rolls
// the migration back, so a restart replays it from the previous clean state.
func (s *Store) applySQLiteMigration(ctx context.Context, name, raw string, checksum []byte) error {
	// Only the baseline schema carries a connection PRAGMA preamble, and SQLite
	// forbids changing synchronous inside a transaction. Open's DSN already
	// applies the same settings, so run the preamble first and keep the file
	// bytes (and therefore the checksum) unchanged.
	pragmas, body := splitMigrationPreamble(raw)
	if pragmas != "" {
		if _, err := s.db.Exec(ctx, pragmas); err != nil {
			return fmt.Errorf("apply migration %s pragmas: %w", name, err)
		}
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin migration %s: %w", name, err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	repaired, err := applyLegacyPartialSQLiteMigration(ctx, tx, name, body)
	if err != nil {
		return fmt.Errorf("repair legacy migration %s: %w", name, err)
	}
	if !repaired {
		if _, err := tx.Exec(ctx, body); err != nil {
			return fmt.Errorf("apply migration %s: %w", name, err)
		}
	}
	if err := recordSQLiteMigration(ctx, tx, name, checksum); err != nil {
		return err
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit migration %s: %w", name, err)
	}
	return nil
}

func recordSQLiteMigration(ctx context.Context, tx pgx.Tx, name string, checksum []byte) error {
	if _, err := tx.Exec(ctx,
		`INSERT INTO schema_migrations(name,checksum) VALUES (?1,?2)`, name, checksum); err != nil {
		return fmt.Errorf("record migration %s: %w", name, err)
	}
	return nil
}

// splitMigrationPreamble separates leading connection PRAGMAs from the
// transactional SQL body of one migration. Pragmas are executed before Begin;
// everything else (including all schema objects) stays inside the transaction.
func splitMigrationPreamble(raw string) (pragmas, body string) {
	rest := raw
	for {
		trimmed := strings.TrimLeft(rest, " \t\r\n")
		for strings.HasPrefix(trimmed, "--") {
			newline := strings.IndexByte(trimmed, '\n')
			if newline < 0 {
				return pragmas, ""
			}
			trimmed = strings.TrimLeft(trimmed[newline+1:], " \t\r\n")
		}
		if !startsWithPragma(trimmed) {
			return pragmas, rest
		}
		end := strings.IndexByte(trimmed, ';')
		if end < 0 {
			return pragmas, rest
		}
		pragmas += trimmed[:end+1] + "\n"
		rest = trimmed[end+1:]
	}
}

func startsWithPragma(sql string) bool {
	const keyword = "PRAGMA"
	if len(sql) <= len(keyword) || !strings.EqualFold(sql[:len(keyword)], keyword) {
		return false
	}
	switch sql[len(keyword)] {
	case ' ', '\t', '\r', '\n':
		return true
	default:
		return false
	}
}

var _ database = (*sqliteDatabase)(nil)

// Snapshot writes a consistent node-local copy for a Standalone operator. The
// caller must stop Access first; VACUUM INTO is the consistent-copy primitive
// and never mutates the live database.
func (s *Store) Snapshot(ctx context.Context, destination string) error {
	if s == nil || !s.sqlite {
		return errors.New("snapshot is only available for node-local SQLite storage")
	}
	if strings.TrimSpace(destination) == "" {
		return errors.New("snapshot destination is required")
	}
	if _, err := s.db.Exec(ctx, `VACUUM INTO ?1`, destination); err != nil {
		return fmt.Errorf("snapshot database: %w", err)
	}
	return nil
}

// NextNodeSequence returns the next durable Central report sequence. It lives
// with the node's SQLite state so a normal process restart continues above the
// previous sequence instead of appearing stale. A replacement disk starts at
// one and must register a fresh incarnation.
func (s *Store) NextNodeSequence(ctx context.Context) (uint64, error) {
	return s.nextNodeSequence(ctx, 0)
}

// NextNodeSequenceAt returns the next durable Central report sequence and
// keeps it at or above the supplied wall-clock floor. The floor lets an
// upgraded node continue above wall-clock sequences sent by an older process
// while still surviving a restart with a backdated clock.
func (s *Store) NextNodeSequenceAt(ctx context.Context, at time.Time) (uint64, error) {
	var floor int64
	if at.UnixMilli() > 0 {
		floor = at.UnixMilli()
	}
	return s.nextNodeSequence(ctx, floor)
}

func (s *Store) nextNodeSequence(ctx context.Context, floor int64) (uint64, error) {
	if s == nil || s.db == nil {
		return 0, errors.New("store: no database")
	}
	if floor < 0 {
		floor = 0
	}
	var sequence int64
	err := s.db.QueryRow(ctx, `INSERT INTO app_settings(key,value) VALUES ('control.sequence', CASE WHEN ?1 > 1 THEN ?1 ELSE 1 END)
		ON CONFLICT(key) DO UPDATE SET value = CASE
			WHEN CAST(app_settings.value AS INTEGER) + 1 > ?1 THEN CAST(app_settings.value AS INTEGER) + 1
			ELSE ?1
		END
		RETURNING CAST(value AS INTEGER)`, floor).Scan(&sequence)
	if err != nil {
		return 0, fmt.Errorf("next node sequence: %w", err)
	}
	if sequence < 1 {
		return 0, errors.New("next node sequence: invalid sequence")
	}
	return uint64(sequence), nil
}

// BusyErrors reports retryable SQLite contention observed by this store.
func (s *Store) BusyErrors() uint64 {
	if s == nil {
		return 0
	}
	return s.busy.Load()
}
