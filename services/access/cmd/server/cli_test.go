package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// adminCLIFixture is a canned loopback admin server. It records the bearer and
// the last request body so the CLI contract can be asserted without the real
// admin handler.
type adminCLIFixture struct {
	server *httptest.Server
	mu     sync.Mutex
	token  string
	path   string
	query  string
	method string
	body   []byte
	// responses maps "METHOD path" to a status and body.
	responses map[string]adminCLIResponse
}

type adminCLIResponse struct {
	status int
	body   string
}

func newAdminCLIFixture(t *testing.T) *adminCLIFixture {
	t.Helper()
	fixture := &adminCLIFixture{
		responses: map[string]adminCLIResponse{
			"POST /v1/standalone/host-enrollment-tokens": {http.StatusOK, `{
				"tokenId":"token-id","token":"raw-token","enrollUri":"whalerein://enroll?v=1&access=https%3A%2F%2Faccess.example.com&token=raw-token",
				"accessOrigin":"https://access.example.com","maxUses":1,"expiresAtUnixMs":1766450000000}`},
			"GET /v1/standalone/hosts": {http.StatusOK, `{"hosts":[
				{"hostId":"host-1","displayName":"Studio Mac","fingerprint":"fp-1","online":true,"deviceCount":2,"disabledAtUnixMs":null,"updatedAtUnixMs":1},
				{"hostId":"host-2","displayName":"Old Mac","fingerprint":"fp-2","online":false,"deviceCount":0,"disabledAtUnixMs":5,"updatedAtUnixMs":2}]}`},
			"POST /v1/standalone/hosts/host-1/revoke": {http.StatusOK, `{"hostId":"host-1","disabledAtUnixMs":7}`},
			"GET /v1/standalone/devices": {http.StatusOK, `{"devices":[
				{"deviceId":"device-1","hostId":"host-1","displayName":"","platform":"","revoked":false,"online":true}]}`},
			"DELETE /v1/devices/device-1": {http.StatusNoContent, ``},
		},
	}
	fixture.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		fixture.mu.Lock()
		fixture.token = strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer ")
		fixture.path = r.URL.Path
		fixture.query = r.URL.RawQuery
		fixture.method = r.Method
		body, _ := io.ReadAll(r.Body)
		fixture.body = body
		key := r.Method + " " + r.URL.Path
		fixture.mu.Unlock()
		response, ok := fixture.responses[key]
		if !ok {
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte(`{"error":"not_found"}`))
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(response.status)
		_, _ = w.Write([]byte(response.body))
	}))
	t.Cleanup(fixture.server.Close)
	return fixture
}

func (f *adminCLIFixture) recorded() (token, method, path, query string, body []byte) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.token, f.method, f.path, f.query, append([]byte(nil), f.body...)
}

// setAdminEnv points the CLI at the fixture with a token in the environment.
func setAdminEnv(t *testing.T, fixture *adminCLIFixture) {
	t.Helper()
	t.Setenv(adminURLEnv, fixture.server.URL)
	t.Setenv(adminTokenEnv, "admin-env-token")
	t.Setenv(adminTokenFallback, "")
}

