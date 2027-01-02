package store

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"math"
	"strings"
	"time"

	"github.com/jackc/pgx/v5"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

var requestColumnsR = prefixColumns(requestColumns, "r.")

// sessionFallbackRequestStampSQL matches the grant-stamp shape recorded when a
// request was admitted through the managed App-session fallback (no local grant
// row): grant generation 1 with zeroed revocation generations.
const sessionFallbackRequestStampSQL = `r.grant_generation = 1 AND r.revocation_generation = 0 AND r.device_revocation_generation = 0`

func prefixColumns(columns, prefix string) string {
	parts := strings.Split(columns, ",")
	for i := range parts {
		parts[i] = prefix + strings.TrimSpace(parts[i])
	}
	return strings.Join(parts, ", ")
}

// CreateRequest inserts a request row or returns the existing row for the same
// (host, device, command_id). A different digest is reported without writing.
func (s *Store) CreateRequest(ctx context.Context, req Request) (CreateOutcome, error) {
	if req.DeviceSessionID == "" {
		return createRequest(ctx, s.poolQueryRow, req)
	}
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return CreateOutcome{}, err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if err := lockActiveDeviceSession(ctx, tx, req.DeviceSessionID, req.DeviceID, "", servingDeviceSessionAuthority(ctx)); err != nil {
		return CreateOutcome{}, err
	}
	outcome, err := createRequest(ctx, tx.QueryRow, req)
	if err != nil {
		return CreateOutcome{}, err
	}
	if outcome.Created {
		if _, err := tx.Exec(ctx, `UPDATE requests SET device_session_id=?2,
				device_session_authority=(SELECT authority_revision FROM device_sessions WHERE session_id=?2)
				WHERE request_id=?1`,
			req.RequestID, req.DeviceSessionID); err != nil {
			return CreateOutcome{}, err
		}
		outcome.Request.DeviceSessionID = req.DeviceSessionID
	}
	if err := tx.Commit(ctx); err != nil {
		return CreateOutcome{}, err
	}
	return outcome, nil
}

func createRequest(ctx context.Context, queryRow func(context.Context, string, ...any) pgx.Row, req Request) (CreateOutcome, error) {
	if req.ClientTransportVersion != 0 && req.ClientTransportVersion != 2 {
		return CreateOutcome{}, errors.New("invalid receiver transport capability")
	}
	if !validStatus(req.Status) {
		return CreateOutcome{}, fmt.Errorf("create request: invalid status %q", req.Status)
	}
	if req.ForwardState == "" {
		req.ForwardState = ForwardPending
	}
	switch req.ForwardState {
	case ForwardNone, ForwardPending, ForwardPublished:
	default:
		return CreateOutcome{}, fmt.Errorf("create request: invalid forward state %q", req.ForwardState)
	}
	if req.CreatedAt.IsZero() {
		req.CreatedAt = time.Now().UTC()
	}
	if req.UpdatedAt.IsZero() {
		req.UpdatedAt = req.CreatedAt
	}
	if req.ForwardAfter.IsZero() {
		req.ForwardAfter = req.CreatedAt
	}
	if req.PayloadDigest == nil {
		req.PayloadDigest = []byte{}
	}
	if req.RequestBody == nil {
		req.RequestBody = []byte{}
	}
	if req.ResultBody == nil {
		req.ResultBody = []byte{}
	}
	if req.BodyReference == nil {
		req.BodyReference = []byte{}
	}
	if req.ResultReference == nil {
		req.ResultReference = []byte{}
	}
	if req.ClientLeaseState == "" {
		req.ClientLeaseState = ClientLeaseLive
	}
	switch req.ClientLeaseState {
	case ClientLeaseLive, ClientLeaseExpired, ClientLeaseClosed:
	default:
		return CreateOutcome{}, fmt.Errorf("create request: invalid client lease state %q", req.ClientLeaseState)
	}
	if err := validateGrantStamp(req); err != nil {
		return CreateOutcome{}, err
	}

	args := []any{
		req.RequestID,
		req.HostID,
		req.DeviceID,
		req.CommandID,
		req.PayloadDigest,
		int32(req.Kind),
		int32(req.ProtocolVersion),
		StatusName(req.Status),
		req.RequestBody,
		req.ResultBody,
		int32(req.ErrorCode),
		req.ErrorMessage,
		req.ChannelID,
		req.TraceID,
		req.ExpiresAt,
		string(req.ForwardState),
		req.ForwardAfter,
		req.ForwardAttempts,
		req.PublishedOnce,
		req.CreatedAt,
		req.UpdatedAt,
		int32(req.ClientTransportVersion),
		req.ClientLeaseUntil,
		string(req.ClientLeaseState),
		stampGrantGeneration(req),
		stampRevocationGeneration(req),
		stampDeviceRevocationGeneration(req),
		stampResultLimitBytes(req),
		int32(req.RelayVersion),
		req.BodyReference,
		req.ResultReference,
		req.NoticePending,
		req.NoticeAttempts,
		req.NoticeNextAttempt,
		req.NoticePublishedAt,
		noticeStatusName(req.NoticeStatus),
		req.NoticeUpdatedAt,
		stampEnrollmentGeneration(req),
	}

	if req.CommandID != "" {
		insertSQL := `
			INSERT INTO requests (` + requestInsertColumns + `,forward_provenance_known)
			VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,true)
			ON CONFLICT (host_id, device_id, command_id) WHERE command_id <> '' DO NOTHING
			RETURNING ` + requestColumns
		row := queryRow(ctx, insertSQL, args...)
		inserted, err := scanRequest(row)
		switch {
		case err == nil:
			return CreateOutcome{Request: inserted, Created: true}, nil
		case errors.Is(err, pgx.ErrNoRows):
			existing, err := requestByCommand(ctx, queryRow, req.HostID, req.DeviceID, req.CommandID)
			if err != nil {
				return CreateOutcome{}, err
			}
			if !bytes.Equal(existing.PayloadDigest, req.PayloadDigest) {
				return CreateOutcome{Request: existing, DigestMismatch: true}, nil
			}
			return CreateOutcome{Request: existing}, nil
		case isUniqueViolation(err):
			return CreateOutcome{}, fmt.Errorf("create request: %w", ErrConflict)
		default:
			return CreateOutcome{}, fmt.Errorf("create request: %w", err)
		}
	}

	insertSQL := `
		INSERT INTO requests (` + requestInsertColumns + `,forward_provenance_known)
		VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,true)
		RETURNING ` + requestColumns
	row := queryRow(ctx, insertSQL, args...)
	inserted, err := scanRequest(row)
	if err != nil {
		if isUniqueViolation(err) {
			return CreateOutcome{}, fmt.Errorf("create request: %w", ErrConflict)
		}
		return CreateOutcome{}, fmt.Errorf("create request: %w", err)
	}
	return CreateOutcome{Request: inserted, Created: true}, nil
}

