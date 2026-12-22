// Package store owns the node-local WhaleRein Access schema and SQL.
//
// Versioned migrations own local workspace bindings, devices, grants, pairing
// operations and requests. Authorization is derived from the live grants rows; no other
// package keeps an in-memory authorization or request copy.
package store

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync/atomic"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// ErrNotFound is returned when a row does not exist.
var ErrNotFound = errors.New("not found")

// ErrConflict is returned for a uniqueness conflict that is not an idempotent
// command replay.
var ErrConflict = errors.New("conflict")

// ErrInvalidHostDirectory is returned when Host display metadata exceeds its
// wire bound or contains control characters.
var ErrInvalidHostDirectory = errors.New("invalid host directory")

// ErrPairingFenced proves an unfinished pairing intent cannot commit.
var ErrPairingFenced = errors.New("pairing intent invalidated")

// ErrMissingGrantStamp proves a newly admitted encrypted request did not bind
// the active grant revisions. The row must not be stored without one.
var ErrMissingGrantStamp = errors.New("missing grant stamp")

// Pairing deadlines are distinguished so callers do not confuse expiration
// with a consumed invitation or a proven revocation fence.
var ErrPairingInvitationExpired = errors.New("pairing invitation expired")
var ErrPairingIntentExpired = errors.New("pairing intent expired")

// CleanupBatchSize bounds every retention statement. Cleanup repeats batches
// until one comes back short, so a long pause drains as fast as the database
// allows without one unbounded delete or update.
const CleanupBatchSize = 2000

// database is the storage seam used by the SQLite adapter and the historical
// PostgreSQL fixture. Unit tests can supply a scripted implementation.
type database interface {
	Ping(context.Context) error
	Close()
	Query(context.Context, string, ...any) (pgx.Rows, error)
	QueryRow(context.Context, string, ...any) pgx.Row
	Exec(context.Context, string, ...any) (pgconn.CommandTag, error)
	Begin(context.Context) (pgx.Tx, error)
	// BeginRead starts a read-only transaction that must not run write-path
	// session-authority cleanup or accept writes. SQLite enforces this with
	// PRAGMA query_only for the transaction duration; the wrapper resets it
	// on Commit/Rollback.
	BeginRead(context.Context) (pgx.Tx, error)
}

// Store is the node-local state store. It is safe for concurrent use. Legacy
// PostgreSQL fixtures can also supply separate data and control pools.
type Store struct {
	db      database
	control database
	sqlite  bool
	busy    atomic.Uint64
}

// newStore binds a storage seam. Tests use it to install a scripted database.
func newStore(db database) *Store { return &Store{db: db} }

// NewWithPool returns an empty store for unit tests that inject a stub opener.
func NewWithPool(_ any) *Store { return &Store{} }

// Migrate applies the embedded SQLite schema migrations.
func (s *Store) Migrate(ctx context.Context) error {
	return s.MigrateSQLite(ctx)
}

// unavailableRow reports that no database seam is configured. Operations keep
// their validation-before-database behavior and fail closed instead of panicking.
type unavailableRow struct{ err error }

func (r unavailableRow) Scan(...any) error { return r.err }

// The helpers below defer seam access until an operation has validated its
// inputs. They keep a zero Store failing closed rather than panicking.
func (s *Store) poolBegin(ctx context.Context) (pgx.Tx, error) {
	if s == nil || s.db == nil {
		return nil, errors.New("store: no database pool")
	}
	return s.db.Begin(ctx)
}

func (s *Store) poolReadBegin(ctx context.Context) (pgx.Tx, error) {
	if s == nil || s.db == nil {
		return nil, errors.New("store: no database pool")
	}
	return s.db.BeginRead(ctx)
}

func (s *Store) poolQuery(ctx context.Context, sql string, args ...any) (pgx.Rows, error) {
	if s == nil || s.db == nil {
		return nil, errors.New("store: no database pool")
	}
	return s.db.Query(ctx, sql, args...)
}

func (s *Store) poolQueryRow(ctx context.Context, sql string, args ...any) pgx.Row {
	if s == nil || s.db == nil {
		return unavailableRow{err: errors.New("store: no database pool")}
	}
	return s.db.QueryRow(ctx, sql, args...)
}

