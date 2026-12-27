package store

import (
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// Standalone (self-hosted) Host enrollment state and the fail-closed Host
// whitelist. External account mode never writes these rows: it owns
// external_enrollments and its own per-enrollment credential.
var (
	// ErrStandaloneTokenInvalid reports an unknown enrollment token. It is
	// deliberately distinct from the used/expired states because the wire
	// contract exposes 401/409/410 to the enrolling Hub.
	ErrStandaloneTokenInvalid = errors.New("standalone enrollment token invalid")
	// ErrStandaloneTokenExpired reports a token past its expiry deadline.
	ErrStandaloneTokenExpired = errors.New("standalone enrollment token expired")
	// ErrStandaloneTokenUsed reports a token whose bounded uses are exhausted.
	ErrStandaloneTokenUsed = errors.New("standalone enrollment token used")
)

// StandaloneEnrollmentToken is one operator-minted Host enrollment token. Only
// the SHA-256 of the raw token is ever stored.
type StandaloneEnrollmentToken struct {
	TokenID       string
	TokenHash     []byte
	UsesRemaining int
	MaxUses       int
	ExpiresAt     time.Time
	CreatedAt     time.Time
	LastUsedAt    *time.Time
}

// StandaloneHostEnrollment is the row an enrolling Hub writes after proving
// possession of its hybrid identity. The one-time-visible relay credential is
// passed as its hash only.
type StandaloneHostEnrollment struct {
	HostID              string
	Fingerprint         string
	DisplayName         string
	OSFamily            string
	HybridPublicKey     []byte
	RelayCredentialHash []byte
	At                  time.Time
}

// StandaloneHostCredential is the WebSocket admission material for a Standalone
// Host. RelayCredentialHash is the SHA-256 of the per-Host credential returned
// once by enrollment; plaintext is never stored.
type StandaloneHostCredential struct {
	HostID              string
	RelayCredentialHash []byte
	DisabledAt          *time.Time
}

// StandaloneHost is one admin-plane Host row. DeviceCount counts active
// device-to-host grants; online presence is supplied by the WebSocket
// registry, not by the store.
type StandaloneHost struct {
	HostID      string
	DisplayName string
	Fingerprint string
	DisabledAt  *time.Time
	UpdatedAt   time.Time
	DeviceCount int
}

// StandaloneDevice is one Host-scoped paired device row.
type StandaloneDevice struct {
	DeviceID string
	HostID   string
	Revoked  bool
}

const standaloneTokenColumns = `token_id, token_hash, uses_remaining, max_uses, expires_at, created_at, last_used_at`

func scanStandaloneToken(row interface{ Scan(...any) error }) (StandaloneEnrollmentToken, error) {
	var token StandaloneEnrollmentToken
	err := row.Scan(&token.TokenID, &token.TokenHash, &token.UsesRemaining, &token.MaxUses,
		&token.ExpiresAt, &token.CreatedAt, &token.LastUsedAt)
	if err != nil {
		return StandaloneEnrollmentToken{}, err
	}
	return token, nil
}

// CreateStandaloneEnrollmentToken stores one enrollment token hash. The raw
// token never reaches the store.
func (s *Store) CreateStandaloneEnrollmentToken(ctx context.Context, tokenID string, tokenHash []byte, maxUses int, expiresAt, createdAt time.Time) (StandaloneEnrollmentToken, error) {
	if tokenID == "" || len(tokenHash) != sha256.Size {
		return StandaloneEnrollmentToken{}, errors.New("standalone enrollment token: token id and 32-byte hash are required")
	}
	if maxUses < 1 {
		return StandaloneEnrollmentToken{}, errors.New("standalone enrollment token: max uses must be positive")
	}
	if createdAt.IsZero() {
		createdAt = time.Now().UTC()
	}
	cmd, err := s.poolExec(ctx, `
		INSERT INTO standalone_host_enrollment_tokens
			(token_id, token_hash, uses_remaining, max_uses, expires_at, created_at)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6)`,
		tokenID, tokenHash, maxUses, maxUses, expiresAt.UnixMilli(), createdAt.UnixMilli())
	if err != nil {
		return StandaloneEnrollmentToken{}, fmt.Errorf("create standalone enrollment token: %w", err)
	}
	if cmd.RowsAffected() == 0 {
		return StandaloneEnrollmentToken{}, ErrConflict
	}
	return s.loadStandaloneEnrollmentToken(ctx, tokenID)
}

// loadStandaloneEnrollmentToken reads one token row by id.
func (s *Store) loadStandaloneEnrollmentToken(ctx context.Context, tokenID string) (StandaloneEnrollmentToken, error) {
	token, err := scanStandaloneToken(s.poolQueryRow(ctx, `
		SELECT `+standaloneTokenColumns+`
		FROM standalone_host_enrollment_tokens WHERE token_id = ?1`, tokenID))
	if err != nil {
		return StandaloneEnrollmentToken{}, wrapRequestScan(err)
	}
	return token, nil
}

// redeemStandaloneEnrollmentToken implements the one-statement redemption and
// the fail-closed state classification for the enrollment transaction. Exactly
// one concurrent caller can win the last use: the UPDATE only matches a row
// that is unexpired and still has uses. A losing caller is told whether the
// token is unknown, expired or exhausted so the public endpoint can map
// 401/410/409 without a second authoritative write.
func redeemStandaloneEnrollmentToken(ctx context.Context, tx pgx.Tx, tokenHash []byte, at time.Time) (StandaloneEnrollmentToken, error) {
	if len(tokenHash) != sha256.Size {
		return StandaloneEnrollmentToken{}, ErrStandaloneTokenInvalid
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	token, err := scanStandaloneToken(tx.QueryRow(ctx, `
		UPDATE standalone_host_enrollment_tokens
		SET uses_remaining = uses_remaining - 1, last_used_at = ?2
		WHERE token_hash = ?1 AND uses_remaining > 0 AND expires_at > ?2
		RETURNING `+standaloneTokenColumns, tokenHash, at.UnixMilli()))
	if err == nil {
		return token, nil
	}
	if !errors.Is(err, pgx.ErrNoRows) {
		return StandaloneEnrollmentToken{}, fmt.Errorf("redeem standalone enrollment token: %w", err)
	}
	// The UPDATE matched nothing. One read distinguishes an unknown token from
	// an expired or exhausted one; the row never mutates between those states
	// in the other direction.
	current, loadErr := scanStandaloneToken(tx.QueryRow(ctx, `
		SELECT `+standaloneTokenColumns+`
		FROM standalone_host_enrollment_tokens WHERE token_hash = ?1`, tokenHash))
	if loadErr != nil {
		if errors.Is(wrapRequestScan(loadErr), ErrNotFound) {
			return StandaloneEnrollmentToken{}, ErrStandaloneTokenInvalid
		}
		return StandaloneEnrollmentToken{}, fmt.Errorf("redeem standalone enrollment token: %w", loadErr)
	}
	if !current.ExpiresAt.After(at) {
		return current, ErrStandaloneTokenExpired
	}
	return current, ErrStandaloneTokenUsed
}

// RedeemStandaloneEnrollmentTokenAndEnrollHost is the only way to enroll a
// Standalone Host. It consumes one use of an operator enrollment token and
// upserts the Host row in one transaction: the one-time code and the Host row it
// pays for commit together, so a retryable storage failure (a busy or full disk,
// documented as retryable) leaves the code redeemable and the Hub can retry the
// same submission instead of spending the code and answering token_used with no
// Host admitted. A repeat enrollment with a fresh operator-minted token is a
// deliberate re-enrollment and replaces the previous identity.
func (s *Store) RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx context.Context, tokenHash []byte, at time.Time, enrollment StandaloneHostEnrollment) (StandaloneEnrollmentToken, error) {
	// Validate every durable field and the token digest before a transaction
	// opens: a rejected submission must never spend the code.
	if err := validateStandaloneHostEnrollment(enrollment); err != nil {
		return StandaloneEnrollmentToken{}, err
	}
	if len(tokenHash) != sha256.Size {
		return StandaloneEnrollmentToken{}, ErrStandaloneTokenInvalid
	}
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return StandaloneEnrollmentToken{}, fmt.Errorf("begin standalone enrollment: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()
	token, err := redeemStandaloneEnrollmentToken(ctx, tx, tokenHash, at)
	if err != nil {
		return token, err
	}
	if err := enrollStandaloneHost(ctx, tx, enrollment); err != nil {
		return StandaloneEnrollmentToken{}, err
	}
	if err := tx.Commit(ctx); err != nil {
		return StandaloneEnrollmentToken{}, fmt.Errorf("commit standalone enrollment: %w", err)
	}
	return token, nil
}

// validateStandaloneHostEnrollment checks every value the Host upsert persists
// so the enrollment transaction rejects invalid metadata before touching the
// database.
func validateStandaloneHostEnrollment(enrollment StandaloneHostEnrollment) error {
	if enrollment.HostID == "" {
		return errors.New("enroll host: host id is required")
	}
	if len(enrollment.HybridPublicKey) != identity.PublicKeySize {
		return fmt.Errorf("enroll host: hybrid public key must be %d bytes", identity.PublicKeySize)
	}
	if len(enrollment.RelayCredentialHash) != sha256.Size {
		return errors.New("enroll host: relay credential hash must be a 32-byte digest")
	}
	if !validHostDirectoryText(enrollment.DisplayName, maxHostDisplayNameBytes) ||
		!validHostDirectoryText(enrollment.OSFamily, maxHostOSFamilyBytes) {
		return fmt.Errorf("enroll host: invalid directory metadata: %w", ErrInvalidHostDirectory)
	}
	return nil
}

// enrollStandaloneHost performs the single-statement Host upsert inside the
// enrollment transaction so the pinned hybrid identity, the per-Host relay
// credential hash, the directory metadata and the cleared disabled marker
// commit together with the token use.
func enrollStandaloneHost(ctx context.Context, tx pgx.Tx, enrollment StandaloneHostEnrollment) error {
	at := enrollment.At
	if at.IsZero() {
		at = time.Now().UTC()
	}
	classicalKey := enrollment.HybridPublicKey[:ed25519.PublicKeySize]
	atMillis := at.UnixMilli()
	// Re-enrolling a Standalone Host with a rotated hybrid identity invalidates
	// Device grants paired to the previous Host cryptographic key. Same-key
	// re-enrollment (credential refresh or re-enable) preserves existing grants.
	if _, err := tx.Exec(ctx, `
		UPDATE grants
		SET revoked_at = ?2,
			updated_at = ?2,
			revocation_generation = revocation_generation + 1
		WHERE host_id = ?1
			AND enrollment_generation = 0
			AND revoked_at IS NULL
			AND EXISTS (
				SELECT 1 FROM hosts h
				WHERE h.host_id = ?1
					AND length(h.hybrid_authorization_public_key) > 0
					AND h.hybrid_authorization_public_key != ?3
			)`,
		enrollment.HostID, atMillis, enrollment.HybridPublicKey); err != nil {
		return fmt.Errorf("enroll host revoke rotated grants: %w", err)
	}
	if _, err := tx.Exec(ctx, `
		INSERT INTO hosts (
			host_id, fingerprint, protocol_version, created_at, updated_at,
			authorization_public_key, display_name, os_family,
			hybrid_authorization_public_key, relay_credential_hash, disabled_at)
		VALUES (?1, ?2, 0, ?3, ?3, ?4, ?5, ?6, ?7, ?8, NULL)
		ON CONFLICT (host_id) DO UPDATE SET
			fingerprint = excluded.fingerprint,
			updated_at = excluded.updated_at,
			authorization_public_key = excluded.authorization_public_key,
			display_name = excluded.display_name,
			os_family = excluded.os_family,
			hybrid_authorization_public_key = excluded.hybrid_authorization_public_key,
			relay_credential_hash = excluded.relay_credential_hash,
			disabled_at = NULL`,
		enrollment.HostID, enrollment.Fingerprint, atMillis,
		classicalKey, enrollment.DisplayName, enrollment.OSFamily,
		enrollment.HybridPublicKey, enrollment.RelayCredentialHash); err != nil {
		return fmt.Errorf("enroll host: %w", err)
	}
	return nil
}

// StandaloneHostCredential reads the WebSocket admission material for a Host.
// A missing row returns ErrNotFound; a disabled row is returned with DisabledAt
// set so the auth service can reject it without a second query.
func (s *Store) StandaloneHostCredential(ctx context.Context, hostID string) (StandaloneHostCredential, error) {
	if hostID == "" {
		return StandaloneHostCredential{}, ErrNotFound
	}
	var credential StandaloneHostCredential
	err := s.poolQueryRow(ctx, `
		SELECT host_id, relay_credential_hash, disabled_at
		FROM hosts WHERE host_id = ?1`, hostID).Scan(
		&credential.HostID, &credential.RelayCredentialHash, &credential.DisabledAt)
	if err != nil {
		return StandaloneHostCredential{}, wrapRequestScan(err)
	}
	return credential, nil
}

// ListStandaloneHosts returns every Host row for the admin plane, ordered by
// host id so a snapshot is deterministic. It never exposes credential material.
// DeviceCount counts active device-to-host grants through the canonical
// grant_authority rule, so a disabled Host (or an unconfirmed pairing) does not
// report its preserved grants as active while its grants remain unrevoked for a
// later same-key re-enrollment.
func (s *Store) ListStandaloneHosts(ctx context.Context) ([]StandaloneHost, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT h.host_id, h.display_name, h.fingerprint, h.disabled_at, h.updated_at,
			(SELECT COUNT(*) FROM grant_authority g
			 WHERE g.host_id = h.host_id AND g.active)
		FROM hosts h
		ORDER BY h.host_id`)
	if err != nil {
		return nil, fmt.Errorf("list standalone hosts: %w", err)
	}
	defer rows.Close()
	var hosts []StandaloneHost
	for rows.Next() {
		var host StandaloneHost
		if err := rows.Scan(&host.HostID, &host.DisplayName, &host.Fingerprint,
			&host.DisabledAt, &host.UpdatedAt, &host.DeviceCount); err != nil {
			return nil, fmt.Errorf("list standalone hosts: %w", err)
		}
		hosts = append(hosts, host)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list standalone hosts: %w", err)
	}
	return hosts, nil
}

// StandaloneHostCount reports how many Host rows exist. Startup uses it to log
// the first-run enrollment hint exactly when no Host has enrolled yet.
func (s *Store) StandaloneHostCount(ctx context.Context) (int, error) {
	var count int
	if err := s.poolQueryRow(ctx, `SELECT COUNT(*) FROM hosts`).Scan(&count); err != nil {
		return 0, fmt.Errorf("count hosts: %w", err)
	}
	return count, nil
}

// DisableStandaloneHost marks a Host revoked. It is idempotent: a second call
// keeps the first disabled timestamp and returns it. A missing row returns
// ErrNotFound.
func (s *Store) DisableStandaloneHost(ctx context.Context, hostID string, at time.Time) (time.Time, error) {
	if hostID == "" {
		return time.Time{}, ErrNotFound
	}
	if at.IsZero() {
		at = time.Now().UTC()
	}
	var disabledAt time.Time
	err := s.poolQueryRow(ctx, `
		UPDATE hosts SET disabled_at = COALESCE(disabled_at, ?2), updated_at = (unixepoch()*1000)
		WHERE host_id = ?1
		RETURNING disabled_at`, hostID, at.UnixMilli()).Scan(&disabledAt)
	if err != nil {
		return time.Time{}, wrapRequestScan(err)
	}
	return disabledAt.UTC(), nil
}

// EnableStandaloneHost clears a Host revocation. Enrollment of the same Host
// with a fresh operator token also clears it; this method exists for explicit
// administration and tests.
func (s *Store) EnableStandaloneHost(ctx context.Context, hostID string) error {
	if hostID == "" {
		return ErrNotFound
	}
	cmd, err := s.poolExec(ctx, `
		UPDATE hosts SET disabled_at = NULL, updated_at = (unixepoch()*1000)
		WHERE host_id = ?1`, hostID)
	if err != nil {
		return fmt.Errorf("enable standalone host: %w", err)
	}
	if cmd.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

// ListStandaloneDevices returns the paired devices of one Host, or of every
// Host when hostID is empty. Access stores no device display name or platform in
// Standalone mode, so callers report those fields empty rather than inventing
// values. Revoked reports the Host-scoped grant state.
func (s *Store) ListStandaloneDevices(ctx context.Context, hostID string) ([]StandaloneDevice, error) {
	rows, err := s.poolQuery(ctx, `
		SELECT g.device_id, g.host_id, g.revoked_at
		FROM grants g
		WHERE (?1 = '' OR g.host_id = ?1)
		ORDER BY g.host_id, g.device_id`, hostID)
	if err != nil {
		return nil, fmt.Errorf("list standalone devices: %w", err)
	}
	defer rows.Close()
	var devices []StandaloneDevice
	for rows.Next() {
		var device StandaloneDevice
		var revokedAt *time.Time
		if err := rows.Scan(&device.DeviceID, &device.HostID, &revokedAt); err != nil {
			return nil, fmt.Errorf("list standalone devices: %w", err)
		}
		device.Revoked = revokedAt != nil
		devices = append(devices, device)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list standalone devices: %w", err)
	}
	return devices, nil
}

// DeleteExpiredStandaloneEnrollmentTokens removes Standalone Host enrollment
// tokens that expired at or before the retention cutoff in bounded batches.
func (s *Store) DeleteExpiredStandaloneEnrollmentTokens(ctx context.Context, before time.Time) (int64, error) {
	cmd, err := s.db.Exec(ctx, `
		DELETE FROM standalone_host_enrollment_tokens
		WHERE token_id IN (
			SELECT token_id FROM standalone_host_enrollment_tokens
			WHERE expires_at <= ?1
			ORDER BY expires_at
			LIMIT ?2
		)`, before.UnixMilli(), CleanupBatchSize)
	if err != nil {
		return 0, fmt.Errorf("delete expired standalone enrollment tokens: %w", err)
	}
	return cmd.RowsAffected(), nil
}
