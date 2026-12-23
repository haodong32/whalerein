//go:build acceptance

package acceptance

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

// Standalone Access fail-closed Host authentication needs two things a
// synthetic acceptance Host cannot invent: a minted one-time enrollment code
// and a per-Host relay credential. The helpers here drive the real admin and
// public enrollment planes, then hand the credential to the WebSocket fixture.
//
// None of these helpers prints the enrollment token, the enrollment URI or the
// relay credential: they are credentials, and the acceptance suite's log scan
// asserts that they never reach a log.

// enrollTranscriptPrefix is the first line of the signed enrollment transcript,
// fixed by the Standalone wire contract and mirrored by Access and the Hub.
const enrollTranscriptPrefix = "whalerein/v1/standalone-host-enroll-v1"

// enrollmentCode is one redeemed-code input: the Access origin the code was
// minted for and the raw one-time token.
type enrollmentCode struct {
	origin string
	token  string
}

// mintEnrollmentViaContainer mints one enrollment code through the admin CLI
// inside the running Access container. The admin listener is loopback-only
// inside the container, so it is never published on the host.
func mintEnrollmentViaContainer(t *testing.T, container string) string {
	t.Helper()
	return mintEnrollmentCode(t, nil, "docker", "exec", container, "whalerein-access", "enroll-host")
}

// mintEnrollmentViaLocalRuntime mints one enrollment code from a locally
// started Access runtime's loopback admin listener.
func mintEnrollmentViaLocalRuntime(t *testing.T, binary, adminURL, adminToken string) string {
	t.Helper()
	return mintEnrollmentCode(t, []string{
		"WHALEREIN_ACCESS_ADMIN_URL=" + adminURL,
		"WHALEREIN_ACCESS_ADMIN_TOKEN=" + adminToken,
	}, binary, "enroll-host")
}

// mintEnrollmentCode runs `whalerein-access enroll-host` and returns its single
// output line. The CLI is the documented admin entry point and prints exactly
// one URI. A failure never echoes captured output, which can contain that URI.
func mintEnrollmentCode(t *testing.T, extraEnv []string, command ...string) string {
	t.Helper()
	child := exec.Command(command[0], command[1:]...)
	child.Dir = repositoryRoot()
	child.Env = append(os.Environ(), extraEnv...)
	output, err := child.Output()
	if err != nil {
		t.Fatalf("mint a Standalone Host enrollment code: %v", err)
	}
	uri := strings.TrimSpace(string(output))
	if !strings.HasPrefix(uri, "whalerein://enroll?") {
		t.Fatal("enroll-host did not print a whalerein://enroll URI")
	}
	return uri
}

// parseEnrollmentURI validates the documented grammar and returns the origin
// and raw token.
func parseEnrollmentURI(t *testing.T, raw string) enrollmentCode {
	t.Helper()
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Scheme != "whalerein" || parsed.Host != "enroll" {
		t.Fatal("enrollment code is not a whalerein://enroll URI")
	}
	query := parsed.Query()
	if query.Get("v") != "1" {
		t.Fatal("enrollment code version is not supported")
	}
	token := query.Get("token")
	rawToken, err := base64.RawURLEncoding.DecodeString(token)
	if err != nil || len(rawToken) != 32 {
		t.Fatal("enrollment code token is not a valid one-time token")
	}
	origin := query.Get("access")
	access, err := url.Parse(origin)
	if err != nil || access.Host == "" ||
		(access.Scheme != "http" && access.Scheme != "https") ||
		(access.Path != "" && access.Path != "/") || access.RawQuery != "" || access.Fragment != "" {
		t.Fatal("enrollment code access is not an absolute http(s) origin")
	}
	return enrollmentCode{origin: access.Scheme + "://" + access.Host, token: token}
}

// redeemEnrollment redeems one code over the public enrollment endpoint with a
// proof of possession of the harness Host identity, then returns the one-time
// relay credential for the WebSocket bearer.
func redeemEnrollment(t *testing.T, code enrollmentCode, hostID, displayName, osFamily string, signingKey ed25519.PrivateKey) string {
	t.Helper()
	hybridPublicKey := testfixture.PublicKey(signingKey.Public().(ed25519.PublicKey))
	fingerprint := identity.Fingerprint(hybridPublicKey)
	encodedKey := base64.StdEncoding.EncodeToString(hybridPublicKey)
	signedAt := time.Now().UnixMilli()
	transcript := fmt.Sprintf("%s\n|%s\n|%s\n|%s\n|%s\n|%d",
		enrollTranscriptPrefix, code.origin, hostID, fingerprint, encodedKey, signedAt)
	signature := testfixture.Sign(signingKey, []byte(transcript))
	payload, err := json.Marshal(map[string]any{
		"token":           code.token,
		"hostId":          hostID,
		"displayName":     displayName,
		"osFamily":        osFamily,
		"hybridPublicKey": encodedKey,
		"fingerprint":     fingerprint,
		"signedAtUnixMs":  signedAt,
		"signature":       base64.StdEncoding.EncodeToString(signature),
	})
	if err != nil {
		t.Fatalf("encode enrollment request: %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	request, err := http.NewRequestWithContext(ctx, http.MethodPost,
		code.origin+"/v1/standalone/hosts/enroll", bytes.NewReader(payload))
	if err != nil {
		t.Fatalf("build enrollment request: %v", err)
	}
	request.Header.Set("Content-Type", "application/json")
	response, err := (&http.Client{Timeout: 15 * time.Second}).Do(request)
	if err != nil {
		t.Fatalf("redeem enrollment code: %v", err)
	}
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, 64<<10))
	if err != nil {
		t.Fatalf("read enrollment response: %v", err)
	}
	if response.StatusCode != http.StatusOK {
		t.Fatalf("enrollment returned status %d", response.StatusCode)
	}
	var enrolled struct {
		HostID          string `json:"hostId"`
		AccessOrigin    string `json:"accessOrigin"`
		WSURL           string `json:"wsUrl"`
		AuthorityID     string `json:"authorityId"`
		RelayCredential string `json:"relayCredential"`
	}
	if err := json.Unmarshal(body, &enrolled); err != nil {
		t.Fatalf("decode enrollment response: %v", err)
	}
	if enrolled.HostID != hostID {
		t.Fatalf("enrollment registered Host %q instead of %q", enrolled.HostID, hostID)
	}
	if strings.TrimRight(enrolled.AccessOrigin, "/") != code.origin {
		t.Fatal("enrollment response named a different Access origin")
	}
	credential, err := base64.RawURLEncoding.DecodeString(enrolled.RelayCredential)
	if err != nil || len(credential) != 32 {
		t.Fatal("enrollment response carried no valid relay credential")
	}
	return enrolled.RelayCredential
}