// validateGrantStamp requires a complete stamp for newly admitted encrypted
// requests. Handshake and Access-authored control kinds keep their historical
// no-stamp shape; retained rows are never created through this path.
func validateGrantStamp(req Request) error {
	needsStamp := req.Kind == whalereinv1.RequestKind_REQUEST_KIND_QUERY ||
		req.Kind == whalereinv1.RequestKind_REQUEST_KIND_COMMAND
	stamp := req.Stamp
	if stamp == nil {
		if needsStamp {
			return ErrMissingGrantStamp
		}
		return nil
	}
	if stamp.ResultLimitBytes < 0 {
		return fmt.Errorf("%w: invalid result bound", ErrMissingGrantStamp)
	}
	if stamp.GrantGeneration > math.MaxInt64 || stamp.RevocationGeneration > math.MaxInt64 ||
		stamp.DeviceRevocationGeneration > math.MaxInt64 || stamp.EnrollmentGeneration > math.MaxInt64 {
		return fmt.Errorf("%w: revision out of range", ErrMissingGrantStamp)
	}
	return nil
}

func stampGrantGeneration(req Request) any {
	if req.Stamp == nil {
		return nil
	}
	return int64(req.Stamp.GrantGeneration)
}

func stampRevocationGeneration(req Request) any {
	if req.Stamp == nil {
		return nil
	}
	return int64(req.Stamp.RevocationGeneration)
}

func stampDeviceRevocationGeneration(req Request) any {
	if req.Stamp == nil {
		return nil
	}
	return int64(req.Stamp.DeviceRevocationGeneration)
}

func stampEnrollmentGeneration(req Request) any {
	if req.Stamp == nil {
		return nil
	}
	return int64(req.Stamp.EnrollmentGeneration)
}

func stampResultLimitBytes(req Request) any {
	if req.Stamp == nil {
		return nil
	}
	return req.Stamp.ResultLimitBytes
}

// noticeStatusName stores the durable notice status. An empty status means no
// notice intent is pending.
func noticeStatusName(status whalereinv1.OnlineStatus) string {
	if status == whalereinv1.OnlineStatus_online_status_unspecified {
		return ""
	}
	return StatusName(status)
}

func requestByCommand(ctx context.Context, queryRow func(context.Context, string, ...any) pgx.Row, hostID, deviceID, commandID string) (Request, error) {
	row := queryRow(ctx, `
		SELECT `+requestColumns+` FROM requests
		WHERE host_id = ?1 AND device_id = ?2 AND command_id = ?3`, hostID, deviceID, commandID)
	req, err := scanRequest(row)
	if err != nil {
		return Request{}, wrapRequestScan(err)
	}
	return req, nil
}

// GetRequest reads one request state copy by primary key.
func (s *Store) GetRequest(ctx context.Context, requestID string) (Request, error) {
	row := s.db.QueryRow(ctx, `SELECT `+requestColumns+` FROM requests WHERE request_id = ?1`, requestID)
	req, err := scanRequest(row)
	if err != nil {
		return Request{}, wrapRequestScan(err)
	}
	return req, nil
}

