package standalone

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

// fakeEnrollmentStore records enrollment writes without a database.
type fakeEnrollmentStore struct {
	createCalls int
	redeemCalls int
	enrollCalls int
	created     store.StandaloneEnrollmentToken
	enrolled    []store.StandaloneHostEnrollment
	createErr   error
	redeemErr   error
	enrollErr   error
}

func (f *fakeEnrollmentStore) CreateStandaloneEnrollmentToken(_ context.Context, tokenID string, tokenHash []byte, maxUses int, expiresAt, createdAt time.Time) (store.StandaloneEnrollmentToken, error) {
	f.createCalls++
	if f.createErr != nil {
		return store.StandaloneEnrollmentToken{}, f.createErr
	}
	f.created = store.StandaloneEnrollmentToken{
		TokenID: tokenID, TokenHash: tokenHash, UsesRemaining: maxUses,
		MaxUses: maxUses, ExpiresAt: expiresAt, CreatedAt: createdAt,
	}
	return f.created, nil
}

func (f *fakeEnrollmentStore) RedeemStandaloneEnrollmentToken(_ context.Context, tokenHash []byte, at time.Time) (store.StandaloneEnrollmentToken, error) {
	f.redeemCalls++
	if f.redeemErr != nil {
		return store.StandaloneEnrollmentToken{}, f.redeemErr
	}
	return store.StandaloneEnrollmentToken{TokenHash: tokenHash, UsesRemaining: 0, MaxUses: 1, ExpiresAt: at.Add(time.Minute)}, nil
}

func (f *fakeEnrollmentStore) EnrollStandaloneHost(_ context.Context, enrollment store.StandaloneHostEnrollment) error {
	f.enrollCalls++
	if f.enrollErr != nil {
		return f.enrollErr
	}
	f.enrolled = append(f.enrolled, enrollment)
	return nil
}

// failingReader simulates crypto/rand unavailability.
type failingReader struct{}

func (failingReader) Read([]byte) (int, error) { return 0, errors.New("no random source") }

type enrollFixture struct {
	service     *EnrollmentService
	store       *fakeEnrollmentStore
	now         time.Time
	publicKey   []byte
	privateKey  ed25519.PrivateKey
	fingerprint string
}

func newEnrollFixture(t *testing.T, publicURL string) *enrollFixture {
	t.Helper()
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	fakeStore := &fakeEnrollmentStore{}
	service, err := NewEnrollment(EnrollmentDeps{
		Store:     fakeStore,
		PublicURL: publicURL,
		Now:       func() time.Time { return now },
		Limiter:   NewLimiter(100, 1000, func() time.Time { return now }),
	})
	if err != nil {
		t.Fatalf("new enrollment: %v", err)
	}
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	key := testfixture.PublicKey(public)
	return &enrollFixture{
		service: service, store: fakeStore, now: now,
		publicKey: key, privateKey: private, fingerprint: identity.Fingerprint(key),
	}
}

// request builds a valid Hub enrollment submission for the fixture origin.
func (f *enrollFixture) request(t *testing.T, token string) EnrollRequest {
	t.Helper()
	keyB64 := base64.StdEncoding.EncodeToString(f.publicKey)
	signedAt := f.now.UnixMilli()
	message := EnrollMessage(f.service.AccessOrigin(), "host-1", f.fingerprint, keyB64, signedAt)
	return EnrollRequest{
		Token:           token,
		HostID:          "host-1",
		DisplayName:     "Studio Mac",
		OSFamily:        "macos",
		HybridPublicKey: keyB64,
		Fingerprint:     f.fingerprint,
		SignedAtUnixMs:  signedAt,
		Signature:       base64.StdEncoding.EncodeToString(testfixture.Sign(f.privateKey, message)),
	}
}

func validRawToken(t *testing.T) string {
	t.Helper()
	raw := make([]byte, 32)
	if _, err := rand.Read(raw); err != nil {
		t.Fatal(err)
	}
	return base64.RawURLEncoding.EncodeToString(raw)
}