// TestAdminCLIEnrollHostPrintsExactlyOneURI is AC-01: the default output is one
// line containing the whalerein://enroll URI, with no token echo on stderr.
func TestAdminCLIEnrollHostPrintsExactlyOneURI(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	var stdout, stderr bytes.Buffer
	code := run(context.Background(), []string{"enroll-host"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("code = %d stderr=%s", code, stderr.String())
	}
	lines := strings.Split(strings.TrimSuffix(stdout.String(), "\n"), "\n")
	if len(lines) != 1 {
		t.Fatalf("stdout is not exactly one line: %q", stdout.String())
	}
	uri := lines[0]
	if !strings.HasPrefix(uri, "whalerein://enroll?v=1&access=") || !strings.Contains(uri, "&token=raw-token") {
		t.Fatalf("uri = %q", uri)
	}
	if stderr.Len() != 0 {
		t.Fatalf("stderr = %q", stderr.String())
	}
	token, method, path, _, body := fixture.recorded()
	if token != "admin-env-token" || method != http.MethodPost || path != "/v1/standalone/host-enrollment-tokens" {
		t.Fatalf("request = %s %s token=%q", method, path, token)
	}
	var request struct {
		MaxUses    int `json:"maxUses"`
		TTLSeconds int `json:"ttlSeconds"`
	}
	if err := json.Unmarshal(body, &request); err != nil {
		t.Fatalf("request body = %s", body)
	}
	if request.MaxUses != 0 || request.TTLSeconds != 0 {
		t.Fatalf("defaults selected explicit values: %+v", request)
	}
}

func TestAdminCLIEnrollHostFlagsAndJSON(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	var stdout, stderr bytes.Buffer
	code := run(context.Background(), []string{"enroll-host", "--uses", "3", "--ttl", "90s", "--json"},
		&stdout, &stderr)
	if code != 0 {
		t.Fatalf("code = %d stderr=%s", code, stderr.String())
	}
	var response map[string]any
	if err := json.Unmarshal(stdout.Bytes(), &response); err != nil {
		t.Fatalf("json output = %s", stdout.String())
	}
	if response["enrollUri"] == "" || response["tokenId"] != "token-id" {
		t.Fatalf("json response = %v", response)
	}
	_, _, _, _, body := fixture.recorded()
	var request struct {
		MaxUses    int `json:"maxUses"`
		TTLSeconds int `json:"ttlSeconds"`
	}
	if err := json.Unmarshal(body, &request); err != nil {
		t.Fatal(err)
	}
	if request.MaxUses != 3 || request.TTLSeconds != 90 {
		t.Fatalf("request = %+v", request)
	}
	// A one-line JSON document is still one line for scripts.
	if strings.Count(strings.TrimSpace(stdout.String()), "\n") != 0 {
		t.Fatalf("json output is not one line: %q", stdout.String())
	}
}

// TestAdminCLICredentialOrder covers environment -> --env-file -> stdin.
func TestAdminCLICredentialOrder(t *testing.T) {
	t.Run("environment wins over env file", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		setAdminEnv(t, fixture)
		envFile := writeAdminEnvFile(t, "file-token")
		var stdout, stderr bytes.Buffer
		code := run(context.Background(), []string{"enroll-host", "--env-file", envFile}, &stdout, &stderr)
		if code != 0 {
			t.Fatalf("code = %d stderr=%s", code, stderr.String())
		}
		if token, _, _, _, _ := fixture.recorded(); token != "admin-env-token" {
			t.Fatalf("token = %q, want the environment token", token)
		}
	})
	t.Run("env file when the environment is empty", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		t.Setenv(adminURLEnv, "")
		t.Setenv(adminTokenEnv, "")
		t.Setenv(adminTokenFallback, "")
		envFile := writeAdminEnvFile(t, "file-token")
		raw, err := os.ReadFile(envFile)
		if err != nil {
			t.Fatal(err)
		}
		raw = append(raw, []byte("\n"+adminURLEnv+"="+fixture.server.URL+"\n")...)
		if err := os.WriteFile(envFile, raw, 0o600); err != nil {
			t.Fatal(err)
		}
		var stdout, stderr bytes.Buffer
		code := run(context.Background(), []string{"hosts", "list", "--env-file", envFile}, &stdout, &stderr)
		if code != 0 {
			t.Fatalf("code = %d stderr=%s", code, stderr.String())
		}
		if token, _, _, _, _ := fixture.recorded(); token != "file-token" {
			t.Fatalf("token = %q, want the env-file token", token)
		}
	})
	t.Run("stdin fallback", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		t.Setenv(adminURLEnv, fixture.server.URL)
		t.Setenv(adminTokenEnv, "")
		t.Setenv(adminTokenFallback, "")
		var stdout, stderr bytes.Buffer
		code := runAdminCLI(context.Background(), []string{"enroll-host", "--admin-token-stdin"},
			strings.NewReader("stdin-token\n"), &stdout, &stderr)
		if code != 0 {
			t.Fatalf("code = %d stderr=%s", code, stderr.String())
		}
		if token, _, _, _, _ := fixture.recorded(); token != "stdin-token" {
			t.Fatalf("token = %q, want the stdin token", token)
		}
	})
	t.Run("missing credential names the sources", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		t.Setenv(adminURLEnv, fixture.server.URL)
		t.Setenv(adminTokenEnv, "")
		t.Setenv(adminTokenFallback, "")
		var stdout, stderr bytes.Buffer
		code := run(context.Background(), []string{"enroll-host"}, &stdout, &stderr)
		if code != 2 {
			t.Fatalf("code = %d", code)
		}
		for _, want := range []string{adminTokenEnv, "--env-file", "--admin-token-stdin"} {
			if !strings.Contains(stderr.String(), want) {
				t.Fatalf("stderr = %q, missing %q", stderr.String(), want)
			}
		}
	})
	t.Run("fallback environment name", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		t.Setenv(adminURLEnv, fixture.server.URL)
		t.Setenv(adminTokenEnv, "")
		t.Setenv(adminTokenFallback, "legacy-admin-token")
		var stdout, stderr bytes.Buffer
		if code := run(context.Background(), []string{"hosts", "list"}, &stdout, &stderr); code != 0 {
			t.Fatalf("code = %d stderr=%s", code, stderr.String())
		}
		if token, _, _, _, _ := fixture.recorded(); token != "legacy-admin-token" {
			t.Fatalf("token = %q", token)
		}
	})
}

