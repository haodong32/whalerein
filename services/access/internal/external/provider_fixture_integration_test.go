package external_test

// R10 end-to-end coverage against the real account-provider HTTP fixture.
//
// Unlike the in-process fixture in integration_test.go, this test builds and
// starts tools/account-provider/cmd/provider as a separate process, pins the
// verification keys it publishes over its public metadata endpoint, and drives
// stock Access through enrollment, Host-proof status read and credential
// replacement. The provider process shares no package with Access; the Host
// proof strings are rendered here from the documented WIRE text, not from
// Access helpers. A canonical or proof drift on either side therefore fails
// this test rather than passing an Access self-consistency check.

import (
	"bytes"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"google.golang.org/protobuf/encoding/protojson"
)

const providerFixtureSource = "./tools/account-provider/cmd/provider"

type providerMetadata struct {
	ServiceIdentity  string `json:"serviceIdentity"`
	Issuer           string `json:"issuer"`
	Region           string `json:"region"`
	VerificationKeys []struct {
		KeyID     string `json:"keyId"`
		Key       string `json:"key"`
		NotBefore int64  `json:"notBefore"`
		NotAfter  int64  `json:"notAfter"`
	} `json:"verificationKeys"`
}

// processProvider is the real account-provider HTTP fixture running in its own
// process. It implements accountProvider for the shared Access harness.
type processProvider struct {
	baseURL  string
	metadata providerMetadata
	client   *http.Client
}

func repositoryRoot(t *testing.T) string {
	t.Helper()
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller could not locate the test source")
	}
	dir, err := filepath.Abs(filepath.Dir(file))
	if err != nil {
		t.Fatal(err)
	}
	for {
		if _, err := os.Stat(filepath.Join(dir, "go.mod")); err == nil {
			return dir
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			t.Fatal("go.mod not found above the test source")
		}
		dir = parent
	}
}

func buildProviderFixture(t *testing.T) string {
	t.Helper()
	goTool, err := exec.LookPath("go")
	if err != nil {
		if goroot := runtime.GOROOT(); goroot != "" {
			candidate := filepath.Join(goroot, "bin", "go")
			if runtime.GOOS == "windows" {
				candidate += ".exe"
			}
			if _, statErr := os.Stat(candidate); statErr == nil {
				goTool, err = candidate, nil
			}
		}
		if err != nil {
			t.Fatalf("locate the Go toolchain for the account-provider fixture: %v", err)
		}
	}
	binary := filepath.Join(t.TempDir(), "account-provider")
	if runtime.GOOS == "windows" {
		binary += ".exe"
	}
	build := exec.Command(goTool, "build", "-o", binary, providerFixtureSource)
	build.Dir = repositoryRoot(t)
	if output, err := build.CombinedOutput(); err != nil {
		t.Fatalf("build real account-provider fixture: %v\n%s", err, output)
	}
	return binary
}

func freeListenAddress(t *testing.T) string {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	if err := listener.Close(); err != nil {
		t.Fatal(err)
	}
	return address
}

