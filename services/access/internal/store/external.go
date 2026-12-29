package store

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"time"

	"github.com/jackc/pgx/v5"
)

// External operation outcomes. A mutation that rolls back leaves the admitted
// row visible; an operation is never reported committed without a real commit.
const (
	OperationAdmitted  = "admitted"
	OperationCommitted = "committed"
	OperationRefused   = "refused"
	OperationExpired   = "expired"
	OperationFenced    = "fenced"
	OperationAbsent    = "absent"
	OperationPending   = "pending"
)

// Stable external operation refusals.
var (
	// ErrOperationConflict reports the same authorization used for another payload.
	ErrOperationConflict = errors.New("operation payload does not match the recorded intent")
	// ErrAuthorizationExpired proves the admitted authorization deadline passed.
	ErrAuthorizationExpired = errors.New("authorization expired")
	// ErrOperationFenced proves a rolled-back or superseded attempt cannot mutate.
	ErrOperationFenced = errors.New("operation is fenced and cannot commit")
	// ErrOperationPending reports an admitted operation whose mutation is unresolved.
	ErrOperationPending = errors.New("operation is still pending")
	// ErrOperationRefused reports a recorded refusal.
	ErrOperationRefused = errors.New("operation was refused")
	// ErrDuplicateHost reports a proven duplicate registration attempt.
	ErrDuplicateHost = errors.New("host is already enrolled")
	// ErrEnrollmentDisabled reports a disabled binding.
	ErrEnrollmentDisabled = errors.New("enrollment is disabled")
	// ErrTargetMismatch reports a removal target that is not the effective binding.
	ErrTargetMismatch = errors.New("removal target does not match the effective enrollment")
)

// ExternalOperation is one durable operation intent and its recorded outcome.
type ExternalOperation struct {
	OperationID                string
	AuthorizationID            string
	Purpose                    string
	WorkspaceID                string
	RegionID                   string
	HostID                     string
	PayloadDigest              []byte
	State                      string
	EnrollmentRevision         string
	CommittedAt                *time.Time
	AuthorizationExpiresAt     *time.Time
	ExpectedWorkspaceID        string
	ExpectedEnrollmentRevision string
	AdmittedAt                 *time.Time
	Outcome                    string
	Reason                     string
	UpdatedAt                  *time.Time
	CredentialIssued           bool
	CredentialGeneration       uint64
	CredentialOperationID      string
}

// ExternalEnrollment is one approved Host binding with its credential and
// removal lifecycle. RemovalState is derived from the latest removal row.
type ExternalEnrollment struct {
	HostID                       string
	WorkspaceID                  string
	EnrollmentRevision           string
	Generation                   int64
	HostSigningPublicKey         []byte
	HostPqPublicKey              []byte
	OperationID                  string
	State                        string
	DisabledAt                   *time.Time
	CurrentCredentialOperationID string
	CredentialGeneration         uint64
	RemovalState                 string
	RemovalOperationID           string
	RemovalEnforcedAt            *time.Time
	// RevocationCount is the number of Device grants the latest removal bound
	// to this enrollment generation froze.
	RevocationCount int
}

// EnrollmentCredential is the relay admission record for one enrolled Host.
// Only the hash is stored; plaintext never enters this row.
type EnrollmentCredential struct {
	HostID              string
	RelayCredentialHash []byte
	State               string
	DisabledAt          *time.Time
}