// ReleaseScope identifies one ciphertext read. DeliveryLimitBytes is the raw
// ciphertext allowance derived from the current HTTP response bound, not a
// caller-supplied grant decision.
type ReleaseScope struct {
	DeviceID           string
	SessionID          string
	RequestID          string
	DeliveryLimitBytes int64
}

// ReleaseOutcome is the single-snapshot authorization record for one
// ciphertext read. Every boolean is computed by the same statement that reads
// the row, so no revocation can interleave between ownership and grant checks.
type ReleaseOutcome struct {
	Request           Request
	SessionValid      bool
	StampPresent      bool
	GrantActive       bool
	StampCurrent      bool
	BodiesCleared     bool
	WithinResultBound bool
	WithinDelivery    bool
}

// ReleaseRequest reads the request and its current authority in one statement.
// It returns ErrNotFound for a missing row or a row owned by another device.
// The caller applies the per-kind release policy.
//
// The LEFT JOINs are deliberate: a missing grant row is an inactive grant, not
// a lookup error, so the caller can fence ciphertext without disclosing which
// authority component disappeared.
func (s *Store) ReleaseRequest(ctx context.Context, scope ReleaseScope) (ReleaseOutcome, error) {
	if scope.DeviceID == "" || scope.RequestID == "" {
		return ReleaseOutcome{}, ErrNotFound
	}
	if scope.DeliveryLimitBytes < 0 {
		scope.DeliveryLimitBytes = 0
	}
	var target requestScan
	var (
		sessionValid      bool
		stampPresent      bool
		grantActive       bool
		stampCurrent      bool
		bodiesCleared     bool
		withinResultBound bool
		withinDelivery    bool
	)
	targets := append(target.targets(),
		&sessionValid,
		&stampPresent,
		&grantActive,
		&stampCurrent,
		&bodiesCleared,
		&withinResultBound,
		&withinDelivery,
	)
	err := s.db.QueryRow(ctx, `
		SELECT `+requestColumnsR+`,
		       (COALESCE(r.device_session_id, '') = ?3 AND (?3 = '' OR EXISTS (
		           SELECT 1 FROM device_sessions s
		           WHERE s.session_id = ?3 AND NOT s.revoked
		             AND s.expires_at > (unixepoch()*1000)
		             AND (r.device_session_authority IS NULL OR s.authority_revision = r.device_session_authority)
		             AND (?5 = '' OR s.authority_revision = ?5)
		             AND NOT EXISTS (
		                 SELECT 1 FROM devices dv
		                 WHERE dv.device_id = s.device_id AND dv.revocation_generation > 0
		                   AND NOT EXISTS (SELECT 1 FROM grant_authority ag
		                                   WHERE ag.host_id = r.host_id AND ag.device_id = s.device_id AND ag.active))))),
		       (r.grant_generation IS NOT NULL AND r.revocation_generation IS NOT NULL
		           AND r.device_revocation_generation IS NOT NULL AND r.result_limit_bytes IS NOT NULL),
		       (COALESCE(g.active, false) OR (g.host_id IS NULL AND COALESCE(r.device_session_id, '') <> '' AND EXISTS (
		           SELECT 1 FROM external_enrollments e
		           JOIN device_sessions s ON s.workspace_id = e.workspace_id
		           WHERE e.host_id = r.host_id AND s.session_id = r.device_session_id AND s.device_id = r.device_id
		             AND e.state = 'enrollment_ready' AND e.disabled_at IS NULL
		             AND NOT s.revoked AND s.expires_at > (unixepoch()*1000)
		             AND NOT EXISTS (SELECT 1 FROM external_device_revocations rv
		                 WHERE rv.host_id = e.host_id AND rv.device_id = r.device_id AND (rv.generation = 0 OR rv.generation = e.generation))
		             AND `+sessionDeviceRevocationFenceSQL+`))),
		       (COALESCE(r.grant_generation = g.grant_generation
		           AND r.revocation_generation = g.revocation_generation
		           AND r.device_revocation_generation = d.revocation_generation
		           AND (COALESCE(r.enrollment_generation, 0) = g.enrollment_generation
		                OR (COALESCE(r.enrollment_generation, 0) = 0 AND g.enrollment_generation IN (0, 1))), false)
		           OR (g.host_id IS NULL AND COALESCE(r.device_session_id, '') <> ''
		               AND `+sessionFallbackRequestStampSQL+`
		               AND NOT EXISTS (SELECT 1 FROM devices dv
		                   WHERE dv.device_id = r.device_id AND dv.revocation_generation > 0
		                     AND NOT EXISTS (SELECT 1 FROM grant_authority ag
		                                     WHERE ag.host_id = r.host_id AND ag.device_id = r.device_id AND ag.active))
		               AND EXISTS (
		                   SELECT 1 FROM external_enrollments e
		                   WHERE e.host_id = r.host_id
		                     AND (COALESCE(r.enrollment_generation, 0) = e.generation
		                          OR (COALESCE(r.enrollment_generation, 0) = 0 AND e.generation IN (0, 1)))))),
		       COALESCE(r.bodies_cleared, false),
		       COALESCE(r.result_limit_bytes IS NOT NULL
		           AND octet_length(r.result_body) <= r.result_limit_bytes, false),
		       (octet_length(r.result_body) <= ?4)
		FROM requests r
		LEFT JOIN grant_authority g ON g.host_id = r.host_id AND g.device_id = r.device_id
		LEFT JOIN devices d ON d.device_id = r.device_id
		WHERE r.request_id = ?1 AND r.device_id = ?2`,
		scope.RequestID, scope.DeviceID, scope.SessionID, scope.DeliveryLimitBytes, servingDeviceSessionAuthority(ctx)).
		Scan(targets...)
	if errors.Is(err, pgx.ErrNoRows) {
		return ReleaseOutcome{}, ErrNotFound
	}
	if err != nil {
		return ReleaseOutcome{}, wrapRequestScan(err)
	}
	return ReleaseOutcome{
		Request:           target.finish(),
		SessionValid:      sessionValid,
		StampPresent:      stampPresent,
		GrantActive:       grantActive,
		StampCurrent:      stampCurrent,
		BodiesCleared:     bodiesCleared,
		WithinResultBound: withinResultBound,
		WithinDelivery:    withinDelivery,
	}, nil
}