func TestAccessOriginNormalization(t *testing.T) {
	cases := []struct {
		name, input, want string
		wantErr           bool
	}{
		{"https origin", "https://access.example.com", "https://access.example.com", false},
		{"http origin with port", "http://127.0.0.1:8080", "http://127.0.0.1:8080", false},
		{"drops path and query", "https://access.example.com/edge/?x=1#frag", "https://access.example.com", false},
		{"rejects relative", "/v1/ws", "", true},
		{"rejects non http scheme", "ftp://access.example.com", "", true},
		{"rejects userinfo", "https://user:pass@access.example.com", "", true},
		{"rejects empty", "", "", true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			origin, err := AccessOrigin(tc.input)
			if tc.wantErr {
				if err == nil {
					t.Fatalf("origin = %q, want error", origin)
				}
				return
			}
			if err != nil || origin != tc.want {
				t.Fatalf("origin = %q err = %v", origin, err)
			}
		})
	}
}

func TestNewEnrollmentRejectsMissingDependencies(t *testing.T) {
	if _, err := NewEnrollment(EnrollmentDeps{PublicURL: "https://access.example.com"}); err == nil {
		t.Fatal("missing store accepted")
	}
	if _, err := NewEnrollment(EnrollmentDeps{Store: &fakeEnrollmentStore{}, PublicURL: "relative"}); err == nil {
		t.Fatal("invalid public URL accepted")
	}
}

func TestEnrollmentWSDerivation(t *testing.T) {
	cases := []struct{ publicURL, wantWS string }{
		{"https://access.example.com", "wss://access.example.com/v1/ws"},
		{"http://127.0.0.1:8080", "ws://127.0.0.1:8080/v1/ws"},
	}
	for _, tc := range cases {
		service, err := NewEnrollment(EnrollmentDeps{Store: &fakeEnrollmentStore{}, PublicURL: tc.publicURL})
		if err != nil {
			t.Fatal(err)
		}
		if got := service.WSURL(); got != tc.wantWS {
			t.Fatalf("ws url for %s = %q", tc.publicURL, got)
		}
	}
	service, err := NewEnrollment(EnrollmentDeps{
		Store: &fakeEnrollmentStore{}, PublicURL: "https://access.example.com",
		WSURL: "wss://edge.example.com/v1/ws/",
	})
	if err != nil {
		t.Fatal(err)
	}
	if got := service.WSURL(); got != "wss://edge.example.com/v1/ws" {
		t.Fatalf("explicit ws url = %q", got)
	}
}

// TestEnrollmentURIPinsTheWireContract validates the exact one-line URI shape:
// scheme/host, version, percent-encoded origin and a 32-byte base64url token.
func TestEnrollmentURIPinsTheWireContract(t *testing.T) {
	token := validRawToken(t)
	uri := EnrollmentURI("https://access.example.com", token)
	parsed, err := url.Parse(uri)
	if err != nil {
		t.Fatal(err)
	}
	if parsed.Scheme != "whalerein" || parsed.Host != "enroll" {
		t.Fatalf("uri = %q", uri)
	}
	query := parsed.Query()
	if query.Get("v") != "1" || query.Get("access") != "https://access.example.com" || query.Get("token") != token {
		t.Fatalf("uri query = %v", query)
	}
	raw, err := base64.RawURLEncoding.DecodeString(query.Get("token"))
	if err != nil || len(raw) != 32 {
		t.Fatalf("token decodes to %d bytes: %v", len(raw), err)
	}
}