// EnrollHost records one Host enrollment.
//
// The operation must already have been admitted, or this call admits it in its
// own committed transaction. The mutation then takes the Host and operation
// write locks, re-reads the admission, re-checks the authorization deadline
// using the database clock, and only then inserts the enrollment and the
// credential hash. The plaintext credential is returned only when this call
// committed the enrollment.
func (s *Store) EnrollHost(
	ctx context.Context,
	operation ExternalOperation,
	enrollment ExternalEnrollment,
) (ExternalEnrollment, string, bool, error) {
	if operation.OperationID == "" {
		return ExternalEnrollment{}, "", false, errors.New("store: operation id is required")
	}
	if err := s.ensureAdmission(ctx, operation); err != nil {
		return ExternalEnrollment{}, "", false, err
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return ExternalEnrollment{}, "", false, fmt.Errorf("begin: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	if err := lockHostScope(ctx, tx, enrollment.HostID); err != nil {
		return ExternalEnrollment{}, "", false, err
	}
	admitted, err := loadOperationForUpdate(ctx, tx, operation.OperationID)
	if err != nil {
		return ExternalEnrollment{}, "", false, err
	}
	switch admitted.Outcome {
	case OperationCommitted:
		existing, loadErr := loadEnrollment(ctx, tx, enrollment.HostID)
		if loadErr != nil {
			return ExternalEnrollment{}, "", false, loadErr
		}
		if existing.OperationID != admitted.OperationID {
			// A replay of an old generation's authorization must never return
			// the current generation's status or credential.
			return ExternalEnrollment{}, "", false, ErrOperationConflict
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalEnrollment{}, "", false, fmt.Errorf("commit: %w", err)
		}
		return existing, "", false, nil
	case OperationRefused, OperationExpired, OperationFenced:
		return ExternalEnrollment{}, "", false, refusedOperationError(admitted)
	}
	if !bytes.Equal(admitted.PayloadDigest, operation.PayloadDigest) {
		return ExternalEnrollment{}, "", false, ErrOperationConflict
	}
	expired, err := operationAdmissionExpired(ctx, tx, admitted)
	if err != nil {
		return ExternalEnrollment{}, "", false, err
	}
	if expired {
		if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationExpired, "authorization_expired"); err != nil {
			return ExternalEnrollment{}, "", false, err
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalEnrollment{}, "", false, fmt.Errorf("commit expired operation: %w", err)
		}
		return ExternalEnrollment{}, "", false, ErrAuthorizationExpired
	}
	// A future-target host_removed tombstone fences both a fresh insert and a
	// disabled->pending re-enable before either can commit. Only explicit-target
	// rows in the candidate workspace count; legacy bodyless removals keep the
	// documented fresh-higher-revision re-enable behavior.
	covered, err := targetedTargetBootstrapRemovalCovered(ctx, tx, admitted.WorkspaceID,
		enrollment.HostID, admitted.OperationID, admitted.EnrollmentRevision)
	if err != nil {
		return ExternalEnrollment{}, "", false, fmt.Errorf("check enrollment tombstone: %w", err)
	}
	if covered {
		if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "host_removed"); err != nil {
			return ExternalEnrollment{}, "", false, err
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalEnrollment{}, "", false, fmt.Errorf("commit enrollment refusal: %w", err)
		}
		return ExternalEnrollment{}, "", false, ErrEnrollmentDisabled
	}

	credential, err := newCredential()
	if err != nil {
		return ExternalEnrollment{}, "", false, err
	}
	var recorded ExternalEnrollment
	// A duplicate Host is detected without aborting the transaction so the
	// refusal journal row can still commit.
	err = scanEnrollment(tx.QueryRow(ctx, `
		INSERT INTO external_enrollments
			(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
			 host_pq_public_key, relay_credential_hash, operation_id, state,
			 current_credential_operation_id, credential_generation)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'enrollment_pending', ?8, 1)
		ON CONFLICT (host_id) DO NOTHING
		RETURNING `+enrollmentColumns,
		enrollment.HostID, admitted.WorkspaceID, admitted.EnrollmentRevision,
		revisionGeneration(admitted.EnrollmentRevision), enrollment.HostSigningPublicKey, enrollment.HostPqPublicKey,
		hashCredential(credential), admitted.OperationID), &recorded)
	if errors.Is(err, pgx.ErrNoRows) {
		existing, loadErr := loadEnrollment(ctx, tx, enrollment.HostID)
		if loadErr != nil {
			return ExternalEnrollment{}, "", false, loadErr
		}
		if existing.DisabledAt == nil && existing.State != "enrollment_disabled" {
			if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "duplicate_host"); err != nil {
				return ExternalEnrollment{}, "", false, err
			}
			if err := tx.Commit(ctx); err != nil {
				return ExternalEnrollment{}, "", false, fmt.Errorf("commit refusal: %w", err)
			}
			return ExternalEnrollment{}, "", false, ErrDuplicateHost
		}
		// A removed enrollment is terminal for its generation, not for the
		// Host identity. A fresh Cloud authorization with a strictly higher
		// revision starts the next generation and re-enables the same Host id,
		// unless an explicit-target host_removed tombstone still fences that
		// generation (checked before this update and on fresh inserts). The
		// workspace and both Host keys must be identical: a different key for a
		// leaked host id is a takeover, not a re-enable.
		if existing.WorkspaceID != admitted.WorkspaceID ||
			!bytes.Equal(existing.HostSigningPublicKey, enrollment.HostSigningPublicKey) ||
			!bytes.Equal(existing.HostPqPublicKey, enrollment.HostPqPublicKey) ||
			!higherRevision(admitted.EnrollmentRevision, existing.EnrollmentRevision) {
			if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "enrollment_disabled"); err != nil {
				return ExternalEnrollment{}, "", false, err
			}
			if err := tx.Commit(ctx); err != nil {
				return ExternalEnrollment{}, "", false, fmt.Errorf("commit refusal: %w", err)
			}
			return ExternalEnrollment{}, "", false, ErrEnrollmentDisabled
		}
		err = scanEnrollment(tx.QueryRow(ctx, `
			UPDATE external_enrollments
			SET enrollment_revision = ?2,
			    generation = ?3,
			    host_signing_public_key = ?4,
			    host_pq_public_key = ?5,
			    relay_credential_hash = ?6,
			    operation_id = ?7,
			    state = 'enrollment_pending',
			    disabled_at = NULL,
			    current_credential_operation_id = ?7,
			    credential_generation = credential_generation + 1
			WHERE host_id = ?1
			RETURNING `+enrollmentColumns,
			enrollment.HostID, admitted.EnrollmentRevision, revisionGeneration(admitted.EnrollmentRevision),
			enrollment.HostSigningPublicKey, enrollment.HostPqPublicKey,
			hashCredential(credential), admitted.OperationID), &recorded)
		if err != nil {
			return ExternalEnrollment{}, "", false, fmt.Errorf("re-enable enrollment: %w", err)
		}
	}
	if err != nil {
		return ExternalEnrollment{}, "", false, fmt.Errorf("record enrollment: %w", err)
	}
	if _, err := tx.Exec(ctx, `
		UPDATE external_operations
		SET state = 'operation_committed', outcome = 'committed', reason = '',
		    committed_at = (unixepoch()*1000), updated_at = (unixepoch()*1000),
		    credential_issued = true, credential_generation = ?2,
		    credential_operation_id = ?1
		WHERE operation_id = ?1`, admitted.OperationID, recorded.CredentialGeneration); err != nil {
		return ExternalEnrollment{}, "", false, fmt.Errorf("record enrollment outcome: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return ExternalEnrollment{}, "", false, fmt.Errorf("commit: %w", err)
	}
	return recorded, credential, true, nil
}