// nonTerminalStatuses is the durable set that may still renew or expire. It
// mirrors the HostResult matrix: every other status is terminal and stops
// liveness work without rewriting the recorded outcome.
const nonTerminalStatuses = "'received','host_accepted'"

// RenewClientLease conditionally extends the exact request's live lease using
// database time. It never touches a sibling request, never extends past the
// original expires_at, rejects a wrong device, and cannot revive a row whose
// lease already elapsed or whose state is expired/closed. The null lease case
// is a historical row with unrecorded liveness: the first exact heartbeat may
// record it, but the sweep never treats NULL as elapsed.
func (s *Store) RenewClientLease(ctx context.Context, deviceID, requestID string, lease time.Duration) (bool, error) {
	if deviceID == "" || requestID == "" || lease <= 0 {
		return false, errors.New("renew client lease: invalid scope")
	}
	id, _ := ctx.Value(requestSessionKey{}).(string)
	cmd, err := s.db.Exec(ctx, `
		UPDATE requests
		SET client_lease_until = min(expires_at,
		        max(COALESCE(client_lease_until, (unixepoch()*1000)), (unixepoch()*1000) + ?3)),
		    updated_at = max(updated_at, (unixepoch()*1000))
		WHERE request_id = ?1 AND device_id = ?2
		  AND client_lease_state = 'live'
		  AND status IN (`+nonTerminalStatuses+`)
		  AND expires_at > (unixepoch()*1000)
		  AND (client_lease_until IS NULL OR client_lease_until > (unixepoch()*1000))
		  AND ((device_session_id IS NULL AND ?4='') OR (device_session_id=?4 AND EXISTS (
			SELECT 1 FROM device_sessions s WHERE s.session_id=?4 AND NOT s.revoked AND s.expires_at>(unixepoch()*1000)
			AND s.authority_revision=device_session_authority
			AND (?5='' OR s.authority_revision=?5))))`,
		requestID, deviceID, lease, id, servingDeviceSessionAuthority(ctx))
	if err != nil {
		return false, fmt.Errorf("renew client lease: %w", err)
	}
	return cmd.RowsAffected() == 1, nil
}

// ExpireClientLeases atomically moves a bounded batch of elapsed live leases to
// expired. The outer UPDATE repeats the elapsed predicate so a concurrent
// renewal that commits first makes the expiry a no-op after its row lock is
// released; renewal and expiry therefore have exactly one winner. Expiry only
// stops forwarding and marks the local claim expired; the Host request deadline
// is the single cancel path. It never changes the recorded Host result: an
// expiry timestamp is not proof of native release.
func (s *Store) ExpireClientLeases(ctx context.Context, limit int) ([]Request, error) {
	if limit <= 0 {
		return nil, nil
	}
	rows, err := s.db.Query(ctx, `
		WITH due AS (
			SELECT request_id FROM requests
			WHERE client_lease_state = 'live'
			  AND ((client_lease_until IS NOT NULL AND client_lease_until <= (unixepoch()*1000))
			    OR EXISTS (SELECT 1 FROM device_sessions s WHERE s.session_id=requests.device_session_id
					AND (s.revoked OR s.expires_at<=(unixepoch()*1000)
						OR s.authority_revision IS DISTINCT FROM requests.device_session_authority
						OR (?2<>'' AND s.authority_revision<>?2))))
			  AND status IN (`+nonTerminalStatuses+`)
			ORDER BY client_lease_until, request_id
			LIMIT ?1
		)
		UPDATE requests AS r
		SET client_lease_state = 'expired',
		    forward_state = 'none',
		    updated_at = max(r.updated_at, (unixepoch()*1000))
		FROM due /* FOR UPDATE SKIP LOCKED */
		WHERE r.request_id = due.request_id
		  AND r.client_lease_state = 'live'
		  AND ((r.client_lease_until IS NOT NULL AND r.client_lease_until <= (unixepoch()*1000))
		    OR EXISTS (SELECT 1 FROM device_sessions s WHERE s.session_id=r.device_session_id
				AND (s.revoked OR s.expires_at<=(unixepoch()*1000)
					OR s.authority_revision IS DISTINCT FROM r.device_session_authority
					OR (?2<>'' AND s.authority_revision<>?2))))
		  AND r.status IN (`+nonTerminalStatuses+`)
		RETURNING `+requestColumns, limit, servingDeviceSessionAuthority(ctx))
	if err != nil {
		return nil, fmt.Errorf("expire client leases: %w", err)
	}
	defer rows.Close()
	out := make([]Request, 0, limit)
	for rows.Next() {
		req, err := scanRequest(rows)
		if err != nil {
			return nil, fmt.Errorf("expire client leases: %w", err)
		}
		out = append(out, req)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("expire client leases: %w", err)
	}
	return out, nil
}