// TestAdminCLIHasNoPlaintextAdminTokenFlag is AC-18: the flag must not exist.
func TestAdminCLIHasNoPlaintextAdminTokenFlag(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	for _, command := range [][]string{
		{"enroll-host", "--admin-token", "leaked"},
		{"hosts", "list", "--admin-token", "leaked"},
		{"devices", "list", "--admin-token", "leaked"},
	} {
		var stdout, stderr bytes.Buffer
		if code := run(context.Background(), command, &stdout, &stderr); code != 2 {
			t.Fatalf("%v code = %d", command, code)
		}
		if !strings.Contains(stderr.String(), "flag provided but not defined") {
			t.Fatalf("%v stderr = %q", command, stderr.String())
		}
		if strings.Contains(stderr.String(), "leaked") {
			t.Fatalf("%v echoed the submitted flag value", command)
		}
	}
}

func TestAdminCLIHostsAndDevicesCommands(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)

	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"hosts", "list"}, &stdout, &stderr); code != 0 {
		t.Fatalf("hosts list code = %d stderr=%s", code, stderr.String())
	}
	lines := strings.Split(strings.TrimSpace(stdout.String()), "\n")
	if len(lines) != 2 || !strings.HasPrefix(lines[0], "host-1\tactive\tStudio Mac") ||
		!strings.Contains(lines[1], "disabled") {
		t.Fatalf("hosts list = %q", stdout.String())
	}

	stdout.Reset()
	if code := run(context.Background(), []string{"hosts", "list", "--json"}, &stdout, &stderr); code != 0 {
		t.Fatalf("hosts json code = %d", code)
	}
	if !strings.Contains(stdout.String(), `"hostId":"host-1"`) {
		t.Fatalf("hosts json = %q", stdout.String())
	}

	stdout.Reset()
	if code := run(context.Background(), []string{"hosts", "revoke", "host-1"}, &stdout, &stderr); code != 0 {
		t.Fatalf("hosts revoke code = %d stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "host-1") || !strings.Contains(stdout.String(), "disabled_at_unix_ms=7") {
		t.Fatalf("hosts revoke = %q", stdout.String())
	}

	stdout.Reset()
	if code := run(context.Background(), []string{"devices", "list", "--host", "host-1"}, &stdout, &stderr); code != 0 {
		t.Fatalf("devices list code = %d stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "device-1\thost-1\trevoked=false") {
		t.Fatalf("devices list = %q", stdout.String())
	}
	if _, _, _, query, _ := fixture.recorded(); !strings.Contains(query, "hostId=host-1") {
		t.Fatalf("devices query = %q", query)
	}

	stdout.Reset()
	if code := run(context.Background(), []string{"devices", "revoke", "device-1"}, &stdout, &stderr); code != 0 {
		t.Fatalf("devices revoke code = %d stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "device-1\tdevice_revoked") {
		t.Fatalf("devices revoke = %q", stdout.String())
	}
}

func TestAdminCLIUsageErrors(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	cases := [][]string{
		{"hosts"},
		{"hosts", "unknown"},
		{"hosts", "revoke"},
		{"devices"},
		{"devices", "unknown"},
		{"devices", "revoke"},
		{"enroll-host", "extra"},
		{"hosts", "list", "extra"},
		{"devices", "list", "extra"},
	}
	for _, command := range cases {
		var stdout, stderr bytes.Buffer
		if code := run(context.Background(), command, &stdout, &stderr); code != 2 {
			t.Fatalf("%v code = %d stderr=%q", command, code, stderr.String())
		}
		if stderr.Len() == 0 {
			t.Fatalf("%v produced no usage error", command)
		}
	}
}

func TestAdminCLIReportsHTTPFailuresWithoutSecrets(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	fixture.responses["POST /v1/standalone/host-enrollment-tokens"] = adminCLIResponse{
		http.StatusUnauthorized, `{"error":"unauthorized","message":"admin bearer token required"}`,
	}
	var stdout, stderr bytes.Buffer
	code := run(context.Background(), []string{"enroll-host"}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("code = %d", code)
	}
	if !strings.Contains(stderr.String(), "401") || !strings.Contains(stderr.String(), "unauthorized") {
		t.Fatalf("stderr = %q", stderr.String())
	}
	if strings.Contains(stderr.String(), "admin-env-token") {
		t.Fatal("stderr leaked the admin token")
	}
}

func TestAdminCLIRejectsInvalidAdminURL(t *testing.T) {
	t.Setenv(adminURLEnv, "not-a-url")
	t.Setenv(adminTokenEnv, "token")
	var stdout, stderr bytes.Buffer
	code := runAdminCLI(context.Background(), []string{"enroll-host"}, nil, &stdout, &stderr)
	if code != 2 || !strings.Contains(stderr.String(), "URL") {
		t.Fatalf("code = %d stderr=%q", code, stderr.String())
	}
}

func TestAdminCLIEnvironmentFileParsing(t *testing.T) {
	path := filepath.Join(t.TempDir(), "admin.env")
	content := "# comment\n\nexport WHALEREIN_ACCESS_ADMIN_URL=http://127.0.0.1:1\nexport WHALEREIN_ACCESS_ADMIN_TOKEN=\"quoted-token\"\nmalformed line\n"
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	values, err := readAdminEnvFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if values[adminURLEnv] != "http://127.0.0.1:1" || values[adminTokenEnv] != "quoted-token" {
		t.Fatalf("values = %v", values)
	}
	if _, err := readAdminEnvFile(filepath.Join(t.TempDir(), "missing")); err == nil {
		t.Fatal("missing env file accepted")
	}
}

// TestSubcommandDispatchKeepsServerFlagBehavior proves the no-subcommand path
// still rejects a positional argument instead of treating it as a command.
func TestSubcommandDispatchKeepsServerFlagBehavior(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"positional"}, &stdout, &stderr); code != 2 {
		t.Fatalf("positional code = %d", code)
	}
	if code := run(context.Background(), []string{"-version"}, &stdout, &stderr); code != 0 {
		t.Fatalf("version code = %d", code)
	}
}

