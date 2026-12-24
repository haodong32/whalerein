// Standalone Host enrollment: operator-minted enrollment tokens, the public
// proof-of-possession redemption endpoint's business rules, and the one-time
// per-Host WebSocket credential.
//
// The wire contract is fixed by the Standalone implementation plan §1.1-§1.3:
// a `whalerein://enroll?v=1&access=<origin>&token=<base64url-32-bytes>` URI is
// minted by `whalerein-access enroll-host`, and a Desktop Hub redeems it once
// with a hybrid signature over the documented transcript. Access stores only
// SHA-256 digests: the enrollment token hash and the per-Host relay credential
// hash. No raw token or credential is ever persisted or logged.
package standalone

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/url"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

const (
	// EnrollVersion is the only accepted whalerein://enroll URI version.
	EnrollVersion = 1
	// EnrollTranscriptPrefix is the first line of the signed enrollment
	// transcript. Every following line is "|" + one canonical field.
	EnrollTranscriptPrefix = "whalerein/v1/standalone-host-enroll-v1"
	// EnrollProofWindow is the accepted |now - signedAtUnixMs| window.
	EnrollProofWindow = 5 * time.Minute

	// Enrollment token defaults and caps fixed by the admin wire contract.
	DefaultEnrollmentMaxUses = 1
	MaxEnrollmentMaxUses     = 20
	DefaultEnrollmentTTL     = 10 * time.Minute
	MaxEnrollmentTTL         = 24 * time.Hour

	// RelayCredentialSize is the per-Host WebSocket credential length.
	RelayCredentialSize = 32

	// enrollTokenSize is the 256-bit raw enrollment token size.
	enrollTokenSize = 32
	// AuthorityIDPrefix domain-separates the opaque Standalone authority id.
	AuthorityIDPrefix = "whalerein/standalone-authority/v1"
)

// Enrollment failures. The public endpoint maps these to the documented
// 401/409/410/429/400 responses; nothing here discloses a token, hash or key.
var (
	ErrTokenInvalid = errors.New("enrollment token invalid")
	ErrTokenExpired = errors.New("enrollment token expired")
	ErrTokenUsed    = errors.New("enrollment token already used")
)

// InvalidRequestError reports a rejected field or proof. Its message is a
// fixed, client-safe explanation and never echoes submitted secrets.
type InvalidRequestError struct{ Message string }

func (e *InvalidRequestError) Error() string { return e.Message }

// RateLimitedError reports a tripped per-client-IP enrollment limiter.
type RateLimitedError struct{ RetryAfter time.Duration }

func (e *RateLimitedError) Error() string { return "enrollment rate limited" }

func invalidf(format string, args ...any) error {
	return &InvalidRequestError{Message: fmt.Sprintf(format, args...)}
}

// EnrollmentToken is the admin-plane response of one minted token. Token is the
// only time the raw enrollment secret leaves Access.
type EnrollmentToken struct {
	TokenID         string `json:"tokenId"`
	Token           string `json:"token"`
	EnrollURI       string `json:"enrollUri"`
	AccessOrigin    string `json:"accessOrigin"`
	MaxUses         int    `json:"maxUses"`
	ExpiresAtUnixMs int64  `json:"expiresAtUnixMs"`
}

// EnrollRequest is the Hub's proof-of-possession submission. Field names match
// the public JSON contract.
type EnrollRequest struct {
	Token           string `json:"token"`
	HostID          string `json:"hostId"`
	DisplayName     string `json:"displayName"`
	OSFamily        string `json:"osFamily"`
	HybridPublicKey string `json:"hybridPublicKey"`
	Fingerprint     string `json:"fingerprint"`
	SignedAtUnixMs  int64  `json:"signedAtUnixMs"`
	Signature       string `json:"signature"`
}

// EnrollResponse is returned exactly once, after the enrollment token is
// consumed. RelayCredential is the Host's WebSocket bearer secret; Access only
// keeps its SHA-256.
type EnrollResponse struct {
	HostID          string `json:"hostId"`
	AccessOrigin    string `json:"accessOrigin"`
	WSURL           string `json:"wsUrl"`
	AuthorityID     string `json:"authorityId"`
	RelayCredential string `json:"relayCredential"`
}

