package wstest

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"

	"github.com/coder/websocket"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

type fixture struct {
	harness *Harness
	public  ed25519.PublicKey
	private ed25519.PrivateKey
	dbPath  string
}

func newFixture(t *testing.T, authorized map[string][]string) *fixture {
	t.Helper()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	dbPath := filepath.Join(t.TempDir(), "access.db")
	harness, err := New(Options{
		DatabasePath: dbPath,
		Trust: Trust{
			Issuer: "https://issuer.test", ServiceIdentity: "https://access.test", Region: "region",
			Keys: []VerificationKey{{ID: "key-1", PublicKey: public}},
		},
		Environment: "local", AuthorityRevision: "rev-1", AuthorizedHosts: authorized,
	})
	if err != nil {
		t.Fatalf("new harness: %v", err)
	}
	t.Cleanup(harness.Close)
	return &fixture{harness: harness, public: public, private: private, dbPath: dbPath}
}

type permitSpec struct {
	session           string
	device            string
	workspace         string
	revision          int64
	issued            time.Time
	expires           time.Time
	deviceKey         []byte
	proofKey          []byte
	issuer            string
	audience          string
	region            string
	environment       string
	authorityRevision string
	keyID             string
	signer            ed25519.PrivateKey
}

func (f *fixture) permit(t *testing.T, spec permitSpec) string {
	t.Helper()
	if spec.session == "" {
		spec.session = "session-1"
	}
	if spec.device == "" {
		spec.device = "device-1"
	}
	if spec.workspace == "" {
		spec.workspace = "workspace-1"
	}
	if spec.revision == 0 {
		spec.revision = 3
	}
	if spec.issued.IsZero() {
		spec.issued = time.Now().UTC()
	}
	if spec.expires.IsZero() {
		spec.expires = spec.issued.Add(4 * time.Minute)
	}
	if len(spec.deviceKey) == 0 {
		spec.deviceKey = make([]byte, identity.PublicKeySize)
		if _, err := rand.Read(spec.deviceKey); err != nil {
			t.Fatal(err)
		}
	}
	if len(spec.proofKey) == 0 {
		proof, _, err := ed25519.GenerateKey(rand.Reader)
		if err != nil {
			t.Fatal(err)
		}
		spec.proofKey = []byte(proof)
	}
	if spec.issuer == "" {
		spec.issuer = "https://issuer.test"
	}
	if spec.audience == "" {
		spec.audience = "https://access.test"
	}
	if spec.region == "" {
		spec.region = "region"
	}
	if spec.environment == "" {
		spec.environment = "local"
	}
	if spec.authorityRevision == "" {
		spec.authorityRevision = "rev-1"
	}
	if spec.keyID == "" {
		spec.keyID = "key-1"
	}
	signer := spec.signer
	if signer == nil {
		signer = f.private
	}
	claim := &whalereinv1.ExternalAuthorization{
		AuthVersion: external.AuthVersion, AuthorizationId: "authorization-" + spec.session,
		Issuer: spec.issuer, Audience: spec.audience,
		Purpose: external.PurposeDeviceSession, WorkspaceId: spec.workspace, RegionId: spec.region,
		OperationId: spec.session, EnrollmentRevision: spec.authorityRevision, Precondition: spec.environment,
		ExpectedRevision: strconv.FormatInt(spec.revision, 10), DeviceId: spec.device,
		DevicePublicKeys:      [][]byte{spec.deviceKey},
		IssuedAtUnixMs:        spec.issued.UnixMilli(),
		ExpiresAtUnixMs:       spec.expires.UnixMilli(),
		Nonce:                 make([]byte, sha256.Size),
		SessionProofPublicKey: spec.proofKey,
		KeyId:                 spec.keyID,
	}
	claim.Signature = ed25519.Sign(signer, []byte(external.CanonicalInput(claim)))
	raw, err := proto.Marshal(claim)
	if err != nil {
		t.Fatal(err)
	}
	return base64.RawURLEncoding.EncodeToString(raw)
}

func (f *fixture) data(t *testing.T) *store.Store {
	t.Helper()
	data, ok := f.harness.store.(*store.Store)
	if !ok {
		t.Fatal("the fixture store is not the real SQLite store")
	}
	return data
}