// clientLeaseLivePredicate is the one SQL definition that keeps forwarding
// behind a live exact-request lease. Claim, requeue and the publish-time
// recheck (ClientLeaseLiveAt) use the same rule; RenewClientLease's admission
// check mirrors the same NULL-or-future predicate at the database clock.
const clientLeaseLivePredicate = "(client_lease_until IS NULL OR client_lease_until > ?1)"

// ClientLeaseLiveAt reports whether a row's client lease still permits
// forwarding at now. A NULL lease is a historical/internal row and stays
// forwardable. This mirrors clientLeaseLivePredicate for the worker's final
// publish-time recheck.
func ClientLeaseLiveAt(until *time.Time, now time.Time) bool {
	return until == nil || until.After(now)
}

// ClaimDueRequests leases due pending rows. The transaction commits before the
// caller publishes; the lease is pushed out so a crashed publisher is retried
// after expiry.
func (s *Store) ClaimDueRequests(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]Request, error) {
	if limit <= 0 {
		return nil, nil
	}
	query := `
		WITH due AS (
			SELECT request_id FROM requests
			WHERE status = 'received' AND forward_state = 'pending' AND forward_after <= ?1 AND expires_at > ?1
			  AND ` + clientLeaseLivePredicate + `
			ORDER BY forward_after
			LIMIT ?2
		)
		UPDATE requests AS r
		SET forward_after = ?3, forward_attempts = r.forward_attempts + 1, updated_at = ?1
		FROM due /* FOR UPDATE SKIP LOCKED */
		WHERE r.request_id = due.request_id
		RETURNING ` + requestColumns
	rows, err := s.db.Query(ctx, query, now, limit, now.Add(lease))
	if err != nil {
		return nil, fmt.Errorf("claim due requests: %w", err)
	}
	defer rows.Close()
	out := make([]Request, 0, limit)
	for rows.Next() {
		req, err := scanRequest(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, req)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("claim due requests: %w", err)
	}
	return out, nil
}

// ClaimRequest leases a single due pending request by request_id without
// draining unrelated rows. Single-shot Submit callers (when the background
// forward loop is not running) use this so one Host's submission never blocks
// behind another Host's backlog.
func (s *Store) ClaimRequest(ctx context.Context, requestID string, now time.Time, lease time.Duration) (Request, bool, error) {
	if requestID == "" {
		return Request{}, false, nil
	}
	query := `
		UPDATE requests AS r
		SET forward_after = ?3, forward_attempts = r.forward_attempts + 1, updated_at = ?1
		WHERE r.request_id = ?2
		  AND r.status = 'received'
		  AND r.forward_state = 'pending'
		  AND r.forward_after <= ?1
		  AND r.expires_at > ?1
		  AND ` + clientLeaseLivePredicate + `
		RETURNING ` + requestColumns
	req, err := scanRequest(s.db.QueryRow(ctx, query, now, requestID, now.Add(lease)))
	if errors.Is(err, pgx.ErrNoRows) || errors.Is(err, ErrNotFound) {
		return Request{}, false, nil
	}
	if err != nil {
		return Request{}, false, fmt.Errorf("claim request: %w", err)
	}
	return req, true, nil
}

// ReleaseForwardClaim returns a row claimed for forwarding that was never
// attempted (for example the remaining rows of a batch when the submitting
// request's context expired) to the pending queue immediately.
//
// claimedUntil is the forward_after value written by ClaimDueRequests. Matching
// it fences the release to this claim: a row another worker has since published
// (published), finalised, or re-claimed with a different lease is untouched.
// The claim's attempt increment is undone because no publish was attempted, so
// a cancelled batch neither delays the row behind the claim lease nor spends
// its bounded publish budget.
func (s *Store) ReleaseForwardClaim(ctx context.Context, requestID string, claimedUntil, now time.Time) error {
	if requestID == "" {
		return nil
	}
	_, err := s.db.Exec(ctx, `
		UPDATE requests
		SET forward_state = 'pending',
		    forward_after = ?2,
		    forward_attempts = CASE WHEN forward_attempts > 0 THEN forward_attempts - 1 ELSE 0 END,
		    updated_at = ?2
		WHERE request_id = ?1
		  AND status = 'received'
		  AND forward_state = 'pending'
		  AND forward_after = ?3`,
		requestID, now, claimedUntil)
	if err != nil {
		return fmt.Errorf("release forward claim: %w", err)
	}
	return nil
}