// Control returns a view backed by the reserved control pool. A store built
// by NewWithPool has no separate control pool and returns itself.
func (s *Store) Control() *Store {
	if s == nil || s.control == nil {
		return s
	}
	return &Store{db: s.control, sqlite: s.sqlite}
}

// Close releases both connection pools.
func (s *Store) Close() {
	if s == nil {
		return
	}
	if s.db != nil {
		s.db.Close()
	}
	if s.control != nil && s.control != s.db {
		s.control.Close()
	}
}

// Ping verifies that the database accepts queries.
func (s *Store) Ping(ctx context.Context) error {
	if s == nil || s.db == nil {
		return errors.New("store: no database pool")
	}
	if err := s.db.Ping(ctx); err != nil {
		return fmt.Errorf("ping database: %w", err)
	}
	return nil
}

// Host is one registered host.
type Host struct {
	HostID                  string
	Fingerprint             string
	ProtocolVersion         uint32
	CreatedAt               time.Time
	UpdatedAt               time.Time
	DisplayName             string
	AgentCount              uint32
	ConnectedClients        uint32
	SummaryReceivedAtUnixMs int64
}

// HostDirectory is the Host-owned display metadata returned by a pre-pair
// directory read. It never carries authority, routing, account or credential
// state.
type HostDirectory struct {
	HostID      string
	DisplayName string
	OSFamily    string
}

// Device is one registered device.
type Device struct {
	DeviceID             string
	PublicKeyFingerprint string
	AuthHash             []byte
	CreatedAt            time.Time
	UpdatedAt            time.Time
}

// PairingToken is a one-time invitation. Only the hash is stored.
type PairingToken struct {
	TokenHash     []byte
	HostID        string
	ExpiresAt     time.Time
	UsedAt        *time.Time
	FailureCount  int
	LastFailureAt *time.Time
	CreatedAt     time.Time
	UpdatedAt     time.Time
}

// ForwardState tracks the WebSocket publish lifecycle of a request row.
type ForwardState string

// Forward states stored in requests.forward_state.
const (
	ForwardNone      ForwardState = "none"
	ForwardPending   ForwardState = "pending"
	ForwardPublished ForwardState = "published"
)

// ClientLeaseState is the monotonic exact-request liveness state. Only a live
// row may renew; expired and closed rows never return to live.
type ClientLeaseState string

// Client lease states stored in requests.client_lease_state.
const (
	ClientLeaseLive    ClientLeaseState = "live"
	ClientLeaseExpired ClientLeaseState = "expired"
	ClientLeaseClosed  ClientLeaseState = "closed"
)

// GrantStamp is the durable grant revision bound to a request at submission.
// New rows write all revision values together; a partially written stamp
// cannot be interpreted as current authority. Rows created before the
// enrollment-generation migration carry enrollment generation zero.
type GrantStamp struct {
	GrantGeneration            uint64
	RevocationGeneration       uint64
	DeviceRevocationGeneration uint64
	// EnrollmentGeneration is the managed Host enrollment captured with the
	// grant at admission. Zero is the Standalone generation and the value
	// retained for rows created before the enrollment-generation migration.
	EnrollmentGeneration uint64
	// ResultLimitBytes is the validated raw ciphertext allowance for this
	// request. The encoded HTTPS bound is derived when forwarding.
	ResultLimitBytes int64
}

// RequestEnrollmentCurrent reports whether a durable request's recorded
// enrollment generation still matches the current authority generation. A zero
// recorded value is a Standalone row or a legacy row admitted before migration
// 003 recorded the generation; it matches only the Standalone generation or the
// initial managed enrollment. Any superseding managed enrollment fences it,
// mirroring the payload enrollment-legacy rule.
func RequestEnrollmentCurrent(recorded, current uint64) bool {
	if recorded == 0 {
		return current <= 1
	}
	return recorded == current
}