func (f *fixture) authn() authenticator {
	return authenticator{harness: f.harness}
}

func (f *fixture) admit(t *testing.T, token string) {
	t.Helper()
	if err := f.harness.AdmitPermit(token); err != nil {
		t.Fatalf("admit permit: %v", err)
	}
}

func TestNewRejectsIncompleteOptions(t *testing.T) {
	base := Options{
		DatabasePath: filepath.Join(t.TempDir(), "access.db"),
		Trust: Trust{
			Issuer: "https://issuer.test", ServiceIdentity: "https://access.test",
			SessionEnvironment: "local", SessionAuthorityRevision: "rev-1",
		},
	}
	for name, edit := range map[string]func(*Options){
		"missing database":  func(o *Options) { o.DatabasePath = "" },
		"database is a URL": func(o *Options) { o.DatabasePath = "postgres://host/db" },
		"missing issuer":    func(o *Options) { o.Trust.Issuer = "" },
		"missing identity":  func(o *Options) { o.Trust.ServiceIdentity = "" },
		"missing environment": func(o *Options) {
			o.Trust.SessionEnvironment = ""
			o.Environment = ""
		},
		"missing revision": func(o *Options) {
			o.Trust.SessionAuthorityRevision = ""
			o.AuthorityRevision = ""
		},
	} {
		t.Run(name, func(t *testing.T) {
			opts := base
			edit(&opts)
			if _, err := New(opts); err == nil {
				t.Fatal("incomplete options were accepted")
			}
		})
	}

	// A path below a regular file makes the migration fail after Open, which
	// must release the listener and the database handle.
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "not-a-directory"), []byte("x"), 0o600); err != nil {
		t.Fatal(err)
	}
	opts := base
	opts.DatabasePath = filepath.Join(dir, "not-a-directory", "access.db")
	if _, err := New(opts); err == nil {
		t.Fatal("an unmigratable database path was accepted")
	}
}

func TestNilHarnessIsSafe(t *testing.T) {
	var harness *Harness
	if harness.URL() != "" {
		t.Fatal("nil harness URL")
	}
	if err := harness.AdmitPermit("token"); err == nil {
		t.Fatal("nil harness admitted a permit")
	}
	if err := harness.EndSession("session"); err == nil {
		t.Fatal("nil harness ended a session")
	}
	harness.Close()
}

func TestDeviceTokenAdmission(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	token := f.permit(t, permitSpec{})
	if err := f.harness.AdmitPermit(token); err != nil {
		t.Fatalf("admit permit: %v", err)
	}
	if err := f.harness.AdmitPermit("not-a-permit"); err == nil {
		t.Fatal("an invalid permit was admitted")
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, ""); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("empty token = %v", err)
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, "not-a-permit"); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("invalid token = %v", err)
	}
	identity, err := f.authn().AuthenticateDeviceToken(ctx, token)
	if err != nil || identity.DeviceID != "device-1" || identity.SessionID != "session-1" ||
		!identity.ExpiresAt.After(time.Now()) {
		t.Fatalf("identity = %+v, err = %v", identity, err)
	}
	// A repeated presentation reads the cached admission instead of writing.
	if _, err := f.authn().AuthenticateDeviceToken(ctx, token); err != nil {
		t.Fatalf("repeat token: %v", err)
	}
	if err := f.harness.EndSession("session-1"); err != nil {
		t.Fatalf("end session: %v", err)
	}
	if err := f.harness.AdmitPermit(token); err == nil {
		t.Fatal("an ended session admitted its permit")
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("ended session token = %v", err)
	}
	if err := f.harness.EndSession(""); err == nil {
		t.Fatal("an empty session id was ended")
	}
}

func TestRevokedSessionFencesRenewal(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	base := permitSpec{session: "session-fenced"}
	f.admit(t, f.permit(t, base))
	if err := f.data(t).RevokeDeviceSession(ctx, base.session, 1); err != nil {
		t.Fatalf("revoke session: %v", err)
	}
	renewed := base
	renewed.revision = 4
	renewed.expires = time.Now().UTC().Add(4 * time.Minute)
	token := f.permit(t, renewed)
	if err := f.harness.AdmitPermit(token); err == nil {
		t.Fatal("a revoked session admitted a renewal")
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("fenced renewal = %v", err)
	}
}