// ensureAdmission records the operation if it has not been admitted yet. The
// service admits explicitly before calling a mutation; this fallback keeps a
// direct store caller on the same admission-before-mutation path.
func (s *Store) ensureAdmission(ctx context.Context, operation ExternalOperation) error {
	if _, err := loadOperationByID(ctx, s.db, operation.OperationID); err == nil {
		return nil
	} else if !errors.Is(err, ErrNotFound) {
		return err
	}
	_, _, err := s.AdmitOperation(ctx, operation)
	return err
}

// AdmitOperation records one operation in its own committed transaction before
// any mutation. Replaying the same payload returns the recorded row and
// admitted=false; a changed payload is a conflict and creates no row.
func (s *Store) AdmitOperation(ctx context.Context, operation ExternalOperation) (ExternalOperation, bool, error) {
	if operation.OperationID == "" {
		return ExternalOperation{}, false, errors.New("store: operation id is required")
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return ExternalOperation{}, false, fmt.Errorf("begin admission: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	var inserted string
	err = tx.QueryRow(ctx, `
		INSERT INTO external_operations
			(operation_id, authorization_id, purpose, workspace_id, region_id, host_id,
			 payload_digest, state, enrollment_revision, expected_workspace_id,
			 expected_enrollment_revision, authorization_expires_at, outcome,
			 admitted_at, updated_at)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'operation_admitted', ?8, ?9, ?10, ?11,
		        'admitted', (unixepoch()*1000), (unixepoch()*1000))
		ON CONFLICT (authorization_id) DO NOTHING
		RETURNING operation_id`,
		operation.OperationID, operation.AuthorizationID, operation.Purpose,
		operation.WorkspaceID, operation.RegionID, operation.HostID,
		operation.PayloadDigest, operation.EnrollmentRevision,
		operation.ExpectedWorkspaceID, operation.ExpectedEnrollmentRevision,
		nullableTime(operation.AuthorizationExpiresAt)).Scan(&inserted)
	if errors.Is(err, pgx.ErrNoRows) {
		recorded, loadErr := loadOperationByAuthorization(ctx, tx, operation.AuthorizationID)
		if loadErr != nil {
			return ExternalOperation{}, false, loadErr
		}
		if !admissionMatches(recorded, operation) {
			return ExternalOperation{}, false, ErrOperationConflict
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalOperation{}, false, fmt.Errorf("commit admission replay: %w", err)
		}
		return recorded, false, nil
	}
	if err != nil {
		if isUniqueViolation(err) {
			recorded, loadErr := loadOperationByID(ctx, tx, operation.OperationID)
			if loadErr != nil {
				return ExternalOperation{}, false, ErrOperationConflict
			}
			if !admissionMatches(recorded, operation) {
				return ExternalOperation{}, false, ErrOperationConflict
			}
			if err := tx.Commit(ctx); err != nil {
				return ExternalOperation{}, false, fmt.Errorf("commit admission replay: %w", err)
			}
			return recorded, false, nil
		}
		return ExternalOperation{}, false, fmt.Errorf("record admission: %w", err)
	}
	recorded, err := loadOperationByID(ctx, tx, operation.OperationID)
	if err != nil {
		return ExternalOperation{}, false, err
	}
	if err := tx.Commit(ctx); err != nil {
		return ExternalOperation{}, false, fmt.Errorf("commit admission: %w", err)
	}
	return recorded, true, nil
}

// Enrollment loads one Host enrollment with its removal lifecycle.
func (s *Store) Enrollment(ctx context.Context, hostID string) (ExternalEnrollment, error) {
	enrollment, err := loadEnrollment(ctx, s.db, hostID)
	if err != nil {
		return ExternalEnrollment{}, err
	}
	removal, err := loadLatestRemoval(ctx, s.db, hostID)
	if err != nil {
		return ExternalEnrollment{}, err
	}
	if removal != nil && removal.Generation != enrollment.Generation {
		// The removal belongs to an earlier generation. It remains durable
		// history and must not disable the current enrollment.
		removal = nil
	}
	applyRemoval(&enrollment, removal)
	return enrollment, nil
}

// ListEnrollments returns every external Host enrollment with its current
// removal lifecycle attached using two bulk queries instead of 2N+1 per-host
// queries.
func (s *Store) ListEnrollments(ctx context.Context) ([]ExternalEnrollment, error) {
	if s == nil || s.db == nil {
		return nil, errors.New("store: no database pool")
	}
	return listEnrollments(ctx, s.db)
}

func listEnrollments(ctx context.Context, q rowQuerier) ([]ExternalEnrollment, error) {
	rows, err := q.Query(ctx, `SELECT `+enrollmentColumns+` FROM external_enrollments ORDER BY host_id`)
	if err != nil {
		return nil, fmt.Errorf("list enrollments: %w", err)
	}
	enrollments := make([]ExternalEnrollment, 0)
	for rows.Next() {
		var enrollment ExternalEnrollment
		if err := scanEnrollment(rows, &enrollment); err != nil {
			rows.Close()
			return nil, fmt.Errorf("scan enrollment: %w", err)
		}
		enrollments = append(enrollments, enrollment)
	}
	if err := rows.Err(); err != nil {
		rows.Close()
		return nil, fmt.Errorf("list enrollments: %w", err)
	}
	rows.Close()
	if len(enrollments) == 0 {
		return enrollments, nil
	}

	remRows, err := q.Query(ctx, `
		SELECT removal_operation_id, host_id, workspace_id, enrollment_operation_id,
		       enrollment_revision, disabled_at, enforced_at, revocations
		FROM external_removals
		ORDER BY host_id, disabled_at DESC, created_at DESC`)
	if err != nil {
		return nil, fmt.Errorf("list latest removals: %w", err)
	}
	latestByHost := make(map[string]*removalRow)
	for remRows.Next() {
		var r removalRow
		var revocations []byte
		if err := remRows.Scan(
			&r.RemovalOperationID, &r.HostID, &r.WorkspaceID,
			&r.EnrollmentOperationID, &r.EnrollmentRevision,
			&r.DisabledAt, &r.EnforcedAt, &revocations,
		); err != nil {
			remRows.Close()
			return nil, fmt.Errorf("scan removal: %w", err)
		}
		if _, exists := latestByHost[r.HostID]; exists {
			continue
		}
		r.Generation = revisionGeneration(r.EnrollmentRevision)
		r.Revocations = map[string]uint64{}
		if len(revocations) > 0 {
			if err := json.Unmarshal(revocations, &r.Revocations); err != nil {
				remRows.Close()
				return nil, fmt.Errorf("decode removal revocations: %w", err)
			}
		}
		remCopy := r
		latestByHost[r.HostID] = &remCopy
	}
	if err := remRows.Err(); err != nil {
		remRows.Close()
		return nil, fmt.Errorf("list latest removals: %w", err)
	}
	remRows.Close()

	for i := range enrollments {
		removal := latestByHost[enrollments[i].HostID]
		if removal != nil && removal.Generation != enrollments[i].Generation {
			removal = nil
		}
		applyRemoval(&enrollments[i], removal)
	}
	return enrollments, nil
}

// EvictEnrollments deletes local external_enrollments rows for Hosts that
// Central has confirmed are now routed to another Access node.
func (s *Store) EvictEnrollments(ctx context.Context, hostIDs []string) (int64, error) {
	if len(hostIDs) == 0 {
		return 0, nil
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return 0, fmt.Errorf("begin evict enrollments: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	var total int64
	for _, hostID := range hostIDs {
		if hostID == "" {
			continue
		}
		tag, err := tx.Exec(ctx, `DELETE FROM external_enrollments WHERE host_id = ?1`, hostID)
		if err != nil {
			return 0, fmt.Errorf("evict enrollment %s: %w", hostID, err)
		}
		if tag.RowsAffected() > 0 {
			// The Host row is retained so a returning Host can re-pin, but its
			// managed enrollment authority is gone. Clear the Host-signature
			// key so HostAuthorizationKey cannot fall back to the Standalone
			// inference and keep accepting Host-signed requests; the next
			// verified HostReady re-pins it through SetHostAuthorizationKey.
			if _, err := tx.Exec(ctx, `
				UPDATE hosts SET hybrid_authorization_public_key = NULL
				WHERE host_id = ?1`, hostID); err != nil {
				return 0, fmt.Errorf("evict authorization key %s: %w", hostID, err)
			}
		}
		if _, err := tx.Exec(ctx, `DELETE FROM external_operations WHERE host_id = ?1`, hostID); err != nil {
			return 0, fmt.Errorf("evict operations %s: %w", hostID, err)
		}
		total += tag.RowsAffected()
	}
	if err := tx.Commit(ctx); err != nil {
		return 0, fmt.Errorf("commit evict enrollments: %w", err)
	}
	return total, nil
}

// RecordForeignDeviceRevocation persists a generation-0 revocation tombstone
// for a (host_id, device_id) pair when the Host is not yet enrolled on this
// Access node. If the Host later migrates onto this node, the tombstone fences
// the revoked device immediately at the relay layer.
func (s *Store) RecordForeignDeviceRevocation(ctx context.Context, hostID, deviceID string, at time.Time) error {
	if hostID == "" || deviceID == "" {
		return nil
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	_, err := s.db.Exec(ctx, `
		INSERT INTO external_device_revocations (host_id, device_id, revoked_at, generation)
		VALUES (?1, ?2, ?3, 0)
		ON CONFLICT (host_id, device_id, generation) DO NOTHING`,
		hostID, deviceID, at.UTC())
	if err != nil {
		return fmt.Errorf("record foreign device revocation: %w", err)
	}
	return nil
}

func higherRevision(candidate, current string) bool {
	candidateValue, candidateErr := strconv.ParseUint(candidate, 10, 64)
	currentValue, currentErr := strconv.ParseUint(current, 10, 64)
	if candidateErr != nil || currentErr != nil {
		return false
	}
	return candidateValue > currentValue
}

func revisionGeneration(revision string) int64 {
	value, err := strconv.ParseInt(revision, 10, 64)
	if err != nil || value < 1 {
		return 1
	}
	return value
}

const enrollmentColumns = `host_id, workspace_id, enrollment_revision, host_signing_public_key,
	       host_pq_public_key, operation_id, state, disabled_at,
	       current_credential_operation_id, credential_generation`

type rowScanner interface {
	Scan(dest ...any) error
}

// querier is the read surface shared by the pool and a transaction.
type querier interface {
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
}

func scanEnrollment(row rowScanner, enrollment *ExternalEnrollment) error {
	if err := row.Scan(
		&enrollment.HostID, &enrollment.WorkspaceID, &enrollment.EnrollmentRevision,
		&enrollment.HostSigningPublicKey, &enrollment.HostPqPublicKey,
		&enrollment.OperationID, &enrollment.State, &enrollment.DisabledAt,
		&enrollment.CurrentCredentialOperationID, &enrollment.CredentialGeneration); err != nil {
		return err
	}
	enrollment.Generation = revisionGeneration(enrollment.EnrollmentRevision)
	return nil
}

func loadEnrollment(ctx context.Context, q querier, hostID string) (ExternalEnrollment, error) {
	var enrollment ExternalEnrollment
	err := scanEnrollment(q.QueryRow(ctx, `SELECT `+enrollmentColumns+`
		FROM external_enrollments WHERE host_id = ?1`, hostID), &enrollment)
	if errors.Is(err, pgx.ErrNoRows) {
		return ExternalEnrollment{}, ErrNotFound
	}
	if err != nil {
		return ExternalEnrollment{}, fmt.Errorf("load enrollment: %w", err)
	}
	return enrollment, nil
}

// HostRelayCredential loads the credential hash and lifecycle state for
// WebSocket admission. It never loads plaintext and returns ErrNotFound when no
// external enrollment exists for the Host.
func (s *Store) HostRelayCredential(ctx context.Context, hostID string) (EnrollmentCredential, error) {
	var credential EnrollmentCredential
	err := s.db.QueryRow(ctx, `
		SELECT host_id, relay_credential_hash, state, disabled_at
		FROM external_enrollments WHERE host_id = ?1`, hostID).Scan(
		&credential.HostID, &credential.RelayCredentialHash,
		&credential.State, &credential.DisabledAt)
	if errors.Is(err, pgx.ErrNoRows) {
		return EnrollmentCredential{}, ErrNotFound
	}
	if err != nil {
		return EnrollmentCredential{}, fmt.Errorf("load host relay credential: %w", err)
	}
	return credential, nil
}

// MarkEnrollmentReady advances one pending enrollment to ready and records the
// operation outcome in one transaction. It is idempotent: an already-ready,
// disabled or unknown enrollment reports advanced=false and the current row.
func (s *Store) MarkEnrollmentReady(ctx context.Context, hostID string, at time.Time) (ExternalEnrollment, bool, error) {
	if at.IsZero() {
		at = time.Now().UTC()
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return ExternalEnrollment{}, false, fmt.Errorf("begin enrollment ready: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	var enrollment ExternalEnrollment
	err = scanEnrollment(tx.QueryRow(ctx, `UPDATE external_enrollments SET state = 'enrollment_ready'
		WHERE host_id = ?1 AND state = 'enrollment_pending' AND disabled_at IS NULL
		RETURNING `+enrollmentColumns, hostID), &enrollment)
	if errors.Is(err, pgx.ErrNoRows) {
		// A HostReady for an unknown host is a standalone Host or already
		// handled; return the current row when one exists and never create one.
		existing, loadErr := loadEnrollment(ctx, tx, hostID)
		if loadErr != nil {
			return ExternalEnrollment{}, false, loadErr
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalEnrollment{}, false, fmt.Errorf("commit enrollment ready: %w", err)
		}
		return existing, false, nil
	}
	if err != nil {
		return ExternalEnrollment{}, false, fmt.Errorf("advance enrollment ready: %w", err)
	}
	if _, err := tx.Exec(ctx, `
		UPDATE external_operations SET outcome = 'enrollment_ready', updated_at = ?2
		WHERE operation_id = ?1`, enrollment.OperationID, at); err != nil {
		return ExternalEnrollment{}, false, fmt.Errorf("record enrollment readiness: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return ExternalEnrollment{}, false, fmt.Errorf("commit enrollment ready: %w", err)
	}
	return enrollment, true, nil
}

// ReplaceHostCredential atomically records one credential-replacement
// operation and replaces the enrollment credential hash, the current issuance
// operation and the credential generation in one transaction.
func (s *Store) ReplaceHostCredential(ctx context.Context, operation ExternalOperation) (ExternalEnrollment, string, error) {
	return s.replaceHostCredential(ctx, operation, nil)
}

// BootstrapHostCredential records a target-node enrollment from a signed
// targeted credential-recovery authorization and installs its first
// credential in one transaction. The enrollment keeps the original approved
// enrollment operation id so Cloud can still resolve the same Host binding;
// the recovery operation row and credential generation are keyed by the fresh
// recovery operation id. An existing enrollment is never overwritten: a
// matching recovery race may rotate its credential under the Host lock, while
// a different revision, operation, workspace or Host key set is refused.
func (s *Store) BootstrapHostCredential(ctx context.Context, operation ExternalOperation, bootstrap ExternalEnrollment) (ExternalEnrollment, string, error) {
	if operation.OperationID == "" {
		return ExternalEnrollment{}, "", errors.New("store: operation id is required")
	}
	if bootstrap.HostID == "" || bootstrap.WorkspaceID == "" || bootstrap.EnrollmentRevision == "" ||
		bootstrap.OperationID == "" || len(bootstrap.HostSigningPublicKey) == 0 || len(bootstrap.HostPqPublicKey) == 0 {
		return ExternalEnrollment{}, "", errors.New("store: bootstrap enrollment scope is required")
	}
	if bootstrap.HostID != operation.HostID || bootstrap.WorkspaceID != operation.WorkspaceID ||
		bootstrap.EnrollmentRevision != operation.EnrollmentRevision {
		return ExternalEnrollment{}, "", ErrOperationConflict
	}
	return s.replaceHostCredential(ctx, operation, &bootstrap)
}

func (s *Store) replaceHostCredential(ctx context.Context, operation ExternalOperation, bootstrap *ExternalEnrollment) (ExternalEnrollment, string, error) {
	if operation.OperationID == "" {
		return ExternalEnrollment{}, "", errors.New("store: operation id is required")
	}
	if err := s.ensureAdmission(ctx, operation); err != nil {
		return ExternalEnrollment{}, "", err
	}
	tx, err := s.db.Begin(ctx)
	if err != nil {
		return ExternalEnrollment{}, "", fmt.Errorf("begin credential replacement: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	if err := lockHostScope(ctx, tx, operation.HostID); err != nil {
		return ExternalEnrollment{}, "", err
	}
	admitted, err := loadOperationForUpdate(ctx, tx, operation.OperationID)
	if err != nil {
		return ExternalEnrollment{}, "", err
	}
	if admitted.Outcome == OperationCommitted {
		enrollment, loadErr := loadEnrollment(ctx, tx, operation.HostID)
		if loadErr != nil {
			return ExternalEnrollment{}, "", loadErr
		}
		if bootstrap != nil && enrollment.OperationID != bootstrap.OperationID {
			// The committed recovery operation belongs to another enrollment
			// generation or operation; never return an unrelated binding.
			return ExternalEnrollment{}, "", ErrOperationConflict
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalEnrollment{}, "", fmt.Errorf("commit credential replay: %w", err)
		}
		return enrollment, "", nil
	}
	if admitted.Outcome == OperationRefused || admitted.Outcome == OperationExpired || admitted.Outcome == OperationFenced {
		return ExternalEnrollment{}, "", refusedOperationError(admitted)
	}
	if !bytes.Equal(admitted.PayloadDigest, operation.PayloadDigest) {
		return ExternalEnrollment{}, "", ErrOperationConflict
	}
	expired, err := operationAdmissionExpired(ctx, tx, admitted)
	if err != nil {
		return ExternalEnrollment{}, "", err
	}
	if expired {
		if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationExpired, "authorization_expired"); err != nil {
			return ExternalEnrollment{}, "", err
		}
		if err := tx.Commit(ctx); err != nil {
			return ExternalEnrollment{}, "", fmt.Errorf("commit expired operation: %w", err)
		}
		return ExternalEnrollment{}, "", ErrAuthorizationExpired
	}
	if bootstrap != nil {
		// Close the race between the service's pre-check and the bootstrap
		// insert: a host_removed entry may have been persisted for a foreign
		// Host while this recovery authorization was in flight. Re-check the
		// durable removal history inside the same write transaction that would
		// create the enrollment.
		covered, err := targetBootstrapRemovalCovered(ctx, tx, operation.HostID,
			bootstrap.OperationID, admitted.EnrollmentRevision)
		if err != nil {
			return ExternalEnrollment{}, "", err
		}
		if covered {
			if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "host_removed"); err != nil {
				return ExternalEnrollment{}, "", err
			}
			if err := tx.Commit(ctx); err != nil {
				return ExternalEnrollment{}, "", fmt.Errorf("commit bootstrap refusal: %w", err)
			}
			return ExternalEnrollment{}, "", ErrEnrollmentDisabled
		}
	}

	credential, err := newCredential()
	if err != nil {
		return ExternalEnrollment{}, "", err
	}
	var enrollment ExternalEnrollment
	if bootstrap != nil {
		err = scanEnrollment(tx.QueryRow(ctx, `
			INSERT INTO external_enrollments
				(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
				 host_pq_public_key, relay_credential_hash, operation_id, state,
				 current_credential_operation_id, credential_generation)
			VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'enrollment_pending', ?9, 1)
			ON CONFLICT (host_id) DO NOTHING
			RETURNING `+enrollmentColumns,
			bootstrap.HostID, admitted.WorkspaceID, admitted.EnrollmentRevision,
			revisionGeneration(admitted.EnrollmentRevision), bootstrap.HostSigningPublicKey,
			bootstrap.HostPqPublicKey, hashCredential(credential), bootstrap.OperationID,
			admitted.OperationID), &enrollment)
		if errors.Is(err, pgx.ErrNoRows) {
			existing, loadErr := loadEnrollment(ctx, tx, operation.HostID)
			if loadErr != nil {
				return ExternalEnrollment{}, "", loadErr
			}
			if existing.DisabledAt != nil || existing.State == "enrollment_disabled" {
				if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "enrollment_disabled"); err != nil {
					return ExternalEnrollment{}, "", err
				}
				if err := tx.Commit(ctx); err != nil {
					return ExternalEnrollment{}, "", fmt.Errorf("commit bootstrap refusal: %w", err)
				}
				return ExternalEnrollment{}, "", ErrEnrollmentDisabled
			}
			if existing.WorkspaceID != admitted.WorkspaceID ||
				existing.EnrollmentRevision != admitted.EnrollmentRevision ||
				existing.OperationID != bootstrap.OperationID ||
				!bytes.Equal(existing.HostSigningPublicKey, bootstrap.HostSigningPublicKey) ||
				!bytes.Equal(existing.HostPqPublicKey, bootstrap.HostPqPublicKey) {
				if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "revision_mismatch"); err != nil {
					return ExternalEnrollment{}, "", err
				}
				if err := tx.Commit(ctx); err != nil {
					return ExternalEnrollment{}, "", fmt.Errorf("commit bootstrap refusal: %w", err)
				}
				return ExternalEnrollment{}, "", ErrConflict
			}
			// Another recovery authorization for the same enrollment raced
			// the bootstrap. The Host lock serializes the install, so this
			// operation owns the newest credential generation.
			err = scanEnrollment(tx.QueryRow(ctx, `
				UPDATE external_enrollments
				SET relay_credential_hash = ?2, current_credential_operation_id = ?3,
				    credential_generation = credential_generation + 1
				WHERE host_id = ?1 AND workspace_id = ?4 AND enrollment_revision = ?5
				  AND operation_id = ?6 AND disabled_at IS NULL
				  AND state <> 'enrollment_disabled'
				RETURNING `+enrollmentColumns,
				operation.HostID, hashCredential(credential), admitted.OperationID,
				admitted.WorkspaceID, admitted.EnrollmentRevision, bootstrap.OperationID), &enrollment)
			if errors.Is(err, pgx.ErrNoRows) {
				if _, loadErr := loadEnrollment(ctx, tx, operation.HostID); loadErr != nil {
					return ExternalEnrollment{}, "", loadErr
				}
				if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "revision_mismatch"); err != nil {
					return ExternalEnrollment{}, "", err
				}
				if err := tx.Commit(ctx); err != nil {
					return ExternalEnrollment{}, "", fmt.Errorf("commit bootstrap refusal: %w", err)
				}
				return ExternalEnrollment{}, "", ErrConflict
			}
		}
		if err != nil {
			return ExternalEnrollment{}, "", fmt.Errorf("bootstrap host credential: %w", err)
		}
	} else {
		err = scanEnrollment(tx.QueryRow(ctx, `
			UPDATE external_enrollments
			SET relay_credential_hash = ?2, current_credential_operation_id = ?3,
			    credential_generation = credential_generation + 1
			WHERE host_id = ?1 AND workspace_id = ?4 AND enrollment_revision = ?5
			  AND disabled_at IS NULL AND state <> 'enrollment_disabled'
			RETURNING `+enrollmentColumns,
			operation.HostID, hashCredential(credential), admitted.OperationID,
			admitted.WorkspaceID, admitted.EnrollmentRevision), &enrollment)
		if errors.Is(err, pgx.ErrNoRows) {
			if _, loadErr := loadEnrollment(ctx, tx, operation.HostID); loadErr != nil {
				return ExternalEnrollment{}, "", loadErr
			}
			if err := markOperationOutcome(ctx, tx, admitted.OperationID, OperationRefused, "revision_mismatch"); err != nil {
				return ExternalEnrollment{}, "", err
			}
			if err := tx.Commit(ctx); err != nil {
				return ExternalEnrollment{}, "", fmt.Errorf("commit refusal: %w", err)
			}
			return ExternalEnrollment{}, "", ErrConflict
		}
		if err != nil {
			return ExternalEnrollment{}, "", fmt.Errorf("replace host credential: %w", err)
		}
	}
	if _, err := tx.Exec(ctx, `
		UPDATE external_operations
		SET state = 'operation_committed', outcome = 'committed', reason = '',
		    committed_at = (unixepoch()*1000), updated_at = (unixepoch()*1000),
		    credential_issued = true, credential_generation = ?2,
		    credential_operation_id = ?1
		WHERE operation_id = ?1`, admitted.OperationID, enrollment.CredentialGeneration); err != nil {
		return ExternalEnrollment{}, "", fmt.Errorf("record credential replacement outcome: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return ExternalEnrollment{}, "", fmt.Errorf("commit credential replacement: %w", err)
	}
	return enrollment, credential, nil
}

// Operation loads one operation record scoped by operation id only.
func (s *Store) Operation(ctx context.Context, operationID string) (ExternalOperation, error) {
	return loadOperationByID(ctx, s.db, operationID)
}

const operationColumns = `operation_id, authorization_id, purpose, workspace_id, region_id,
	       host_id, payload_digest, state, enrollment_revision, committed_at,
	       authorization_expires_at, expected_workspace_id, expected_enrollment_revision,
	       admitted_at, outcome, reason, updated_at, credential_issued,
	       credential_generation, credential_operation_id`

func scanOperation(row rowScanner, operation *ExternalOperation) error {
	return row.Scan(
		&operation.OperationID, &operation.AuthorizationID, &operation.Purpose,
		&operation.WorkspaceID, &operation.RegionID, &operation.HostID,
		&operation.PayloadDigest, &operation.State, &operation.EnrollmentRevision,
		&operation.CommittedAt, &operation.AuthorizationExpiresAt,
		&operation.ExpectedWorkspaceID, &operation.ExpectedEnrollmentRevision,
		&operation.AdmittedAt, &operation.Outcome, &operation.Reason,
		&operation.UpdatedAt, &operation.CredentialIssued,
		&operation.CredentialGeneration, &operation.CredentialOperationID)
}

func loadOperationByID(ctx context.Context, q querier, operationID string) (ExternalOperation, error) {
	var operation ExternalOperation
	err := scanOperation(q.QueryRow(ctx, `SELECT `+operationColumns+`
		FROM external_operations WHERE operation_id = ?1 /* FOR UPDATE */`, operationID), &operation)
	if errors.Is(err, pgx.ErrNoRows) {
		return ExternalOperation{}, ErrNotFound
	}
	if err != nil {
		return ExternalOperation{}, fmt.Errorf("load operation: %w", err)
	}
	return operation, nil
}

func loadOperationByAuthorization(ctx context.Context, q querier, authorizationID string) (ExternalOperation, error) {
	var operation ExternalOperation
	err := scanOperation(q.QueryRow(ctx, `SELECT `+operationColumns+`
		FROM external_operations WHERE authorization_id = ?1`, authorizationID), &operation)
	if errors.Is(err, pgx.ErrNoRows) {
		return ExternalOperation{}, ErrNotFound
	}
	if err != nil {
		return ExternalOperation{}, fmt.Errorf("load operation: %w", err)
	}
	return operation, nil
}

func loadOperationForUpdate(ctx context.Context, tx pgx.Tx, operationID string) (ExternalOperation, error) {
	var operation ExternalOperation
	err := scanOperation(tx.QueryRow(ctx, `SELECT `+operationColumns+`
		FROM external_operations WHERE operation_id = ?1 /* FOR UPDATE */`, operationID), &operation)
	if errors.Is(err, pgx.ErrNoRows) {
		return ExternalOperation{}, ErrNotFound
	}
	if err != nil {
		return ExternalOperation{}, fmt.Errorf("load operation for mutation: %w", err)
	}
	return operation, nil
}

func lockHostScope(ctx context.Context, tx pgx.Tx, hostID string) error {
	if _, err := tx.Exec(ctx, `SELECT ?1 /* pg_advisory_xact_lock */`, hostID); err != nil {
		return fmt.Errorf("lock host scope: %w", err)
	}
	return nil
}

// operationAdmissionExpired reports an operation that was admitted at or after
// its authorization deadline. An operation admitted before the deadline may
// still commit after it (AC-17 .commit-after-expiry); a later admission is
// fenced instead.
func operationAdmissionExpired(ctx context.Context, tx pgx.Tx, operation ExternalOperation) (bool, error) {
	if operation.AuthorizationExpiresAt == nil {
		return false, nil
	}
	var expired bool
	if err := tx.QueryRow(ctx, `
		SELECT (unixepoch()*1000) >= ?1
		   AND COALESCE(?2, (unixepoch()*1000)) >= ?1`,
		operation.AuthorizationExpiresAt, operation.AdmittedAt).Scan(&expired); err != nil {
		return false, fmt.Errorf("check operation admission deadline: %w", err)
	}
	return expired, nil
}

func markOperationOutcome(ctx context.Context, tx pgx.Tx, operationID, outcome, reason string) error {
	state := "operation_admitted"
	switch outcome {
	case OperationCommitted:
		state = "operation_committed"
	case OperationRefused:
		state = "operation_refused"
	case OperationExpired:
		state = "operation_expired"
	case OperationFenced:
		state = "operation_fenced"
	}
	if _, err := tx.Exec(ctx, `
		UPDATE external_operations
		SET state = ?2, outcome = ?3, reason = ?4, updated_at = (unixepoch()*1000)
		WHERE operation_id = ?1`, operationID, state, outcome, reason); err != nil {
		return fmt.Errorf("record operation outcome: %w", err)
	}
	return nil
}

func refusedOperationError(operation ExternalOperation) error {
	switch operation.Outcome {
	case OperationExpired:
		return ErrAuthorizationExpired
	case OperationFenced:
		return ErrOperationFenced
	case OperationRefused:
		switch operation.Reason {
		case "duplicate_host":
			return ErrDuplicateHost
		case "enrollment_disabled", "host_removed":
			return ErrEnrollmentDisabled
		}
		return ErrOperationRefused
	default:
		return ErrOperationPending
	}
}

func admissionMatches(recorded, incoming ExternalOperation) bool {
	return recorded.OperationID == incoming.OperationID &&
		recorded.AuthorizationID == incoming.AuthorizationID &&
		recorded.Purpose == incoming.Purpose &&
		recorded.WorkspaceID == incoming.WorkspaceID &&
		recorded.HostID == incoming.HostID &&
		recorded.EnrollmentRevision == incoming.EnrollmentRevision &&
		recorded.ExpectedWorkspaceID == incoming.ExpectedWorkspaceID &&
		recorded.ExpectedEnrollmentRevision == incoming.ExpectedEnrollmentRevision &&
		bytes.Equal(recorded.PayloadDigest, incoming.PayloadDigest)
}

func nullableTime(value *time.Time) any {
	if value == nil {
		return nil
	}
	return value.UTC()
}

func newCredential() (string, error) {
	raw := make([]byte, 32)
	if _, err := rand.Read(raw); err != nil {
		return "", fmt.Errorf("generate credential: %w", err)
	}
	return base64.RawURLEncoding.EncodeToString(raw), nil
}

func hashCredential(credential string) []byte {
	sum := sha256.Sum256([]byte(credential))
	return sum[:]
}

// NewOperationID returns a random operation id.
func NewOperationID() string {
	raw := make([]byte, 12)
	if _, err := rand.Read(raw); err != nil {
		panic(fmt.Sprintf("generate operation id: %v", err))
	}
	return "op-" + hex.EncodeToString(raw)
}