// Internal pairing COMMIT rows (kind 5) retry until their deadline, rather
// than exhausting a short command-delivery attempt budget.
// RequeueDuePublished makes still-received published rows due again so an
// unacknowledged command can be retried. Terminal rows are never requeued.
func (s *Store) RequeueDuePublished(ctx context.Context, now time.Time, maxAttempts int) (int64, error) {
	cmd, err := s.db.Exec(ctx, `
		UPDATE requests
		SET forward_state = 'pending', forward_after = ?1, updated_at = ?1
		WHERE status = 'received'
		  AND forward_state = 'published'
		  AND published_once
		  AND forward_after <= ?2
		  AND (forward_attempts < ?3 OR kind = 5) AND expires_at > ?1
		  AND `+clientLeaseLivePredicate, now, now, maxAttempts)
	if err != nil {
		return 0, fmt.Errorf("requeue published requests: %w", err)
	}
	return cmd.RowsAffected(), nil
}

// MarkPublished records a successful WebSocket publish. A later retry re-publishes
// the same row until the host writes a result or attempts are exhausted.
func (s *Store) MarkPublished(ctx context.Context, requestID string, now time.Time, retryAfter time.Duration) error {
	_, err := s.db.Exec(ctx, `
		UPDATE requests
		SET forward_state = 'published', published_once = true,
		    forward_after = ?2, updated_at = ?3
		WHERE request_id = ?1 AND status = 'received'`,
		requestID, now.Add(retryAfter), now)
	if err != nil {
		return fmt.Errorf("mark request published: %w", err)
	}
	return nil
}

// MarkPublishFailure schedules another attempt or leaves an unconfirmed
// publication unknown after the attempt budget. A row known to have been
// published stays received until expiry and can still accept a Host result.
func (s *Store) MarkPublishFailure(ctx context.Context, requestID string, now time.Time, retryAfter time.Duration, maxAttempts int) error {
	_, err := s.db.Exec(ctx, `
		UPDATE requests
		SET status = CASE
                WHEN kind = 5 THEN status
		        WHEN forward_attempts >= ?2 AND NOT published_once THEN 'unknown'
		        ELSE status END,
		    error_code = CASE
		        WHEN kind <> 5 AND forward_attempts >= ?2 AND NOT published_once THEN ?5
		        ELSE error_code END,
		    forward_state = CASE
                WHEN kind = 5 THEN 'pending'
		        WHEN forward_attempts >= ?2 AND published_once THEN 'published'
		        WHEN forward_attempts >= ?2 THEN 'none'
		        ELSE 'pending' END,
		    forward_after = CASE
                WHEN kind = 5 THEN ?3
		        WHEN forward_attempts >= ?2 THEN forward_after
		        ELSE ?3 END,
		    -- Exhausting the publication budget without any recorded publish
		    -- is an authoritative unknown outcome. It records the same durable
		    -- notice intent as a Host result so the client is not left waiting.
		    notice_pending = CASE
		        WHEN kind <> 5 AND forward_attempts >= ?2 AND NOT published_once THEN true
		        ELSE notice_pending END,
		    notice_attempts = CASE
		        WHEN kind <> 5 AND forward_attempts >= ?2 AND NOT published_once THEN 0
		        ELSE notice_attempts END,
		    notice_next_attempt = CASE
		        WHEN kind <> 5 AND forward_attempts >= ?2 AND NOT published_once THEN NULL
		        ELSE notice_next_attempt END,
		    notice_status = CASE
		        WHEN kind <> 5 AND forward_attempts >= ?2 AND NOT published_once THEN 'unknown'
		        ELSE notice_status END,
		    notice_updated_at = CASE
		        WHEN kind <> 5 AND forward_attempts >= ?2 AND NOT published_once THEN max(COALESCE(notice_updated_at, ?4), ?4)
		        ELSE notice_updated_at END,
		    updated_at = ?4
		WHERE request_id = ?1 AND status = 'received'`,
		requestID, maxAttempts, now.Add(retryAfter), now, int32(whalereinv1.ErrorCode_unavailable))
	if err != nil {
		return fmt.Errorf("mark request publish failure: %w", err)
	}
	return nil
}

// statusTransitions is the single durable HostResult status matrix. It is both
// the predicate the store applies and the table the unit tests exercise, so a
// widened rollback (for example host_accepted back to rejected or host_offline)
// fails a test before it can reach SQL.
var statusTransitions = map[whalereinv1.OnlineStatus][]whalereinv1.OnlineStatus{
	whalereinv1.OnlineStatus_received: {
		whalereinv1.OnlineStatus_host_offline,
		whalereinv1.OnlineStatus_rejected,
		whalereinv1.OnlineStatus_host_accepted,
		whalereinv1.OnlineStatus_succeeded,
		whalereinv1.OnlineStatus_failed,
		whalereinv1.OnlineStatus_unknown,
	},
	whalereinv1.OnlineStatus_host_accepted: {
		whalereinv1.OnlineStatus_succeeded,
		whalereinv1.OnlineStatus_failed,
		whalereinv1.OnlineStatus_unknown,
	},
	whalereinv1.OnlineStatus_unknown: {
		whalereinv1.OnlineStatus_succeeded,
		whalereinv1.OnlineStatus_failed,
	},
}