func TestStoreFailureSurfacesUnavailable(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	token := f.permit(t, permitSpec{})
	f.admit(t, token)
	f.harness.store.Close()
	if _, err := f.authn().AuthenticateDeviceToken(ctx, f.permit(t, permitSpec{session: "session-2"})); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("closed store token = %v", err)
	}
	if err := f.authn().AuthorizeHost(ctx, ws.DeviceIdentity{DeviceID: "device-1", SessionID: "session-1"}, "host-1"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("closed store authorize = %v", err)
	}
	if _, err := f.authn().AuthenticateHost(ctx, "host-1", "credential"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("closed store host auth = %v", err)
	}
}

func TestAuthorizeHostHonorsGrants(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	f.admit(t, f.permit(t, permitSpec{}))
	live := ws.DeviceIdentity{DeviceID: "device-1", SessionID: "session-1"}
	if err := f.authn().AuthorizeHost(ctx, live, "host-1"); err != nil {
		t.Fatalf("authorized host = %v", err)
	}
	if err := f.authn().AuthorizeHost(ctx, live, "host-2"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("ungranted host = %v", err)
	}
	if err := f.authn().AuthorizeHost(ctx, live, ""); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("empty host = %v", err)
	}
	if err := f.authn().AuthorizeHost(ctx, ws.DeviceIdentity{DeviceID: "device-1", SessionID: "missing"}, "host-1"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("missing session = %v", err)
	}
	if err := f.authn().AuthorizeHost(ctx, ws.DeviceIdentity{DeviceID: "device-2", SessionID: "session-1"}, "host-1"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("device mismatch = %v", err)
	}
	if err := f.harness.EndSession("session-1"); err != nil {
		t.Fatal(err)
	}
	if err := f.authn().AuthorizeHost(ctx, live, "host-1"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("ended session = %v", err)
	}
}

func TestAuthorizeHostFallsBackToDurableGrant(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, nil)
	credential, err := seedEnrollment(ctx, f.data(t), "workspace-1", "host-1")
	if err != nil {
		t.Fatal(err)
	}
	f.admit(t, f.permit(t, permitSpec{}))
	live := ws.DeviceIdentity{DeviceID: "device-1", SessionID: "session-1"}
	if err := f.authn().AuthorizeHost(ctx, live, "host-1"); err != nil {
		t.Fatalf("durable grant = %v", err)
	}
	if err := f.authn().AuthorizeHost(ctx, live, "host-missing"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("missing durable host = %v", err)
	}
	host, err := f.authn().AuthenticateHost(ctx, "host-1", credential)
	if err != nil || host.HostID != "host-1" {
		t.Fatalf("host auth = %+v, %v", host, err)
	}
}

func TestAuthenticateHostRefusesUnknownAndWrongCredential(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, nil)
	if _, err := f.authn().AuthenticateHost(ctx, "", "credential"); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("empty host = %v", err)
	}
	if _, err := f.authn().AuthenticateHost(ctx, "host-unknown", "credential"); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("unknown host = %v", err)
	}
	credential, err := seedEnrollment(ctx, f.data(t), "workspace-1", "host-1")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.authn().AuthenticateHost(ctx, "host-1", "wrong"); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("wrong credential = %v", err)
	}
	if _, err := f.data(t).DisableEnrollmentWithTarget(ctx, "host-1", "removal-1", nil, time.Now().UTC()); err != nil {
		t.Fatalf("disable enrollment: %v", err)
	}
	if _, err := f.authn().AuthenticateHost(ctx, "host-1", credential); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("disabled host = %v", err)
	}
}