// Request is the Access-side state copy for one HostRequest.
type Request struct {
	DeviceSessionID        string
	RequestID              string
	HostID                 string
	DeviceID               string
	CommandID              string
	PayloadDigest          []byte
	Kind                   whalereinv1.RequestKind
	ProtocolVersion        uint32
	ClientTransportVersion uint32
	// RelayVersion is the coordinated relay epoch admitted with the row. A
	// historical row carries zero and is never admitted again.
	RelayVersion uint32
	Status       whalereinv1.OnlineStatus
	// RequestBody is the inline representation. BodyReference is the
	// serialized opaque PayloadReference for a referenced representation.
	// Exactly one is used for QUERY/COMMAND; Access never inspects ciphertext.
	RequestBody   []byte
	BodyReference []byte
	ResultBody    []byte
	// ResultReference is the serialized opaque PayloadReference recorded with
	// the outcome. It is returned only while the object is readable.
	ResultReference []byte
	ErrorCode       whalereinv1.ErrorCode
	ErrorMessage    string
	ChannelID       string
	TraceID         string
	ExpiresAt       time.Time
	ForwardState    ForwardState
	ForwardAfter    time.Time
	ForwardAttempts int
	PublishedOnce   bool
	CreatedAt       time.Time
	UpdatedAt       time.Time
	// Stamp is nil for rows retained from before migration 019 and for
	// Access-authored control rows that never carried device grant metadata.
	Stamp *GrantStamp
	// ClientLeaseUntil is the HTTP liveness deadline. NULL means a historical
	// row whose liveness was never recorded; it is never treated as elapsed.
	ClientLeaseUntil *time.Time
	ClientLeaseState ClientLeaseState
	// Durable notice intent. The transaction that applies the status change
	// writes these fields; the notice worker publishes and records success.
	NoticePending     bool
	NoticeAttempts    int
	NoticeNextAttempt *time.Time
	NoticePublishedAt *time.Time
	NoticeStatus      whalereinv1.OnlineStatus
	NoticeUpdatedAt   *time.Time
}

// CreateOutcome reports the result of inserting or deduplicating a request.
type CreateOutcome struct {
	Request        Request
	Created        bool
	DigestMismatch bool
}

// HostResultUpdate is a validated host result targeting one request row.
type HostResultUpdate struct {
	RequestID          string
	HostID             string
	DeviceID           string
	Status             whalereinv1.OnlineStatus
	TransportPreflight bool
	ResultBody         []byte
	ResultReference    []byte
	ErrorCode          whalereinv1.ErrorCode
	ErrorMessage       string
	ChannelID          string
	At                 time.Time
}

// Revocation is one pending revocation row.
type Revocation struct {
	HostID          string
	GrantGeneration uint64
	DeviceID        string
	RevokedAt       time.Time
}

var requestInsertColumns = `request_id, host_id, device_id, command_id, payload_digest, kind,
	protocol_version, status, request_body, result_body, error_code, error_message,
	channel_id, trace_id, expires_at, forward_state, forward_after, forward_attempts,
	published_once, created_at, updated_at, client_transport_version,
	client_lease_until, client_lease_state,
	grant_generation, revocation_generation, device_revocation_generation, result_limit_bytes,
	relay_version, body_reference, result_reference,
	notice_pending, notice_attempts, notice_next_attempt, notice_published_at,
	notice_status, notice_updated_at, enrollment_generation`

var requestColumns = requestInsertColumns + `, device_session_id`

// requestScan holds the temporary wire-typed columns while a request row is
// scanned, so callers can append release-decision columns to the same scan.
type requestScan struct {
	req                        Request
	kind                       int32
	status                     string
	errorCode                  int32
	forwardState               string
	clientLeaseState           string
	grantGeneration            *int64
	revocationGeneration       *int64
	deviceRevocationGeneration *int64
	resultLimitBytes           *int64
	enrollmentGeneration       *int64
	relayVersion               int32
	noticeStatus               string
	noticeUpdatedAt            *time.Time
	deviceSessionID            *string
}

