package external

import (
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/base64"
	"strconv"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// signedSessionPermitClaims describes one valid App-session permit built
// locally for tests. Empty fields take safe defaults derived from the trust.
type signedSessionPermitClaims struct {
	SessionID      string
	DeviceID       string
	WorkspaceID    string
	RegionID       string
	Revision       string
	IssuedAt       time.Time
	ExpiresAt      time.Time
	DeviceKey      []byte
	ProofPublicKey []byte
}

// signedSessionPermit mints a correctly signed device_session permit for the
// supplied trust and returns the bearer token together with the device_sessions
// row a cold admission persists for it.
func signedSessionPermit(t *testing.T, signer issuer, trust Trust, claims signedSessionPermitClaims) (string, store.DeviceSession) {
	t.Helper()
	if claims.SessionID == "" || claims.DeviceID == "" {
		t.Fatal("session and device ids are required")
	}
	if claims.WorkspaceID == "" {
		claims.WorkspaceID = "ws-permit-test"
	}
	if claims.RegionID == "" {
		claims.RegionID = trust.Region
	}
	if claims.Revision == "" {
		claims.Revision = "1"
	}
	if claims.IssuedAt.IsZero() {
		claims.IssuedAt = issued
	}
	if claims.ExpiresAt.IsZero() {
		claims.ExpiresAt = claims.IssuedAt.Add(4 * time.Minute)
	}
	if claims.DeviceKey == nil {
		claims.DeviceKey = make([]byte, identity.PublicKeySize)
		claims.DeviceKey[0] = 7
	}
	if claims.ProofPublicKey == nil {
		claims.ProofPublicKey = make([]byte, ed25519.PublicKeySize)
	}
	revision, err := strconv.ParseInt(claims.Revision, 10, 64)
	if err != nil || revision <= 0 {
		t.Fatalf("revision %q is not a positive decimal", claims.Revision)
	}
	a := baseAuth(trust.Issuer)
	// A short independent authorization ID keeps this fixture usable for
	// session IDs at the shared 512-byte limit; the session ID itself is
	// validated separately from the authorization metadata.
	authDigest := sha256.Sum256([]byte("permit-auth:" + claims.SessionID))
	a.AuthorizationId = "permit-auth-" + base64.RawURLEncoding.EncodeToString(authDigest[:12])
	a.Purpose = PurposeDeviceSession
	a.OperationId = claims.SessionID
	a.WorkspaceId = claims.WorkspaceID
	a.RegionId = claims.RegionID
	a.HostId = ""
	a.HostPublicKeys = nil
	a.Precondition = trust.SessionEnvironment
	a.EnrollmentRevision = trust.SessionAuthorityRevision
	a.ExpectedRevision = claims.Revision
	a.DeviceId = claims.DeviceID
	a.DevicePublicKeys = [][]byte{claims.DeviceKey}
	a.SessionProofPublicKey = claims.ProofPublicKey
	nonce := sha256.Sum256([]byte("permit-credential:" + claims.SessionID))
	a.Nonce = nonce[:]
	a.IssuedAtUnixMs = claims.IssuedAt.UnixMilli()
	a.ExpiresAtUnixMs = claims.ExpiresAt.UnixMilli()
	signer.authorize(t, a)
	raw, err := proto.Marshal(a)
	if err != nil {
		t.Fatal(err)
	}
	session := store.DeviceSession{
		ID: claims.SessionID, WorkspaceID: claims.WorkspaceID, RegionID: claims.RegionID,
		DeviceID: claims.DeviceID, KeyFingerprint: identity.Fingerprint(claims.DeviceKey),
		AuthorityRevision: trust.SessionAuthorityRevision, CredentialHash: HashBytes(raw),
		ProofPublicKey: append([]byte(nil), claims.ProofPublicKey...),
		Revision:       revision, ExpiresAt: time.UnixMilli(claims.ExpiresAt.UnixMilli()).UTC(),
	}
	return base64.RawURLEncoding.EncodeToString(raw), session
}