// TestAdminCLIEnrollmentResponseMustCarryURI covers a malformed admin response.
func TestAdminCLIEnrollmentResponseMustCarryURI(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	fixture.responses["POST /v1/standalone/host-enrollment-tokens"] = adminCLIResponse{
		http.StatusOK, `{"tokenId":"token-id"}`,
	}
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"enroll-host"}, &stdout, &stderr); code != 1 {
		t.Fatalf("code = %d stderr=%s", code, stderr.String())
	}
}

// writeAdminEnvFile writes a minimal env file with one token.
func writeAdminEnvFile(t *testing.T, token string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "admin.env")
	if err := os.WriteFile(path, []byte(adminTokenEnv+"="+token+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

// TestAdminCLIBase64TokenCompatibility keeps the CLI decoders honest about
// standard base64 values in JSON responses.
func TestAdminCLIBase64TokenCompatibility(t *testing.T) {
	raw := base64.RawURLEncoding.EncodeToString([]byte("01234567890123456789012345678901"))
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	fixture.responses["POST /v1/standalone/host-enrollment-tokens"] = adminCLIResponse{
		http.StatusOK, `{"tokenId":"id","token":"` + raw + `","enrollUri":"whalerein://enroll?v=1&access=x&token=` + raw + `","accessOrigin":"https://access.example.com","maxUses":1,"expiresAtUnixMs":1}`,
	}
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"enroll-host"}, &stdout, &stderr); code != 0 {
		t.Fatalf("code = %d stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "token="+raw) {
		t.Fatalf("stdout = %q", stdout.String())
	}
}