func TestEndSessionClosesLiveSocket(t *testing.T) {
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	token := f.permit(t, permitSpec{})
	f.admit(t, token)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	socket, response, err := websocket.Dial(ctx, f.harness.URL(), &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{"Bearer " + token}},
	})
	if err != nil {
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		t.Fatalf("dial: %v (status %d)", err, status)
	}
	defer socket.CloseNow()
	// Wait for the server to register the accepted socket so KickSession cannot
	// race the upgrade goroutine.
	deadline := time.Now().Add(2 * time.Second)
	for {
		if _, devices := f.harness.server.ServingCounts(); devices > 0 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("accepted socket was never registered")
		}
		time.Sleep(time.Millisecond)
	}
	if err := f.harness.EndSession("session-1"); err != nil {
		t.Fatalf("end session: %v", err)
	}
	var closeErr error
	for {
		if _, _, err := socket.Read(ctx); err != nil {
			closeErr = err
			break
		}
	}
	if code := websocket.CloseStatus(closeErr); code != 4403 {
		t.Fatalf("close code = %d, want 4403 (%v)", code, closeErr)
	}
}

func TestNonHandshakeDependenciesRefuse(t *testing.T) {
	if _, err := (refusingHostEnforcer{}).DisableHostScope(context.Background(), store.RevocationScope{}); err == nil {
		t.Fatal("host removal was silently accepted")
	}
	if _, err := (refusingDevicePairing{}).ClaimCloud(context.Background(), nil, pairing.CloudScope{}); err == nil {
		t.Fatal("device pairing was silently accepted")
	}
	if _, err := (noopDeviceEnforcer{}).EnforceRevocationScope(context.Background(), store.RevocationScope{}); err != nil {
		t.Fatalf("empty revocation scope = %v", err)
	}
}

// faultyStore wraps the real store to force the durable error branches the
// transport must translate into an unavailable or forbidden result.
type faultyStore struct {
	*store.Store
	credentialErr      error
	credentialOverride *store.DeviceSession
	admitErr           error
	allowsHostErr      error
	grantErr           error
	grant              *store.AdmissionGrant
	ensureHostErr      error
	allowHost          bool
}

func (f *faultyStore) DeviceSessionByCredential(ctx context.Context, digest []byte, now time.Time) (store.DeviceSession, error) {
	if f.credentialErr != nil {
		return store.DeviceSession{}, f.credentialErr
	}
	if f.credentialOverride != nil {
		return *f.credentialOverride, nil
	}
	return f.Store.DeviceSessionByCredential(ctx, digest, now)
}

func (f *faultyStore) AdmitDeviceSession(ctx context.Context, session store.DeviceSession, now time.Time) error {
	if f.admitErr != nil {
		return f.admitErr
	}
	return f.Store.AdmitDeviceSession(ctx, session, now)
}

func (f *faultyStore) DeviceSessionAllowsHost(ctx context.Context, session store.DeviceSession, hostID string) (bool, error) {
	if f.allowsHostErr != nil {
		return false, f.allowsHostErr
	}
	if f.allowHost {
		return true, nil
	}
	return f.Store.DeviceSessionAllowsHost(ctx, session, hostID)
}

func (f *faultyStore) AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	if f.grantErr != nil {
		return store.AdmissionGrant{}, f.grantErr
	}
	if f.grant != nil {
		return *f.grant, nil
	}
	return f.Store.AdmissionGrantFor(ctx, hostID, deviceID)
}

func (f *faultyStore) EnsureHost(ctx context.Context, hostID string) (store.Host, error) {
	if f.ensureHostErr != nil {
		return store.Host{}, f.ensureHostErr
	}
	return f.Store.EnsureHost(ctx, hostID)
}