// statusTransitionSources fixes the predicate order for stable SQL and tests.
var statusTransitionSources = []whalereinv1.OnlineStatus{
	whalereinv1.OnlineStatus_received,
	whalereinv1.OnlineStatus_host_accepted,
	whalereinv1.OnlineStatus_unknown,
}

// hostResultStatusPredicate is generated from statusTransitions and embedded in
// the applyHostResult UPDATE. There is no second hand-written SQL matrix.
var hostResultStatusPredicate = buildStatusPredicate(statusTransitions, statusTransitionSources)

func buildStatusPredicate(transitions map[whalereinv1.OnlineStatus][]whalereinv1.OnlineStatus, sources []whalereinv1.OnlineStatus) string {
	parts := make([]string, 0, len(sources))
	for _, from := range sources {
		targets := transitions[from]
		if len(targets) == 0 {
			continue
		}
		quoted := make([]string, len(targets))
		for index, target := range targets {
			quoted[index] = "'" + StatusName(target) + "'"
		}
		parts = append(parts, fmt.Sprintf("(status = '%s' AND ?4 IN (%s))", StatusName(from), strings.Join(quoted, ",")))
	}
	return strings.Join(parts, " OR ")
}

// validTransportPreflight reports whether a TransportPreflight result is one of
// the Access-local pre-dispatch facts: the outcome is decided before any frame
// could be published, so a first, never-published attempt may record it as a
// terminal rejected outcome. The store still degrades such a result to
// unknown/unavailable when provenance is unknown, the row was published once,
// or it is not the first forward attempt, because a delivery may already have
// happened and a later Host result must be able to settle it. `unavailable` is
// the transient referenced-body check failure: it is still Access-local (no
// frame was published) and needs the same ambiguity guard, so the same
// rule applies to it.
func validTransportPreflight(status whalereinv1.OnlineStatus, code whalereinv1.ErrorCode) bool {
	if status != whalereinv1.OnlineStatus_rejected {
		return false
	}
	switch code {
	case whalereinv1.ErrorCode_protocol_version_incompatible,
		whalereinv1.ErrorCode_payload_too_large,
		whalereinv1.ErrorCode_expired,
		whalereinv1.ErrorCode_not_found,
		whalereinv1.ErrorCode_forbidden,
		whalereinv1.ErrorCode_invalid_argument,
		whalereinv1.ErrorCode_unavailable:
		return true
	default:
		return false
	}
}

// ApplyHostResult conditionally updates the same request row. The WHERE clause
// encodes exactly the allowed online status transitions.
func (s *Store) ApplyHostResult(ctx context.Context, update HostResultUpdate) (bool, error) {
	return applyHostResult(ctx, s.poolBegin, update)
}