// EnrollmentStore is the durable seam the enrollment service needs. *store.Store
// implements it against the node-local SQLite database.
type EnrollmentStore interface {
	CreateStandaloneEnrollmentToken(ctx context.Context, tokenID string, tokenHash []byte, maxUses int, expiresAt, createdAt time.Time) (store.StandaloneEnrollmentToken, error)
	// RedeemStandaloneEnrollmentTokenAndEnrollHost consumes one use of the
	// token and writes the Host row in one durable transaction. The two writes
	// must succeed or fail together so a retryable storage failure never spends
	// the operator's one-time code without admitting the Host.
	RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx context.Context, tokenHash []byte, at time.Time, enrollment store.StandaloneHostEnrollment) (store.StandaloneEnrollmentToken, error)
}

// EnrollmentDeps wires the enrollment service.
type EnrollmentDeps struct {
	Store EnrollmentStore
	// PublicURL is the validated Access public URL; its origin is copied into
	// enrollment URIs and responses.
	PublicURL string
	// WSURL is the advertised WebSocket endpoint. Empty derives
	// ws(s)://<origin>/v1/ws from PublicURL.
	WSURL   string
	Now     func() time.Time
	Random  io.Reader
	Limiter *Limiter
}

// EnrollmentService mints enrollment tokens and redeems them exactly once.
type EnrollmentService struct {
	store          EnrollmentStore
	origin         string
	wsURL          string
	authorityID    string
	now            func() time.Time
	random         io.Reader
	limiter        *Limiter
	onHostEnrolled func(hostID string)
}

// SetOnHostEnrolled installs a post-enrollment hook (used to kick superseded
// live WebSocket sessions when an existing host_id re-enrolls).
func (s *EnrollmentService) SetOnHostEnrolled(fn func(hostID string)) {
	s.onHostEnrolled = fn
}

// NewEnrollment validates the advertised origin and builds the service.
func NewEnrollment(deps EnrollmentDeps) (*EnrollmentService, error) {
	if deps.Store == nil {
		return nil, errors.New("standalone: enrollment store is required")
	}
	origin, err := AccessOrigin(deps.PublicURL)
	if err != nil {
		return nil, err
	}
	wsURL := strings.TrimRight(strings.TrimSpace(deps.WSURL), "/")
	if wsURL == "" {
		wsURL = deriveWSURL(origin)
	}
	if deps.Now == nil {
		deps.Now = func() time.Time { return time.Now().UTC() }
	}
	if deps.Random == nil {
		deps.Random = rand.Reader
	}
	if deps.Limiter == nil {
		deps.Limiter = NewLimiter(DefaultLimiterRatePerSecond, DefaultLimiterBurst, nil)
	}
	return &EnrollmentService{
		store:       deps.Store,
		origin:      origin,
		wsURL:       wsURL,
		authorityID: authorityID(origin),
		now:         deps.Now,
		random:      deps.Random,
		limiter:     deps.Limiter,
	}, nil
}

// AccessOrigin normalizes a configured public URL to the absolute http(s)
// origin embedded in enrollment URIs and responses. A URL with a path is
// accepted but its path, query and fragment are dropped because the contract
// carries an origin only. Credentials are rejected: a URI handed to an
// operator must never disclose a deployment secret.
func AccessOrigin(publicURL string) (string, error) {
	parsed, err := url.Parse(strings.TrimSpace(publicURL))
	if err != nil || parsed.Host == "" || (parsed.Scheme != "http" && parsed.Scheme != "https") {
		return "", errors.New("standalone: public_url must be an absolute http(s) URL")
	}
	if parsed.User != nil {
		return "", errors.New("standalone: public_url must not embed credentials")
	}
	return parsed.Scheme + "://" + parsed.Host, nil
}

// AccessOrigin returns the validated origin embedded in enrollment URIs.
func (s *EnrollmentService) AccessOrigin() string {
	if s == nil {
		return ""
	}
	return s.origin
}

// WSURL returns the advertised WebSocket endpoint.
func (s *EnrollmentService) WSURL() string {
	if s == nil {
		return ""
	}
	return s.wsURL
}

// deriveWSURL turns an Access origin into the WebSocket endpoint a Host uses.
func deriveWSURL(origin string) string {
	scheme := "ws"
	if strings.HasPrefix(origin, "https://") {
		scheme = "wss"
	}
	return scheme + "://" + strings.TrimPrefix(strings.TrimPrefix(origin, "https://"), "http://") + "/v1/ws"
}

// authorityID returns a stable, opaque id for this Standalone Access authority.
// It is derived from the public origin because Standalone mode has no account
// service to name one.
func authorityID(origin string) string {
	digest := sha256.Sum256([]byte(AuthorityIDPrefix + "\n" + origin))
	return hex.EncodeToString(digest[:])
}

// EnrollURIPrefix is the fixed scheme and host of the enrollment URI.
const EnrollURIPrefix = "whalerein://enroll?"