func TestStoreFailuresMapToTransportErrors(t *testing.T) {
	ctx := context.Background()
	for name, sentinel := range map[string]error{
		"pairing fenced": store.ErrPairingFenced,
		"session ended":  store.ErrDeviceSessionEnded,
	} {
		t.Run("credential "+name, func(t *testing.T) {
			f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
			token := f.permit(t, permitSpec{})
			f.harness.store = &faultyStore{Store: f.data(t), credentialErr: sentinel}
			if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnauthorized) {
				t.Fatalf("credential %s = %v", name, err)
			}
		})
	}

	t.Run("credential unavailable", func(t *testing.T) {
		f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
		token := f.permit(t, permitSpec{})
		f.harness.store = &faultyStore{Store: f.data(t), credentialErr: errors.New("store down")}
		if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnavailable) {
			t.Fatalf("credential read = %v", err)
		}
	})

	t.Run("admission unavailable", func(t *testing.T) {
		f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
		token := f.permit(t, permitSpec{})
		f.harness.store = &faultyStore{Store: f.data(t), admitErr: errors.New("store down")}
		if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnavailable) {
			t.Fatalf("admission = %v", err)
		}
	})

	t.Run("authorize host reads fail", func(t *testing.T) {
		f := newFixture(t, nil)
		f.admit(t, f.permit(t, permitSpec{}))
		live := ws.DeviceIdentity{DeviceID: "device-1", SessionID: "session-1"}
		f.harness.store = &faultyStore{Store: f.data(t), allowsHostErr: errors.New("store down")}
		if err := f.authn().AuthorizeHost(ctx, live, "host-1"); !errors.Is(err, ws.ErrUnavailable) {
			t.Fatalf("host read = %v", err)
		}
	})

	for name, faulty := range map[string]*faultyStore{
		"grant missing":      {grantErr: store.ErrNotFound},
		"grant read failure": {grantErr: errors.New("store down")},
		"grant inactive":     {grant: &store.AdmissionGrant{Active: false}},
		"grant active":       {grant: &store.AdmissionGrant{Active: true}},
	} {
		t.Run(name, func(t *testing.T) {
			f := newFixture(t, nil)
			f.admit(t, f.permit(t, permitSpec{}))
			live := ws.DeviceIdentity{DeviceID: "device-1", SessionID: "session-1"}
			faulty.Store = f.data(t)
			faulty.allowHost = true
			f.harness.store = faulty
			err := f.authn().AuthorizeHost(ctx, live, "host-1")
			switch name {
			case "grant active":
				if err != nil {
					t.Fatalf("active grant = %v", err)
				}
			case "grant read failure":
				if !errors.Is(err, ws.ErrUnavailable) {
					t.Fatalf("grant read = %v", err)
				}
			default:
				if !errors.Is(err, ws.ErrForbidden) {
					t.Fatalf("grant denial = %v", err)
				}
			}
		})
	}

	t.Run("host provisioning fails", func(t *testing.T) {
		f := newFixture(t, nil)
		credential, err := seedEnrollment(ctx, f.data(t), "workspace-1", "host-1")
		if err != nil {
			t.Fatal(err)
		}
		f.harness.store = &faultyStore{Store: f.data(t), ensureHostErr: errors.New("store down")}
		if _, err := f.authn().AuthenticateHost(ctx, "host-1", credential); !errors.Is(err, ws.ErrUnavailable) {
			t.Fatalf("host provisioning = %v", err)
		}
	})

	t.Run("end session fails", func(t *testing.T) {
		f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
		f.admit(t, f.permit(t, permitSpec{}))
		f.data(t).Close()
		if err := f.harness.EndSession("session-1"); err == nil {
			t.Fatal("EndSession accepted a closed store")
		}
	})
}

// seedEnrollment creates one ready managed enrollment and returns the plaintext
// relay credential, mirroring what the external enrollment transaction writes.
func seedEnrollment(ctx context.Context, data *store.Store, workspace, hostID string) (string, error) {
	expires := time.Now().UTC().Add(time.Hour)
	digest := sha256.Sum256([]byte(hostID))
	operation := store.ExternalOperation{
		OperationID: "operation-" + hostID, AuthorizationID: "authorization-" + hostID,
		Purpose: external.PurposeHostEnrollment, WorkspaceID: workspace, RegionID: "region",
		HostID: hostID, PayloadDigest: digest[:], EnrollmentRevision: "1",
		AuthorizationExpiresAt: &expires,
	}
	if _, _, err := data.AdmitOperation(ctx, operation); err != nil {
		return "", err
	}
	if _, err := data.EnsureHost(ctx, hostID); err != nil {
		return "", err
	}
	_, credential, _, err := data.EnrollHost(ctx, operation, store.ExternalEnrollment{
		HostID: hostID, HostSigningPublicKey: make([]byte, ed25519.PublicKeySize),
		HostPqPublicKey: make([]byte, identity.PQPublicKeySize),
	})
	if err != nil {
		return "", err
	}
	if _, _, err := data.MarkEnrollmentReady(ctx, hostID, time.Now().UTC()); err != nil {
		return "", err
	}
	return credential, nil
}