func (s *requestScan) targets() []any {
	return []any{
		&s.req.RequestID,
		&s.req.HostID,
		&s.req.DeviceID,
		&s.req.CommandID,
		&s.req.PayloadDigest,
		&s.kind,
		&s.req.ProtocolVersion,
		&s.status,
		&s.req.RequestBody,
		&s.req.ResultBody,
		&s.errorCode,
		&s.req.ErrorMessage,
		&s.req.ChannelID,
		&s.req.TraceID,
		&s.req.ExpiresAt,
		&s.forwardState,
		&s.req.ForwardAfter,
		&s.req.ForwardAttempts,
		&s.req.PublishedOnce,
		&s.req.CreatedAt,
		&s.req.UpdatedAt,
		&s.req.ClientTransportVersion,
		&s.req.ClientLeaseUntil,
		&s.clientLeaseState,
		&s.grantGeneration,
		&s.revocationGeneration,
		&s.deviceRevocationGeneration,
		&s.resultLimitBytes,
		&s.relayVersion,
		&s.req.BodyReference,
		&s.req.ResultReference,
		&s.req.NoticePending,
		&s.req.NoticeAttempts,
		&s.req.NoticeNextAttempt,
		&s.req.NoticePublishedAt,
		&s.noticeStatus,
		&s.noticeUpdatedAt,
		&s.enrollmentGeneration,
		&s.deviceSessionID,
	}
}

func (s *requestScan) finish() Request {
	req := s.req
	if s.deviceSessionID != nil {
		req.DeviceSessionID = *s.deviceSessionID
	}
	req.Kind = whalereinv1.RequestKind(s.kind)
	req.Status = parseStatus(s.status)
	req.ErrorCode = whalereinv1.ErrorCode(s.errorCode)
	req.ForwardState = ForwardState(s.forwardState)
	req.ClientLeaseState = ClientLeaseState(s.clientLeaseState)
	req.RelayVersion = uint32(s.relayVersion)
	req.NoticeStatus = parseStatus(s.noticeStatus)
	req.NoticeUpdatedAt = s.noticeUpdatedAt
	if s.grantGeneration != nil && s.revocationGeneration != nil && s.deviceRevocationGeneration != nil && s.resultLimitBytes != nil {
		stamp := &GrantStamp{
			GrantGeneration:            uint64(*s.grantGeneration),
			RevocationGeneration:       uint64(*s.revocationGeneration),
			DeviceRevocationGeneration: uint64(*s.deviceRevocationGeneration),
			ResultLimitBytes:           *s.resultLimitBytes,
		}
		if s.enrollmentGeneration != nil {
			stamp.EnrollmentGeneration = uint64(*s.enrollmentGeneration)
		}
		req.Stamp = stamp
	}
	return req
}

func scanRequest(row interface{ Scan(...any) error }) (Request, error) {
	var target requestScan
	if err := row.Scan(target.targets()...); err != nil {
		return Request{}, err
	}
	return target.finish(), nil
}

func parseStatus(value string) whalereinv1.OnlineStatus {
	number, ok := whalereinv1.OnlineStatus_value[value]
	if !ok {
		return whalereinv1.OnlineStatus_online_status_unspecified
	}
	return whalereinv1.OnlineStatus(number)
}

// validStatus reports whether value is one of the seven wire statuses.
func validStatus(value whalereinv1.OnlineStatus) bool {
	switch value {
	case whalereinv1.OnlineStatus_received,
		whalereinv1.OnlineStatus_host_offline,
		whalereinv1.OnlineStatus_rejected,
		whalereinv1.OnlineStatus_host_accepted,
		whalereinv1.OnlineStatus_succeeded,
		whalereinv1.OnlineStatus_failed,
		whalereinv1.OnlineStatus_unknown:
		return true
	default:
		return false
	}
}

// ValidStatus reports whether value is a storable online status.
func ValidStatus(value whalereinv1.OnlineStatus) bool { return validStatus(value) }

// StatusName returns the proto value name used on the wire.
func StatusName(value whalereinv1.OnlineStatus) string {
	if !validStatus(value) {
		return "online_status_unspecified"
	}
	return whalereinv1.OnlineStatus_name[int32(value)]
}

func isUniqueViolation(err error) bool {
	if err == nil {
		return false
	}
	var pgErr *pgconn.PgError
	if errors.As(err, &pgErr) {
		return pgErr.Code == "23505"
	}
	// SQLite has no pgconn error type. normalizeSQLiteError folds constraint
	// failures into ErrConflict while retaining the driver message; recognize
	// the unique-constraint spelling so callers still distinguish a duplicate
	// key from other conflicts, whether or not the error was normalized first.
	return strings.Contains(strings.ToLower(err.Error()), "unique constraint failed")
}

func wrapRequestScan(err error) error {
	if errors.Is(err, pgx.ErrNoRows) {
		return ErrNotFound
	}
	return err
}