func startProviderFixture(t *testing.T, binary string) string {
	t.Helper()
	address := freeListenAddress(t)
	var output bytes.Buffer
	command := exec.Command(
		binary,
		"-listen", address,
		"-issuer", issuerID,
		"-service-identity", serviceURL,
		"-ws-url", "wss://access.fixture.test/v1/ws",
		"-region", regionID,
	)
	command.Stdout = &output
	command.Stderr = &output
	if err := command.Start(); err != nil {
		t.Fatalf("start real account-provider fixture: %v", err)
	}
	stop := func() {
		_ = command.Process.Kill()
		_, _ = command.Process.Wait()
	}
	t.Cleanup(stop)
	baseURL := "http://" + address
	waitFor := time.Now().Add(5 * time.Second)
	client := &http.Client{Timeout: 250 * time.Millisecond}
	for {
		response, err := client.Get(baseURL + "/healthz")
		if err == nil {
			_, _ = io.Copy(io.Discard, response.Body)
			_ = response.Body.Close()
			if response.StatusCode == http.StatusOK {
				return baseURL
			}
		}
		if time.Now().After(waitFor) {
			stop()
			t.Fatalf("real account-provider fixture did not become healthy: %v\n%s", err, output.String())
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func fetchProviderMetadata(t *testing.T, baseURL string) providerMetadata {
	t.Helper()
	client := &http.Client{Timeout: 2 * time.Second}
	response, err := client.Get(baseURL + "/v1/.well-known/whalerein-account")
	if err != nil {
		t.Fatalf("read account-provider metadata: %v", err)
	}
	defer func() { _ = response.Body.Close() }()
	payload, err := io.ReadAll(io.LimitReader(response.Body, 1<<20))
	if err != nil {
		t.Fatal(err)
	}
	if response.StatusCode != http.StatusOK {
		t.Fatalf("account-provider metadata returned %d: %s", response.StatusCode, payload)
	}
	var metadata providerMetadata
	if err := json.Unmarshal(payload, &metadata); err != nil {
		t.Fatalf("decode account-provider metadata: %v", err)
	}
	if metadata.Issuer != issuerID || metadata.ServiceIdentity != serviceURL || metadata.Region != regionID {
		t.Fatalf("unexpected account-provider metadata identity: %+v", metadata)
	}
	if len(metadata.VerificationKeys) == 0 {
		t.Fatal("account-provider metadata published no verification keys")
	}
	return metadata
}

func newProcessProvider(t *testing.T) *processProvider {
	t.Helper()
	binary := buildProviderFixture(t)
	baseURL := startProviderFixture(t, binary)
	return &processProvider{
		baseURL:  baseURL,
		metadata: fetchProviderMetadata(t, baseURL),
		client:   &http.Client{Timeout: 5 * time.Second},
	}
}

// trust mirrors the provider's published O1 metadata into Access's pinned
// trust configuration and returns the currently active verification key.
func (p *processProvider) trust(t *testing.T) (external.Trust, ed25519.PublicKey) {
	t.Helper()
	now := time.Now().UTC().UnixMilli()
	var active ed25519.PublicKey
	keys := make([]external.VerificationKey, 0, len(p.metadata.VerificationKeys))
	for _, entry := range p.metadata.VerificationKeys {
		publicKey, err := base64.RawURLEncoding.DecodeString(entry.Key)
		if err != nil || len(publicKey) != ed25519.PublicKeySize {
			t.Fatalf("provider published an invalid key %q", entry.KeyID)
		}
		key := external.VerificationKey{
			ID:        entry.KeyID,
			PublicKey: ed25519.PublicKey(publicKey),
			NotBefore: time.UnixMilli(entry.NotBefore),
			NotAfter:  time.UnixMilli(entry.NotAfter),
		}
		keys = append(keys, key)
		if entry.NotBefore <= now && now < entry.NotAfter {
			active = key.PublicKey
		}
	}
	if active == nil {
		t.Fatal("provider metadata has no key active at the current time")
	}
	return external.Trust{
		Issuer:          p.metadata.Issuer,
		ServiceIdentity: p.metadata.ServiceIdentity,
		Region:          p.metadata.Region,
		Keys:            keys,
	}, active
}

func encodeRawURLKeys(keys [][]byte) []string {
	if keys == nil {
		return nil
	}
	encoded := make([]string, 0, len(keys))
	for _, key := range keys {
		encoded = append(encoded, base64.RawURLEncoding.EncodeToString(key))
	}
	return encoded
}

func decodeRawURLKeys(t *testing.T, keys []string) [][]byte {
	t.Helper()
	if keys == nil {
		return nil
	}
	decoded := make([][]byte, 0, len(keys))
	for _, key := range keys {
		value, err := base64.RawURLEncoding.DecodeString(key)
		if err != nil {
			t.Fatalf("provider returned malformed key material: %v", err)
		}
		decoded = append(decoded, value)
	}
	return decoded
}

type providerIssuanceRequest struct {
	Purpose               string   `json:"purpose"`
	AuthorizationID       string   `json:"authorizationId,omitempty"`
	WorkspaceID           string   `json:"workspaceId"`
	HostID                string   `json:"hostId,omitempty"`
	HostPubkeys           []string `json:"hostPubkeys,omitempty"`
	DeviceID              string   `json:"deviceId,omitempty"`
	DevicePubkeys         []string `json:"devicePubkeys,omitempty"`
	OperationID           string   `json:"operationId,omitempty"`
	EnrollmentRevision    string   `json:"enrollmentRevision,omitempty"`
	Precondition          string   `json:"precondition,omitempty"`
	ExpectedRevision      string   `json:"expectedRevision,omitempty"`
	SessionProofPublicKey string   `json:"sessionProofPublicKey,omitempty"`
	IssuedAtUnixMS        *int64   `json:"issuedAtUnixMs,omitempty"`
	ExpiresAtUnixMS       *int64   `json:"expiresAtUnixMs,omitempty"`
}

type providerAuthorizationJSON struct {
	AuthVersion           string   `json:"authVersion"`
	AuthorizationID       string   `json:"authorizationId"`
	Issuer                string   `json:"issuer"`
	Audience              string   `json:"audience"`
	Purpose               string   `json:"purpose"`
	WorkspaceID           string   `json:"workspaceId"`
	RegionID              string   `json:"regionId"`
	OperationID           string   `json:"operationId"`
	EnrollmentRevision    string   `json:"enrollmentRevision"`
	Precondition          string   `json:"precondition"`
	ExpectedRevision      string   `json:"expectedRevision"`
	HostID                string   `json:"hostId"`
	HostPubkeys           []string `json:"hostPubkeys"`
	DeviceID              string   `json:"deviceId"`
	DevicePubkeys         []string `json:"devicePubkeys"`
	IssuedAtUnixMS        int64    `json:"issuedAtUnixMs"`
	ExpiresAtUnixMS       int64    `json:"expiresAtUnixMs"`
	Nonce                 string   `json:"nonce"`
	SessionProofPublicKey string   `json:"sessionProofPublicKey"`
	KeyID                 string   `json:"keyId"`
	Signature             string   `json:"signature"`
}

func decodeRawURLField(t *testing.T, field, value string) []byte {
	t.Helper()
	if value == "" {
		return nil
	}
	decoded, err := base64.RawURLEncoding.DecodeString(value)
	if err != nil {
		t.Fatalf("provider returned malformed %s: %v", field, err)
	}
	return decoded
}

// issue asks the real provider process to mint an authorization. The provider
// picks the active key, generates the nonce and signs its own canonical text;
// this test only maps the HTTP JSON reply back into the public protobuf shape.
func (p *processProvider) issue(t *testing.T, auth *whalereinv1.ExternalAuthorization) *whalereinv1.ExternalAuthorization {
	t.Helper()
	request := providerIssuanceRequest{
		Purpose:               auth.GetPurpose(),
		AuthorizationID:       auth.GetAuthorizationId(),
		WorkspaceID:           auth.GetWorkspaceId(),
		HostID:                auth.GetHostId(),
		HostPubkeys:           encodeRawURLKeys(auth.GetHostPublicKeys()),
		DeviceID:              auth.GetDeviceId(),
		DevicePubkeys:         encodeRawURLKeys(auth.GetDevicePublicKeys()),
		OperationID:           auth.GetOperationId(),
		EnrollmentRevision:    auth.GetEnrollmentRevision(),
		Precondition:          auth.GetPrecondition(),
		ExpectedRevision:      auth.GetExpectedRevision(),
		SessionProofPublicKey: "",
	}
	if key := auth.GetSessionProofPublicKey(); len(key) > 0 {
		request.SessionProofPublicKey = base64.RawURLEncoding.EncodeToString(key)
	}
	if issuedAt := auth.GetIssuedAtUnixMs(); issuedAt != 0 {
		request.IssuedAtUnixMS = &issuedAt
	}
	if expiresAt := auth.GetExpiresAtUnixMs(); expiresAt != 0 {
		request.ExpiresAtUnixMS = &expiresAt
	}
	body, err := json.Marshal(request)
	if err != nil {
		t.Fatal(err)
	}
	response, err := p.client.Post(p.baseURL+"/fixture/authorizations", "application/json", bytes.NewReader(body))
	if err != nil {
		t.Fatalf("request authorization from real provider: %v", err)
	}
	defer func() { _ = response.Body.Close() }()
	payload, err := io.ReadAll(io.LimitReader(response.Body, 2<<20))
	if err != nil {
		t.Fatal(err)
	}
	if response.StatusCode != http.StatusCreated {
		t.Fatalf("real provider refused issuance with %d: %s", response.StatusCode, payload)
	}
	var issued struct {
		Authorization providerAuthorizationJSON `json:"authorization"`
	}
	if err := json.Unmarshal(payload, &issued); err != nil {
		t.Fatalf("decode real provider issuance: %v", err)
	}
	authorization := issued.Authorization
	nonce := decodeRawURLField(t, "nonce", authorization.Nonce)
	signature := decodeRawURLField(t, "signature", authorization.Signature)
	return &whalereinv1.ExternalAuthorization{
		AuthVersion:           authorization.AuthVersion,
		AuthorizationId:       authorization.AuthorizationID,
		Issuer:                authorization.Issuer,
		Audience:              authorization.Audience,
		Purpose:               authorization.Purpose,
		WorkspaceId:           authorization.WorkspaceID,
		RegionId:              authorization.RegionID,
		OperationId:           authorization.OperationID,
		EnrollmentRevision:    authorization.EnrollmentRevision,
		Precondition:          authorization.Precondition,
		ExpectedRevision:      authorization.ExpectedRevision,
		HostId:                authorization.HostID,
		HostPublicKeys:        decodeRawURLKeys(t, authorization.HostPubkeys),
		DeviceId:              authorization.DeviceID,
		DevicePublicKeys:      decodeRawURLKeys(t, authorization.DevicePubkeys),
		IssuedAtUnixMs:        authorization.IssuedAtUnixMS,
		ExpiresAtUnixMs:       authorization.ExpiresAtUnixMS,
		Nonce:                 nonce,
		SessionProofPublicKey: decodeRawURLField(t, "sessionProofPublicKey", authorization.SessionProofPublicKey),
		KeyId:                 authorization.KeyID,
		Signature:             signature,
	}
}

// TestEnrollmentAndReplacementAgainstRealAccountProviderFixture drives stock
// Access against the real separate account-provider process: enrollment with a
// provider-issued authorization and independent Host enrollment proof, a
// Host-proof status read, and credential replacement with a provider-issued
// recovery authorization plus independent Host ownership proof.
func TestEnrollmentAndReplacementAgainstRealAccountProviderFixture(t *testing.T) {
	provider := newProcessProvider(t)
	h := newHarnessWithProvider(t, provider)
	now := time.Now().UTC()

	status, enrolled := h.enroll(t, "host-real", "ws-fixture-real", "op-real", now, now.Add(5*time.Minute))
	if status != http.StatusOK || enrolled.GetCredential() == nil {
		t.Fatalf("real-provider enrollment failed: %d %+v", status, enrolled)
	}
	if got := enrolled.GetCredential().GetAuthorityPublicKey(); string(got) != string(h.authorityKey) {
		t.Fatalf("credential authority key does not match the provider-published active key")
	}
	if enrolled.GetStatus().GetState() != whalereinv1.EnrollmentState_enrollment_pending {
		t.Fatalf("unexpected enrollment state %v", enrolled.GetStatus().GetState())
	}

	// A Host-proof status read exercises the independently rendered
	// whalerein/v1/host-proof-v1 text on the Host fixture side.
	statusProof := hostProof(
		t,
		h.signingKeys["host-real"],
		external.PurposeEnrollmentStatus,
		"host-real",
		"op-real",
		now,
		"cmVhbC1wcm92aWRlci1zdGF0dXM",
	)
	code, payload := h.do(t, http.MethodGet, "/v1/hosts/host-real/enrollment", nil,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, statusProof)})
	if code != http.StatusOK {
		t.Fatalf("real-provider Host-proof status read failed: %d %s", code, payload)
	}
	var readback whalereinv1.HostEnrollmentStatus
	if err := protojson.Unmarshal(payload, &readback); err != nil {
		t.Fatalf("decode status read: %v", err)
	}
	if readback.GetState() != whalereinv1.EnrollmentState_enrollment_pending ||
		readback.GetEnrollmentRevision() != enrolled.GetStatus().GetEnrollmentRevision() {
		t.Fatalf("status read does not match the committed enrollment: %+v", &readback)
	}

	// A provider-issued recovery authorization plus an independent Host
	// ownership proof replaces the credential exactly once.
	recovery := provider.issue(t, &whalereinv1.ExternalAuthorization{
		AuthVersion:        external.AuthVersion,
		AuthorizationId:    "auth-real-recovery",
		Purpose:            external.PurposeHostCredentialRecovery,
		WorkspaceId:        "ws-fixture-real",
		RegionId:           regionID,
		OperationId:        "op-real-recovery",
		HostId:             "host-real",
		EnrollmentRevision: enrolled.GetStatus().GetEnrollmentRevision(),
		IssuedAtUnixMs:     now.UnixMilli(),
		ExpiresAtUnixMs:    now.Add(5 * time.Minute).UnixMilli(),
		Nonce:              []byte("real-provider-recovery"),
	})
	replacementProof := hostProof(
		t,
		h.signingKeys["host-real"],
		external.PurposeCredentialReplacement,
		"host-real",
		recovery.GetAuthorizationId(),
		now,
		"cmVhbC1wcm92aWRlci1yZXBsYWNl",
	)
	body, err := json.Marshal(map[string]any{"authorization": recovery})
	if err != nil {
		t.Fatal(err)
	}
	code, payload = h.do(t, http.MethodPost, "/v1/enrollments/hosts/host-real/credential", body,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, replacementProof)})
	if code != http.StatusOK {
		t.Fatalf("real-provider credential replacement failed: %d %s", code, payload)
	}
	var replaced struct {
		Credential struct {
			HostID   string `json:"hostId"`
			Username string `json:"username"`
			Password string `json:"password"`
		} `json:"credential"`
	}
	if err := json.Unmarshal(payload, &replaced); err != nil {
		t.Fatalf("decode replacement: %v", err)
	}
	if replaced.Credential.Password == "" || replaced.Credential.Username != "host:host-real" {
		t.Fatalf("unexpected replacement credential %+v", replaced.Credential)
	}
	if replaced.Credential.Password == enrolled.GetCredential().GetPassword() {
		t.Fatal("the replacement must invalidate the previous credential")
	}
}