// openHarnessAt opens a harness on an explicit database path and trust scope so
// tests can reopen the same durable store under a changed configured trust.
func openHarnessAt(t *testing.T, dbPath string, public ed25519.PublicKey, env, region, authority string, authorized map[string][]string) *Harness {
	t.Helper()
	h, err := New(Options{
		DatabasePath: dbPath,
		Trust: Trust{
			Issuer: "https://issuer.test", ServiceIdentity: "https://access.test", Region: region,
			Keys: []VerificationKey{{ID: "key-1", PublicKey: public}},
		},
		Environment: env, AuthorityRevision: authority, AuthorizedHosts: authorized,
	})
	if err != nil {
		t.Fatalf("open harness: %v", err)
	}
	t.Cleanup(h.Close)
	return h
}

func dialHarness(t *testing.T, h *Harness, token, query string) (*websocket.Conn, *http.Response, error) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	t.Cleanup(cancel)
	return websocket.Dial(ctx, h.URL()+query, &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{"Bearer " + token}},
	})
}

func TestFreshAndAdmittedPermitsHandshake(t *testing.T) {
	for name, admitFirst := range map[string]bool{
		"fresh permit handshakes without prior admission": false,
		"AdmitPermit then handshake":                      true,
	} {
		t.Run(name, func(t *testing.T) {
			f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
			token := f.permit(t, permitSpec{})
			if admitFirst {
				f.admit(t, token)
			}
			socket, response, err := dialHarness(t, f.harness, token, "?host_id=host-1")
			if err != nil {
				status := 0
				if response != nil {
					status = response.StatusCode
				}
				t.Fatalf("handshake: %v (status %d)", err, status)
			}
			_ = socket.CloseNow()
		})
	}
}

func TestPermitAdmissionRefusesInvalidForeignExpiredAndOutOfScope(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	_, foreignPrivate, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, f.permit(t, permitSpec{})); err != nil {
		t.Fatalf("baseline valid permit refused: %v", err)
	}
	now := time.Now().UTC()
	expired := now.Add(-10 * time.Minute)
	for name, token := range map[string]string{
		"invalid token":            "not-a-permit",
		"foreign signature":        f.permit(t, permitSpec{signer: foreignPrivate}),
		"unknown key id":           f.permit(t, permitSpec{keyID: "key-unknown"}),
		"expired permit":           f.permit(t, permitSpec{issued: expired, expires: expired.Add(4 * time.Minute)}),
		"wrong audience":           f.permit(t, permitSpec{audience: "https://other-access.test"}),
		"wrong region":             f.permit(t, permitSpec{region: "other-region"}),
		"wrong environment":        f.permit(t, permitSpec{environment: "other"}),
		"wrong authority revision": f.permit(t, permitSpec{authorityRevision: "rev-2"}),
	} {
		t.Run(name, func(t *testing.T) {
			if err := f.harness.AdmitPermit(token); err == nil {
				t.Fatal("AdmitPermit accepted a refused permit")
			}
			if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnauthorized) {
				t.Fatalf("AuthenticateDeviceToken = %v, want Unauthorized", err)
			}
			_, response, dialErr := dialHarness(t, f.harness, token, "")
			if dialErr == nil {
				t.Fatal("handshake accepted a refused permit")
			}
			if response == nil || response.StatusCode != http.StatusUnauthorized {
				t.Fatalf("handshake status = %v, want 401", response)
			}
		})
	}
}