// EnrollmentURI renders the one-line enrollment URI for a raw token.
func EnrollmentURI(origin, token string) string {
	return fmt.Sprintf("%sv=%d&access=%s&token=%s",
		EnrollURIPrefix, EnrollVersion, url.QueryEscape(origin), url.QueryEscape(token))
}

// CreateToken mints one enrollment token. maxUses <= 0 selects the default and
// values above the cap are clamped; ttl <= 0 selects the default and values
// above the cap are clamped, so the admin API can never widen the documented
// bounds. Only the SHA-256 of the token is stored.
func (s *EnrollmentService) CreateToken(ctx context.Context, maxUses int, ttl time.Duration) (EnrollmentToken, error) {
	if maxUses < 0 || ttl < 0 {
		return EnrollmentToken{}, invalidf("maxUses and ttlSeconds must not be negative")
	}
	if maxUses == 0 {
		maxUses = DefaultEnrollmentMaxUses
	}
	if maxUses > MaxEnrollmentMaxUses {
		maxUses = MaxEnrollmentMaxUses
	}
	if ttl == 0 {
		ttl = DefaultEnrollmentTTL
	}
	if ttl > MaxEnrollmentTTL {
		ttl = MaxEnrollmentTTL
	}
	raw := make([]byte, enrollTokenSize)
	if _, err := io.ReadFull(s.random, raw); err != nil {
		return EnrollmentToken{}, fmt.Errorf("mint enrollment token: %w", err)
	}
	tokenIDRaw := make([]byte, 16)
	if _, err := io.ReadFull(s.random, tokenIDRaw); err != nil {
		return EnrollmentToken{}, fmt.Errorf("mint enrollment token id: %w", err)
	}
	now := s.now()
	token := base64.RawURLEncoding.EncodeToString(raw)
	hash := sha256.Sum256([]byte(token))
	created, err := s.store.CreateStandaloneEnrollmentToken(ctx, hex.EncodeToString(tokenIDRaw),
		hash[:], maxUses, now.Add(ttl), now)
	if err != nil {
		return EnrollmentToken{}, fmt.Errorf("create enrollment token: %w", err)
	}
	return EnrollmentToken{
		TokenID:         created.TokenID,
		Token:           token,
		EnrollURI:       EnrollmentURI(s.origin, token),
		AccessOrigin:    s.origin,
		MaxUses:         created.MaxUses,
		ExpiresAtUnixMs: created.ExpiresAt.UnixMilli(),
	}, nil
}

// EnrollMessage builds the exact UTF-8 transcript a Hub signs. It is exported
// so cross-component tests and documentation can pin the same bytes.
func EnrollMessage(accessOrigin, hostID, fingerprint, hybridPublicKey string, signedAtUnixMs int64) []byte {
	return []byte(fmt.Sprintf("%s\n|%s\n|%s\n|%s\n|%s\n|%d",
		EnrollTranscriptPrefix, accessOrigin, hostID, fingerprint, hybridPublicKey, signedAtUnixMs))
}

// Enroll redeems one enrollment token and registers the Host. Verification runs
// before redemption so a bad proof never consumes a token; the redemption itself
// commits together with the Host row, so concurrent submissions of a --uses 1
// token yield exactly one success and a transient storage failure leaves the
// code redeemable for the Hub's retry.
func (s *EnrollmentService) Enroll(ctx context.Context, clientKey string, request EnrollRequest) (EnrollResponse, error) {
	if retryAfter, ok := s.limiter.Allow(clientKey); !ok {
		return EnrollResponse{}, &RateLimitedError{RetryAfter: retryAfter}
	}
	proof, err := s.verifyEnrollment(request)
	if err != nil {
		return EnrollResponse{}, err
	}
	now := s.now()
	// Mint the one-time credential before the durable transaction so a random
	// source failure cannot consume the code either.
	relayCredential, err := s.issueRelayCredential()
	if err != nil {
		return EnrollResponse{}, err
	}
	relayHash := sha256.Sum256([]byte(relayCredential))
	if _, err := s.store.RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, proof.tokenHash, now,
		store.StandaloneHostEnrollment{
			HostID:              proof.hostID,
			Fingerprint:         proof.fingerprint,
			DisplayName:         proof.displayName,
			OSFamily:            proof.osFamily,
			HybridPublicKey:     proof.publicKey,
			RelayCredentialHash: relayHash[:],
			At:                  now,
		}); err != nil {
		switch {
		case errors.Is(err, store.ErrStandaloneTokenInvalid):
			return EnrollResponse{}, ErrTokenInvalid
		case errors.Is(err, store.ErrStandaloneTokenExpired):
			return EnrollResponse{}, ErrTokenExpired
		case errors.Is(err, store.ErrStandaloneTokenUsed):
			return EnrollResponse{}, ErrTokenUsed
		default:
			return EnrollResponse{}, err
		}
	}
	if s.onHostEnrolled != nil {
		s.onHostEnrolled(proof.hostID)
	}
	return EnrollResponse{
		HostID:          proof.hostID,
		AccessOrigin:    s.origin,
		WSURL:           s.wsURL,
		AuthorityID:     s.authorityID,
		RelayCredential: relayCredential,
	}, nil
}