func TestCreateTokenMintsContractShapeAndClamps(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	fakeStore := &fakeEnrollmentStore{}
	service, err := NewEnrollment(EnrollmentDeps{
		Store: fakeStore, PublicURL: "https://access.example.com",
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	token, err := service.CreateToken(context.Background(), 0, 0)
	if err != nil {
		t.Fatalf("create token: %v", err)
	}
	if token.MaxUses != DefaultEnrollmentMaxUses {
		t.Fatalf("default max uses = %d", token.MaxUses)
	}
	if token.ExpiresAtUnixMs != now.Add(DefaultEnrollmentTTL).UnixMilli() {
		t.Fatalf("default expiry = %d", token.ExpiresAtUnixMs)
	}
	if token.AccessOrigin != "https://access.example.com" || token.TokenID == "" || token.Token == "" {
		t.Fatalf("token = %+v", token)
	}
	// Only the SHA-256 is stored, and it matches the raw token.
	wantHash := sha256.Sum256([]byte(token.Token))
	if !bytes.Equal(fakeStore.created.TokenHash, wantHash[:]) {
		t.Fatal("stored hash does not match the minted token")
	}

	clamped, err := service.CreateToken(context.Background(), 500, 100*time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	if clamped.MaxUses != MaxEnrollmentMaxUses {
		t.Fatalf("clamped max uses = %d", clamped.MaxUses)
	}
	if clamped.ExpiresAtUnixMs != now.Add(MaxEnrollmentTTL).UnixMilli() {
		t.Fatalf("clamped expiry = %d", clamped.ExpiresAtUnixMs)
	}

	if _, err := service.CreateToken(context.Background(), -1, 0); err == nil {
		t.Fatal("negative max uses accepted")
	} else {
		var invalid *InvalidRequestError
		if !errors.As(err, &invalid) {
			t.Fatalf("negative max uses error = %v", err)
		}
	}
	if _, err := service.CreateToken(context.Background(), 1, -time.Second); err == nil {
		t.Fatal("negative ttl accepted")
	}
}

func TestCreateTokenPropagatesStoreAndRandomFailures(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	failing := &fakeEnrollmentStore{createErr: errors.New("disk full")}
	service, err := NewEnrollment(EnrollmentDeps{
		Store: failing, PublicURL: "https://access.example.com", Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := service.CreateToken(context.Background(), 1, time.Minute); err == nil ||
		!strings.Contains(err.Error(), "disk full") {
		t.Fatalf("store failure = %v", err)
	}
	noRandom, err := NewEnrollment(EnrollmentDeps{
		Store: &fakeEnrollmentStore{}, PublicURL: "https://access.example.com",
		Now: func() time.Time { return now }, Random: failingReader{},
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := noRandom.CreateToken(context.Background(), 1, time.Minute); err == nil {
		t.Fatal("random failure ignored")
	}
}

// TestEnrollMessagePinsTheExactTranscript is the cross-component byte contract:
// a Hub signs exactly these UTF-8 bytes.
func TestEnrollMessagePinsTheExactTranscript(t *testing.T) {
	got := string(EnrollMessage("https://access.example.com", "host-1", "abc123",
		"AAAA", 1766450000000))
	want := "whalerein/v1/standalone-host-enroll-v1\n" +
		"|https://access.example.com\n" +
		"|host-1\n" +
		"|abc123\n" +
		"|AAAA\n" +
		"|1766450000000"
	if got != want {
		t.Fatalf("transcript =\n%s\nwant:\n%s", got, want)
	}
}

func TestEnrollRegistersHostAndReturnsOneTimeCredential(t *testing.T) {
	fixture := newEnrollFixture(t, "https://access.example.com")
	fixture.store.redeemCalls = 0
	response, err := fixture.service.Enroll(context.Background(), "10.0.0.1",
		fixture.request(t, validRawToken(t)))
	if err != nil {
		t.Fatalf("enroll: %v", err)
	}
	if response.HostID != "host-1" || response.AccessOrigin != "https://access.example.com" ||
		response.WSURL != "wss://access.example.com/v1/ws" {
		t.Fatalf("response = %+v", response)
	}
	if len(response.AuthorityID) != 64 {
		t.Fatalf("authority id = %q", response.AuthorityID)
	}
	raw, err := base64.RawURLEncoding.DecodeString(response.RelayCredential)
	if err != nil || len(raw) != RelayCredentialSize {
		t.Fatalf("relay credential decodes to %d bytes: %v", len(raw), err)
	}
	if fixture.store.enrollCalls != 1 || len(fixture.store.enrolled) != 1 {
		t.Fatalf("enroll calls = %d", fixture.store.enrollCalls)
	}
	enrolled := fixture.store.enrolled[0]
	wantHash := sha256.Sum256([]byte(response.RelayCredential))
	if !bytes.Equal(enrolled.RelayCredentialHash, wantHash[:]) {
		t.Fatal("stored relay hash does not match the returned credential")
	}
	if !bytes.Equal(enrolled.HybridPublicKey, fixture.publicKey) ||
		enrolled.Fingerprint != fixture.fingerprint || enrolled.DisplayName != "Studio Mac" ||
		enrolled.OSFamily != "macos" {
		t.Fatalf("enrolled host = %+v", enrolled)
	}
	if enrolled.At != fixture.now {
		t.Fatalf("enrolled at = %v", enrolled.At)
	}
}

// TestEnrollRejectsInvalidSubmissions covers every 400 branch before any
// database work, and proves a bad proof never consumes the token.
func TestEnrollRejectsInvalidSubmissions(t *testing.T) {
	fixture := newEnrollFixture(t, "https://access.example.com")
	validToken := validRawToken(t)
	now := fixture.now
	cases := []struct {
		name   string
		mutate func(*EnrollRequest)
	}{
		{"token is not base64url", func(r *EnrollRequest) { r.Token = "not base64!!" }},
		{"token is short", func(r *EnrollRequest) { r.Token = base64.RawURLEncoding.EncodeToString([]byte{1, 2, 3}) }},
		{"host id is not routable", func(r *EnrollRequest) { r.HostID = "host:bad" }},
		{"empty host id", func(r *EnrollRequest) { r.HostID = "" }},
		{"display name has control characters", func(r *EnrollRequest) { r.DisplayName = "bad\x00name" }},
		{"display name is oversized", func(r *EnrollRequest) { r.DisplayName = strings.Repeat("a", 65) }},
		{"os family is oversized", func(r *EnrollRequest) { r.OSFamily = strings.Repeat("a", 17) }},
		{"public key is not base64", func(r *EnrollRequest) { r.HybridPublicKey = "!!!" }},
		{"public key is short", func(r *EnrollRequest) { r.HybridPublicKey = base64.StdEncoding.EncodeToString([]byte{1, 2, 3}) }},
		{"fingerprint mismatch", func(r *EnrollRequest) { r.Fingerprint = strings.Repeat("0", 64) }},
		{"signed at is zero", func(r *EnrollRequest) { r.SignedAtUnixMs = 0 }},
		{"signed at is stale", func(r *EnrollRequest) {
			r.SignedAtUnixMs = now.Add(-EnrollProofWindow - time.Second).UnixMilli()
			message := EnrollMessage(fixture.service.AccessOrigin(), r.HostID, r.Fingerprint, r.HybridPublicKey, r.SignedAtUnixMs)
			r.Signature = base64.StdEncoding.EncodeToString(testfixture.Sign(fixture.privateKey, message))
		}},
		{"signed at is in the future", func(r *EnrollRequest) {
			r.SignedAtUnixMs = now.Add(EnrollProofWindow + time.Second).UnixMilli()
			message := EnrollMessage(fixture.service.AccessOrigin(), r.HostID, r.Fingerprint, r.HybridPublicKey, r.SignedAtUnixMs)
			r.Signature = base64.StdEncoding.EncodeToString(testfixture.Sign(fixture.privateKey, message))
		}},
		{"signature is not base64", func(r *EnrollRequest) { r.Signature = "!!!" }},
		{"signature is short", func(r *EnrollRequest) { r.Signature = base64.StdEncoding.EncodeToString(make([]byte, 10)) }},
		{"signature covers different bytes", func(r *EnrollRequest) { r.SignedAtUnixMs++ }},
		{"signature is from another key", func(r *EnrollRequest) {
			otherPublic, _, err := ed25519.GenerateKey(rand.Reader)
			if err != nil {
				t.Fatal(err)
			}
			otherKey := testfixture.PublicKey(otherPublic)
			r.HybridPublicKey = base64.StdEncoding.EncodeToString(otherKey)
			r.Fingerprint = identity.Fingerprint(otherKey)
			message := EnrollMessage(fixture.service.AccessOrigin(), r.HostID, r.Fingerprint, r.HybridPublicKey, r.SignedAtUnixMs)
			// Sign with a third key so the submission proves nothing.
			_, thirdPrivate, err := ed25519.GenerateKey(rand.Reader)
			if err != nil {
				t.Fatal(err)
			}
			r.Signature = base64.StdEncoding.EncodeToString(testfixture.Sign(thirdPrivate, message))
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			request := fixture.request(t, validToken)
			tc.mutate(&request)
			_, err := fixture.service.Enroll(context.Background(), "10.0.0.1", request)
			var invalid *InvalidRequestError
			if !errors.As(err, &invalid) {
				t.Fatalf("error = %v, want InvalidRequestError", err)
			}
			if invalid.Message == "" {
				t.Fatal("invalid request has no message")
			}
			if strings.Contains(invalid.Message, "not base64!!") {
				t.Fatal("invalid request message echoed the submitted token")
			}
		})
	}
	if fixture.store.redeemCalls != 0 || fixture.store.enrollCalls != 0 {
		t.Fatalf("invalid submissions reached the store: redeem=%d enroll=%d",
			fixture.store.redeemCalls, fixture.store.enrollCalls)
	}
}

func TestEnrollMapsTokenStates(t *testing.T) {
	cases := []struct {
		name     string
		storeErr error
		want     error
	}{
		{"invalid", store.ErrStandaloneTokenInvalid, ErrTokenInvalid},
		{"expired", store.ErrStandaloneTokenExpired, ErrTokenExpired},
		{"used", store.ErrStandaloneTokenUsed, ErrTokenUsed},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newEnrollFixture(t, "https://access.example.com")
			fixture.store.redeemErr = tc.storeErr
			_, err := fixture.service.Enroll(context.Background(), "10.0.0.1", fixture.request(t, validRawToken(t)))
			if !errors.Is(err, tc.want) {
				t.Fatalf("error = %v, want %v", err, tc.want)
			}
			if fixture.store.enrollCalls != 0 {
				t.Fatal("host was upserted despite a failed redemption")
			}
		})
	}
	fixture := newEnrollFixture(t, "https://access.example.com")
	fixture.store.redeemErr = errors.New("database gone")
	if _, err := fixture.service.Enroll(context.Background(), "10.0.0.1", fixture.request(t, validRawToken(t))); err == nil {
		t.Fatal("unexpected store error ignored")
	}
	fixture = newEnrollFixture(t, "https://access.example.com")
	fixture.store.enrollErr = errors.New("upsert failed")
	if _, err := fixture.service.Enroll(context.Background(), "10.0.0.1", fixture.request(t, validRawToken(t))); err == nil ||
		!strings.Contains(err.Error(), "upsert failed") {
		t.Fatalf("upsert failure = %v", err)
	}
}

func TestEnrollRateLimitsPerClient(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	service, err := NewEnrollment(EnrollmentDeps{
		Store: &fakeEnrollmentStore{}, PublicURL: "https://access.example.com",
		Now:     func() time.Time { return now },
		Limiter: NewLimiter(1, 2, func() time.Time { return now }),
	})
	if err != nil {
		t.Fatal(err)
	}
	for attempt := 0; attempt < 2; attempt++ {
		if _, err := service.Enroll(context.Background(), "10.0.0.1",
			EnrollRequest{Token: validRawToken(t)}); err == nil {
			t.Fatal("invalid request unexpectedly succeeded")
		}
	}
	_, err = service.Enroll(context.Background(), "10.0.0.1", EnrollRequest{Token: validRawToken(t)})
	var limited *RateLimitedError
	if !errors.As(err, &limited) {
		t.Fatalf("third attempt = %v, want RateLimitedError", err)
	}
	if limited.RetryAfter <= 0 {
		t.Fatalf("retry after = %v", limited.RetryAfter)
	}
	// A different client address keeps its own bucket.
	if _, err := service.Enroll(context.Background(), "10.0.0.2", EnrollRequest{Token: validRawToken(t)}); err == nil {
		t.Fatal("second client invalid request unexpectedly succeeded")
	} else {
		var otherLimit *RateLimitedError
		if errors.As(err, &otherLimit) {
			t.Fatal("second client shared the first client's bucket")
		}
	}
}

// TestEnrollmentIntegrationWithSQLite exercises the whole flow against the real
// migrated database: mint, redeem once, whitelist state, revoke and re-enroll.
func TestEnrollmentIntegrationWithSQLite(t *testing.T) {
	realStore, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	key := testfixture.PublicKey(public)
	fingerprint := identity.Fingerprint(key)
	service, err := NewEnrollment(EnrollmentDeps{
		Store: realStore, PublicURL: "https://access.example.com",
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	token, err := service.CreateToken(ctx, 1, time.Minute)
	if err != nil {
		t.Fatalf("create token: %v", err)
	}
	buildRequest := func(hostID, token string) EnrollRequest {
		keyB64 := base64.StdEncoding.EncodeToString(key)
		signedAt := now.UnixMilli()
		message := EnrollMessage(service.AccessOrigin(), hostID, fingerprint, keyB64, signedAt)
		return EnrollRequest{
			Token: token, HostID: hostID, DisplayName: "Studio Mac", OSFamily: "macos",
			HybridPublicKey: keyB64, Fingerprint: fingerprint, SignedAtUnixMs: signedAt,
			Signature: base64.StdEncoding.EncodeToString(testfixture.Sign(private, message)),
		}
	}
	// A bad proof must not consume the token.
	bad := buildRequest("host-1", token.Token)
	bad.Signature = base64.StdEncoding.EncodeToString(make([]byte, identity.SignatureSize))
	if _, err := service.Enroll(ctx, "10.0.0.1", bad); err == nil {
		t.Fatal("forged proof accepted")
	}
	response, err := service.Enroll(ctx, "10.0.0.1", buildRequest("host-1", token.Token))
	if err != nil {
		t.Fatalf("enroll: %v", err)
	}
	credential, err := realStore.StandaloneHostCredential(ctx, "host-1")
	if err != nil {
		t.Fatalf("read host credential: %v", err)
	}
	relayHash := sha256.Sum256([]byte(response.RelayCredential))
	if credential.DisabledAt != nil || !bytes.Equal(credential.RelayCredentialHash, relayHash[:]) {
		t.Fatalf("stored credential = %+v", credential)
	}
	if _, err := service.Enroll(ctx, "10.0.0.1", buildRequest("host-2", token.Token)); !errors.Is(err, ErrTokenUsed) {
		t.Fatalf("second redemption = %v, want token_used", err)
	}
	hosts, err := realStore.ListStandaloneHosts(ctx)
	if err != nil || len(hosts) != 1 || hosts[0].HostID != "host-1" || hosts[0].DisplayName != "Studio Mac" {
		t.Fatalf("hosts = %+v err=%v", hosts, err)
	}
	if _, err := realStore.DisableStandaloneHost(ctx, "host-1", now); err != nil {
		t.Fatal(err)
	}
	again, err := service.CreateToken(ctx, 1, time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	reEnrolled, err := service.Enroll(ctx, "10.0.0.1", buildRequest("host-1", again.Token))
	if err != nil {
		t.Fatalf("re-enroll: %v", err)
	}
	credential, err = realStore.StandaloneHostCredential(ctx, "host-1")
	if err != nil || credential.DisabledAt != nil {
		t.Fatalf("re-enrolled credential = %+v err=%v", credential, err)
	}
	if reEnrolled.RelayCredential == response.RelayCredential {
		t.Fatal("re-enrollment reused the previous relay credential")
	}
}

// TestIssuedCredentialsAndTokensAreFresh proves every mint uses independent
// randomness: token ids, tokens and relay credentials do not repeat.
func TestIssuedCredentialsAndTokensAreFresh(t *testing.T) {
	service, err := NewEnrollment(EnrollmentDeps{
		Store: &fakeEnrollmentStore{}, PublicURL: "https://access.example.com",
		Limiter: NewLimiter(100, 100, nil),
	})
	if err != nil {
		t.Fatal(err)
	}
	seen := map[string]bool{}
	for attempt := 0; attempt < 20; attempt++ {
		token, err := service.CreateToken(context.Background(), 1, time.Minute)
		if err != nil {
			t.Fatal(err)
		}
		if seen[token.Token] || seen[token.TokenID] {
			t.Fatal("token material repeated")
		}
		seen[token.Token] = true
		seen[token.TokenID] = true
	}
	first, err := service.issueRelayCredential()
	if err != nil {
		t.Fatal(err)
	}
	second, err := service.issueRelayCredential()
	if err != nil {
		t.Fatal(err)
	}
	if first == second {
		t.Fatal("relay credential repeated")
	}
}

var _ EnrollmentStore = (*store.Store)(nil)
var _ = failingReader{}