func TestPermitAdmittedBeforeTrustChangeIsRefusedAfterRestart(t *testing.T) {
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	token := f.permit(t, permitSpec{})
	f.admit(t, token)
	f.harness.Close()
	rotatedPublic, _, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name        string
		public      ed25519.PublicKey
		env, region string
		authority   string
		allowed     bool
	}{
		{"unchanged trust still accepts", f.public, "local", "region", "rev-1", true},
		{"environment changed", f.public, "staging", "region", "rev-1", false},
		{"region changed", f.public, "local", "region-2", "rev-1", false},
		{"authority revision changed", f.public, "local", "region", "rev-2", false},
		{"signing key rotated", rotatedPublic, "local", "region", "rev-1", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := openHarnessAt(t, f.dbPath, tc.public, tc.env, tc.region, tc.authority,
				map[string][]string{"device-1": {"host-1"}})
			ctx := context.Background()
			admitErr := h.AdmitPermit(token)
			_, authErr := (authenticator{harness: h}).AuthenticateDeviceToken(ctx, token)
			if tc.allowed {
				if admitErr != nil {
					t.Fatalf("unchanged trust refused cached admission: %v", admitErr)
				}
				if authErr != nil {
					t.Fatalf("unchanged trust refused authentication: %v", authErr)
				}
				socket, _, dialErr := dialHarness(t, h, token, "?host_id=host-1")
				if dialErr != nil {
					t.Fatalf("unchanged trust handshake: %v", dialErr)
				}
				_ = socket.CloseNow()
				return
			}
			if admitErr == nil {
				t.Fatal("AdmitPermit accepted a permit admitted under the previous trust")
			}
			if !errors.Is(authErr, ws.ErrUnauthorized) {
				t.Fatalf("AuthenticateDeviceToken = %v, want Unauthorized", authErr)
			}
			_, response, dialErr := dialHarness(t, h, token, "")
			if dialErr == nil {
				t.Fatal("handshake served a permit admitted under the previous trust")
			}
			if response == nil || response.StatusCode != http.StatusUnauthorized {
				t.Fatalf("handshake status = %v, want 401", response)
			}
		})
	}
}

// A digest hit whose stored claims disagree with the presented permit is
// inconsistent state. Production AdmitSessionPermit fails closed; the harness
// must exercise that validation instead of re-admitting the verified claims.
func TestHarnessAdmissionUsesProductionCacheValidation(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	token := f.permit(t, permitSpec{})
	f.admit(t, token)
	live, err := f.harness.external.VerifySessionPermit(token, time.Now().UTC())
	if err != nil {
		t.Fatalf("verify admitted permit: %v", err)
	}
	stale := live
	stale.ProofPublicKey = append([]byte(nil), live.ProofPublicKey...)
	stale.ProofPublicKey[0] ^= 0xFF
	realStore := f.data(t)
	f.harness.store = &faultyStore{Store: realStore, credentialOverride: &stale}

	if _, err := f.authn().AuthenticateDeviceToken(ctx, token); !errors.Is(err, ws.ErrUnauthorized) {
		t.Fatalf("inconsistent cached admission accepted by auth: %v", err)
	}
	if err := f.harness.AdmitPermit(token); err == nil {
		t.Fatal("AdmitPermit accepted an inconsistent cached admission")
	}
	_, response, dialErr := dialHarness(t, f.harness, token, "")
	if dialErr == nil {
		t.Fatal("handshake served an inconsistent cached admission")
	}
	if response == nil || response.StatusCode != http.StatusUnauthorized {
		t.Fatalf("handshake status = %v, want 401", response)
	}
}

// Production admission reuses a matching cached row without rewriting it; a
// repeated AdmitPermit must therefore succeed even when admission writes fail,
// while a new permit still needs the write and surfaces unavailable.
func TestHarnessAdmitPermitCacheHitDoesNotRequireAdmissionWrite(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t, map[string][]string{"device-1": {"host-1"}})
	token := f.permit(t, permitSpec{})
	f.admit(t, token)
	realStore := f.data(t)
	f.harness.store = &faultyStore{Store: realStore, admitErr: errors.New("store down")}

	if err := f.harness.AdmitPermit(token); err != nil {
		t.Fatalf("cached AdmitPermit required an admission write: %v", err)
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, token); err != nil {
		t.Fatalf("cached authentication required an admission write: %v", err)
	}
	fresh := f.permit(t, permitSpec{session: "session-2"})
	if err := f.harness.AdmitPermit(fresh); err == nil {
		t.Fatal("new permit admitted while the store rejected writes")
	}
	if _, err := f.authn().AuthenticateDeviceToken(ctx, fresh); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("new permit with failed admission = %v, want Unavailable", err)
	}
}