// enrollmentProof is the fully validated submission.
type enrollmentProof struct {
	tokenHash   []byte
	hostID      string
	displayName string
	osFamily    string
	fingerprint string
	publicKey   []byte
}

// verifyEnrollment validates every field, the proof window, the fingerprint
// binding and the hybrid signature over the canonical transcript. Nothing it
// rejects is persisted.
func (s *EnrollmentService) verifyEnrollment(request EnrollRequest) (enrollmentProof, error) {
	rawToken, err := base64.RawURLEncoding.DecodeString(strings.TrimSpace(request.Token))
	if err != nil || len(rawToken) != enrollTokenSize {
		return enrollmentProof{}, invalidf("token must be base64url-encoded %d bytes", enrollTokenSize)
	}
	if !identifier.ValidHostID(request.HostID) {
		return enrollmentProof{}, invalidf("hostId is not a routable host id")
	}
	if !validDirectoryText(request.DisplayName, 64) {
		return enrollmentProof{}, invalidf("displayName must be at most 64 bytes of valid UTF-8 without control characters")
	}
	if !validDirectoryText(request.OSFamily, 16) {
		return enrollmentProof{}, invalidf("osFamily must be at most 16 bytes of valid UTF-8 without control characters")
	}
	publicKey, err := base64.StdEncoding.DecodeString(request.HybridPublicKey)
	if err != nil || len(publicKey) != identity.PublicKeySize {
		return enrollmentProof{}, invalidf("hybridPublicKey must be standard base64 of %d bytes", identity.PublicKeySize)
	}
	if identity.Fingerprint(publicKey) != request.Fingerprint {
		return enrollmentProof{}, invalidf("fingerprint does not match hybridPublicKey")
	}
	if request.SignedAtUnixMs <= 0 {
		return enrollmentProof{}, invalidf("signedAtUnixMs is required")
	}
	signedAt := time.UnixMilli(request.SignedAtUnixMs)
	now := s.now()
	if signedAt.Before(now.Add(-EnrollProofWindow)) || signedAt.After(now.Add(EnrollProofWindow)) {
		return enrollmentProof{}, invalidf("signedAtUnixMs is outside the %s proof window", EnrollProofWindow)
	}
	signature, err := base64.StdEncoding.DecodeString(request.Signature)
	if err != nil || len(signature) != identity.SignatureSize {
		return enrollmentProof{}, invalidf("signature must be standard base64 of %d bytes", identity.SignatureSize)
	}
	message := EnrollMessage(s.origin, request.HostID, request.Fingerprint, request.HybridPublicKey, request.SignedAtUnixMs)
	if !identity.Verify(publicKey, message, signature) {
		return enrollmentProof{}, invalidf("signature does not prove possession of hybridPublicKey")
	}
	tokenHash := sha256.Sum256([]byte(strings.TrimSpace(request.Token)))
	return enrollmentProof{
		tokenHash:   tokenHash[:],
		hostID:      request.HostID,
		displayName: request.DisplayName,
		osFamily:    request.OSFamily,
		fingerprint: request.Fingerprint,
		publicKey:   publicKey,
	}, nil
}

// issueRelayCredential generates the per-Host WebSocket secret. The caller
// returns it once and stores only its SHA-256.
func (s *EnrollmentService) issueRelayCredential() (string, error) {
	raw := make([]byte, RelayCredentialSize)
	if _, err := io.ReadFull(s.random, raw); err != nil {
		return "", fmt.Errorf("mint relay credential: %w", err)
	}
	return base64.RawURLEncoding.EncodeToString(raw), nil
}

// validDirectoryText mirrors the store's Host directory bounds so a rejected
// enrollment is a 400 before any database work. The store re-validates.
func validDirectoryText(value string, maxBytes int) bool {
	if len(value) > maxBytes || !utf8.ValidString(value) {
		return false
	}
	for _, character := range value {
		if unicode.IsControl(character) {
			return false
		}
	}
	return true
}