// applyHostResult atomically records the Host result and any valid pairing acknowledgement.
func applyHostResult(ctx context.Context, begin func(context.Context) (pgx.Tx, error), update HostResultUpdate) (bool, error) {
	if !validStatus(update.Status) {
		return false, fmt.Errorf("apply host result: invalid status %q", update.Status)
	}
	if update.TransportPreflight && !validTransportPreflight(update.Status, update.ErrorCode) {
		return false, errors.New("apply host result: invalid transport preflight")
	}
	if update.ResultBody == nil {
		update.ResultBody = []byte{}
	}
	tx, err := begin(ctx)
	if err != nil {
		return false, err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	// Acquire the request row after the device fence. Sampling time in an
	// UPDATE expression is insufficient: PostgreSQL may evaluate it before
	// waiting for the row lock.
	var expiresAt time.Time
	var bodiesCleared, legacyRetentionUnknown bool
	var requestBodyLength int64
	err = tx.QueryRow(ctx, `SELECT expires_at,COALESCE(bodies_cleared,false),bodies_cleared IS NULL,octet_length(request_body) FROM requests WHERE request_id=?1 AND host_id=?2 AND device_id=?3`, update.RequestID, update.HostID, update.DeviceID).Scan(&expiresAt, &bodiesCleared, &legacyRetentionUnknown, &requestBodyLength)
	if errors.Is(err, pgx.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("lock request for host result: %w", err)
	}
	var databaseNow time.Time
	if err = tx.QueryRow(ctx, `SELECT (unixepoch()*1000)`).Scan(&databaseNow); err != nil {
		return false, err
	}
	applicationNow := time.Now().UTC()
	// Old empty rows cannot prove whether cleanup already occurred. A nonempty
	// legacy request body is safe: only cleanup clears it, and no path restores it.
	retentionKnown := !legacyRetentionUnknown || requestBodyLength > 0
	retainBody := !bodiesCleared && retentionKnown && update.At.Before(expiresAt) && applicationNow.Before(expiresAt) && databaseNow.Before(expiresAt)
	cmd, err := tx.Exec(ctx, `
		UPDATE requests
		SET status = CASE WHEN ?13 AND (NOT forward_provenance_known OR published_once OR forward_attempts <> 1) THEN 'unknown' ELSE ?4 END,
		    -- The result representation is a pair: a newer authoritative result
		    -- replaces both columns together, so an earlier body or reference
		    -- can never survive alongside the new representation (or after a
		    -- packet-sized terminal result carries neither). When retention
		    -- withholds the new body, both old columns stay as they were.
		    result_body = CASE WHEN ?10 THEN ?5 ELSE result_body END,
		    result_reference = CASE WHEN ?10 THEN ?15 ELSE result_reference END,
		    error_code = CASE WHEN ?13 AND (NOT forward_provenance_known OR published_once OR forward_attempts <> 1) THEN ?14 ELSE ?6 END,
		    error_message = ?7,
		    channel_id = CASE WHEN ?8 <> '' THEN ?8 ELSE channel_id END,
		    forward_state = 'none',
		    -- The same transaction records durable notice intent. A newer
		    -- transition overwrites a pending intermediate one; the terminal
		    -- state is never dropped because it is the last transition the
		    -- status matrix admits.
		    notice_pending = true,
		    notice_attempts = 0,
		    notice_next_attempt = NULL,
		    notice_status = CASE WHEN ?13 AND (NOT forward_provenance_known OR published_once OR forward_attempts <> 1) THEN 'unknown' ELSE ?4 END,
		    notice_updated_at = max(COALESCE(notice_updated_at, ?9), COALESCE(?9, notice_updated_at)),
		    updated_at = max(updated_at, COALESCE(?9, updated_at), COALESCE(?11, updated_at), COALESCE(?12, updated_at))
		WHERE request_id = ?1 AND host_id = ?2 AND device_id = ?3
		  AND (`+hostResultStatusPredicate+`)`,
		update.RequestID,
		update.HostID,
		update.DeviceID,
		StatusName(update.Status),
		update.ResultBody,
		int32(update.ErrorCode),
		update.ErrorMessage,
		update.ChannelID,
		update.At,
		retainBody,
		applicationNow,
		databaseNow,
		update.TransportPreflight,
		int32(whalereinv1.ErrorCode_unavailable),
		update.ResultReference,
	)
	if err != nil {
		return false, fmt.Errorf("apply host result: %w", err)
	}
	applied := cmd.RowsAffected() == 1
	if err = tx.Commit(ctx); err != nil {
		return false, err
	}
	return applied, nil
}

// ClearExpiredBodies drops request and result bodies after expiry while
// preserving the routing identity and terminal status copy.
func (s *Store) ClearExpiredBodies(ctx context.Context, now time.Time) (int64, error) {
	if err := s.reconcilePairingOutcomes(ctx, now, false); err != nil {
		return 0, fmt.Errorf("reconcile pairing outcomes: %w", err)
	}
	// Bounded so one cleanup pass cannot hold a long lock after a long pause;
	// the caller repeats until a pass returns fewer than CleanupBatchSize rows.
	cmd, err := s.db.Exec(ctx, `
		UPDATE requests
		SET request_body = '', result_body = '',
		    body_reference = '', result_reference = '',
		    bodies_cleared=true, updated_at = max(updated_at,?1)
		WHERE request_id IN (
			SELECT request_id FROM requests
			WHERE expires_at <= ?1
			  AND (request_body <> '' OR result_body <> ''
			       OR body_reference <> '' OR result_reference <> ''
			       OR bodies_cleared IS DISTINCT FROM true)
			ORDER BY expires_at, request_id
			LIMIT ?2)`, now, CleanupBatchSize)
	if err != nil {
		return 0, fmt.Errorf("clear expired request bodies: %w", err)
	}
	return cmd.RowsAffected(), nil
}

// CountRequests is a component-test helper.
func (s *Store) CountRequests(ctx context.Context) (int, error) {
	var count int
	if err := s.db.QueryRow(ctx, `SELECT count(*) FROM requests`).Scan(&count); err != nil {
		return 0, fmt.Errorf("count requests: %w", err)
	}
	return count, nil
}

// DeleteExpiredQueries removes a bounded batch of old, non-control records.
// Command and activation identities remain available for dedupe and recovery.
func (s *Store) DeleteExpiredQueries(ctx context.Context, before time.Time) (int64, error) {
	result, err := s.db.Exec(ctx, `DELETE FROM requests WHERE request_id IN (
        SELECT request_id FROM requests WHERE expires_at <= ?1 AND command_id=''
        AND kind IN (1,2) ORDER BY expires_at,request_id LIMIT 2000)`, before)
	if err != nil {
		return 0, fmt.Errorf("delete expired query records: %w", err)
	}
	return result.RowsAffected(), nil
}
