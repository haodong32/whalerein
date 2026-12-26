package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// TestAdminCLISubcommandDetection pins the dispatch predicate so a server flag
// or a mistyped positional argument never becomes a subcommand.
func TestAdminCLISubcommandDetection(t *testing.T) {
	for _, args := range [][]string{nil, {}, {"-version"}, {"unknown"}, {"enroll"}, {"Enroll-host"}} {
		if isAdminSubcommand(args) {
			t.Fatalf("args %v treated as a subcommand", args)
		}
	}
	for _, args := range [][]string{{"enroll-host"}, {"hosts", "list"}, {"devices"}} {
		if !isAdminSubcommand(args) {
			t.Fatalf("args %v not treated as a subcommand", args)
		}
	}
}

func TestAdminCLIUnknownSubcommandAndBadFlags(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code, err := runAdminCommand(context.Background(), []string{"bogus"}, nil, &stdout); code != 2 || err == nil {
		t.Fatalf("unknown subcommand = %d %v", code, err)
	}
	// A malformed flag value is a usage error, not a runtime failure.
	for _, args := range [][]string{
		{"enroll-host", "--uses", "not-a-number"},
		{"enroll-host", "--ttl", "not-a-duration"},
		{"hosts", "list", "--json=maybe"},
		{"devices", "list", "--host"},
	} {
		stdout.Reset()
		stderr.Reset()
		if code := run(context.Background(), args, &stdout, &stderr); code != 2 {
			t.Fatalf("%v code = %d stderr=%q", args, code, stderr.String())
		}
	}
}

// TestAdminCLIAdminResponseErrorShapes covers the non-JSON fallback and the
// message-bearing error body.
func TestAdminCLIAdminResponseErrorShapes(t *testing.T) {
	err := adminResponseError(http.StatusBadGateway, []byte("upstream down"))
	if !strings.Contains(err.Error(), "502") || strings.Contains(err.Error(), "upstream down") {
		t.Fatalf("plain-text error = %v", err)
	}
	err = adminResponseError(http.StatusConflict, []byte(`{"error":"token_used"}`))
	if !strings.Contains(err.Error(), "token_used") || strings.Contains(err.Error(), "message") {
		t.Fatalf("code-only error = %v", err)
	}
	err = adminResponseError(http.StatusForbidden, []byte(`{"error":"forbidden","message":"nope"}`))
	if !strings.Contains(err.Error(), "forbidden") || !strings.Contains(err.Error(), "nope") {
		t.Fatalf("message error = %v", err)
	}
	if err := writeCompactAdminJSON(io.Discard, []byte(`{"broken"`)); err == nil {
		t.Fatal("malformed admin JSON accepted")
	}
	var compact bytes.Buffer
	if err := writeCompactAdminJSON(&compact, []byte("{\n\t\"a\": 1\n}")); err != nil || compact.String() != "{\"a\":1}\n" {
		t.Fatalf("compact output = %q err=%v", compact.String(), err)
	}
}

// TestAdminCLIRequestConstructionFailures covers the client seam: a server that
// is gone and a malformed request must report a runtime error, not a panic.
func TestAdminCLIRequestConstructionFailures(t *testing.T) {
	client := &adminClient{baseURL: "http://127.0.0.1:1", token: "token", http: &http.Client{Timeout: time.Second}}
	if _, _, err := client.do(context.Background(), http.MethodGet, "/v1/standalone/hosts", nil); err == nil {
		t.Fatal("request to a closed port succeeded")
	}
	if _, _, err := client.do(context.Background(), "BAD METHOD", "/v1/standalone/hosts", nil); err == nil {
		t.Fatal("malformed method accepted")
	}
	if _, _, err := client.do(context.Background(), http.MethodGet, "/v1/standalone/hosts",
		map[string]any{"bad": make(chan int)}); err == nil {
		t.Fatal("unencodable payload accepted")
	}
}

func TestAdminCLIStatusAndBodyFailures(t *testing.T) {
	cases := []struct {
		name    string
		command []string
		key     string
		status  int
		body    string
	}{
		{"enroll status", []string{"enroll-host"}, "POST /v1/standalone/host-enrollment-tokens", http.StatusInternalServerError, `{"error":"internal"}`},
		{"enroll invalid json", []string{"enroll-host"}, "POST /v1/standalone/host-enrollment-tokens", http.StatusOK, `not-json`},
		{"hosts status", []string{"hosts", "list"}, "GET /v1/standalone/hosts", http.StatusInternalServerError, `{"error":"internal"}`},
		{"hosts invalid json", []string{"hosts", "list"}, "GET /v1/standalone/hosts", http.StatusOK, `not-json`},
		{"hosts revoke status", []string{"hosts", "revoke", "host-1"}, "POST /v1/standalone/hosts/host-1/revoke", http.StatusNotFound, `{"error":"not_found"}`},
		{"hosts revoke invalid json", []string{"hosts", "revoke", "host-1"}, "POST /v1/standalone/hosts/host-1/revoke", http.StatusOK, `not-json`},
		{"devices status", []string{"devices", "list"}, "GET /v1/standalone/devices", http.StatusInternalServerError, `{"error":"internal"}`},
		{"devices invalid json", []string{"devices", "list"}, "GET /v1/standalone/devices", http.StatusOK, `not-json`},
		{"devices revoke status", []string{"devices", "revoke", "device-1"}, "DELETE /v1/devices/device-1", http.StatusInternalServerError, `{"error":"internal"}`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newAdminCLIFixture(t)
			setAdminEnv(t, fixture)
			fixture.responses[tc.key] = adminCLIResponse{tc.status, tc.body}
			var stdout, stderr bytes.Buffer
			if code := run(context.Background(), tc.command, &stdout, &stderr); code != 1 {
				t.Fatalf("code = %d stdout=%q stderr=%q", code, stdout.String(), stderr.String())
			}
			if stderr.Len() == 0 {
				t.Fatal("failure produced no diagnostic")
			}
		})
	}
}

func TestAdminCLIClosedServerFailsCleanly(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	fixture.server.Close()
	for _, command := range [][]string{
		{"enroll-host"},
		{"hosts", "list"},
		{"hosts", "revoke", "host-1"},
		{"devices", "list"},
		{"devices", "revoke", "device-1"},
	} {
		var stdout, stderr bytes.Buffer
		code := runAdminCLI(context.Background(), command, nil, &stdout, &stderr)
		if code != 1 || !strings.Contains(stderr.String(), "admin request failed") {
			t.Fatalf("%v code=%d stderr=%q", command, code, stderr.String())
		}
	}
}

func TestAdminCLIStdinRequiresAReader(t *testing.T) {
	t.Setenv(adminURLEnv, "http://127.0.0.1:1")
	t.Setenv(adminTokenEnv, "")
	t.Setenv(adminTokenFallback, "")
	var stdout, stderr bytes.Buffer
	code := runAdminCLI(context.Background(), []string{"enroll-host", "--admin-token-stdin"}, nil, &stdout, &stderr)
	if code != 2 || !strings.Contains(stderr.String(), "stdin") {
		t.Fatalf("code=%d stderr=%q", code, stderr.String())
	}
}

// TestOpenAdminListener proves the second listener is optional and closed
// cleanly, and that an unusable address fails instead of being ignored.
func TestOpenAdminListener(t *testing.T) {
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(http.StatusNoContent) })
	server, listener, err := openAdminListener("", handler)
	if err != nil || server != nil || listener != nil {
		t.Fatalf("empty admin address = %v %v %v", server, listener, err)
	}
	server, listener, err = openAdminListener("127.0.0.1:8081", nil)
	if err != nil || server != nil || listener != nil {
		t.Fatalf("nil admin handler = %v %v %v", server, listener, err)
	}
	server, listener, err = openAdminListener("127.0.0.1:99999", handler)
	if err == nil {
		_ = listener.Close()
		t.Fatal("invalid admin address accepted")
	}
	server, listener, err = openAdminListener("127.0.0.1:0", handler)
	if err != nil || server == nil || listener == nil {
		t.Fatalf("valid admin listener = %v %v %v", server, listener, err)
	}
	if server.ReadHeaderTimeout <= 0 || server.WriteTimeout <= 0 {
		t.Fatalf("admin server has unbounded timeouts: %+v", server)
	}
	served := make(chan error, 1)
	go func() { served <- server.Serve(listener) }()
	time.Sleep(10 * time.Millisecond)
	_ = server.Close()
	if err := <-served; err != nil && !errors.Is(err, http.ErrServerClosed) {
		t.Fatalf("serve admin: %v", err)
	}
}

// TestStandalonePresenceAdapter covers the WebSocket registry adapter used by
// the admin device list.
func TestStandalonePresenceAdapter(t *testing.T) {
	server, err := ws.NewUnbound(ws.Config{}, slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	presence := standalonePresence{server: server}
	if presence.DeviceOnline("unknown-device") {
		t.Fatal("unknown device reported online")
	}
	if presence.IsHostOnline(context.Background(), "unknown-host") {
		t.Fatal("unknown host reported online")
	}
	if kicked := presence.KickHost("unknown-host"); kicked != 0 {
		t.Fatalf("kick count = %d", kicked)
	}
}

// TestStandaloneEnrollmentConfigErrors covers the startup wiring failures around
// the Standalone enrollment plane: an unparsable public URL and an unusable
// admin address must fail startup explicitly.
func TestStandaloneEnrollmentConfigErrors(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	cfg := standaloneServerConfig(t)
	cfg.PublicURL = "relative-origin"
	err := runServerWithStore(context.Background(), cfg, logger, defaultStartupStoreOps())
	if err == nil || !strings.Contains(err.Error(), "standalone enrollment") {
		t.Fatalf("invalid public URL = %v", err)
	}

	cfg = standaloneServerConfig(t)
	cfg.AdminListen = "127.0.0.1:99999"
	err = runServerWithStore(context.Background(), cfg, logger, defaultStartupStoreOps())
	if err == nil || !strings.Contains(err.Error(), "listen admin") {
		t.Fatalf("invalid admin address = %v", err)
	}
}

// TestCheckConfigReportsStandaloneAdminListener keeps the preflight summary
// aligned with the listener the process will open.
func TestCheckConfigReportsStandaloneAdminListener(t *testing.T) {
	path := writeConfig(t, configValues{publicPort: freePort(t), internalPort: freePort(t),
		databaseURL: filepath.Join(t.TempDir(), "access.db")})
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"-config", path, "-check-config"}, &stdout, &stderr); code != 0 {
		t.Fatalf("check-config code = %d stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "admin: listen=127.0.0.1:") ||
		!strings.Contains(stdout.String(), "/v1/standalone/hosts/enroll") {
		t.Fatalf("check-config output = %s", stdout.String())
	}
}

// TestAdminCLIEnvFileAndJSONOutputRoundTrip keeps the env-file parser and the
// one-line JSON contract covered together.
func TestAdminCLIEnvFileAndJSONOutputRoundTrip(t *testing.T) {
	fixture := newAdminCLIFixture(t)
	setAdminEnv(t, fixture)
	path := filepath.Join(t.TempDir(), "admin.env")
	if err := os.WriteFile(path, []byte("WHALEREIN_ACCESS_ADMIN_TOKEN=from-file\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"hosts", "list", "--json", "--env-file", path}, &stdout, &stderr); code != 0 {
		t.Fatalf("code = %d stderr=%s", code, stderr.String())
	}
	var response map[string]any
	if err := json.Unmarshal(stdout.Bytes(), &response); err != nil {
		t.Fatalf("json = %q err=%v", stdout.String(), err)
	}
	// The environment token still wins over the env file.
	if token, _, _, _, _ := fixture.recorded(); token != "admin-env-token" {
		t.Fatalf("token = %q", token)
	}
}

// TestRunRejectsInvalidMetricsListenerBeforeServing covers the startup preflight
// for the optional dedicated metrics listener.
func TestRunRejectsInvalidMetricsListenerBeforeServing(t *testing.T) {
	path := writeConfig(t, configValues{publicPort: freePort(t), internalPort: freePort(t),
		databaseURL: filepath.Join(t.TempDir(), "access.db")})
	t.Setenv("WHALEREIN_INTERNAL_ADDR", "0.0.0.0:9090")
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"-config", path}, &stdout, &stderr); code != 2 {
		t.Fatalf("code = %d stderr=%q", code, stderr.String())
	}
	if !strings.Contains(stderr.String(), "WHALEREIN_INTERNAL_ADDR") {
		t.Fatalf("stderr = %q", stderr.String())
	}
}

// TestOpenMetricsListenerRejectsAnUnusableAddress covers the optional metrics
// listener preflight at the listener seam.
func TestOpenMetricsListenerRejectsAnUnusableAddress(t *testing.T) {
	handler := http.HandlerFunc(func(http.ResponseWriter, *http.Request) {})
	if server, listener, err := openMetricsListener("", handler); err != nil || server != nil || listener != nil {
		t.Fatalf("empty metrics address = %v %v %v", server, listener, err)
	}
	if _, listener, err := openMetricsListener("not-an-address", handler); err == nil {
		_ = listener.Close()
		t.Fatal("invalid metrics address accepted")
	}
}

type failingReader struct{}

func (failingReader) Read([]byte) (int, error) { return 0, errors.New("stdin read error") }

type failingWriter struct{}

func (failingWriter) Write([]byte) (int, error) { return 0, errors.New("stdout write error") }

// TestAdminCLIClientResolutionAndSubcommandEdgeCases exercises the remaining
// usage, JSON output, credential resolution and write-error branches of the
// loopback admin CLI.
func TestAdminCLIClientResolutionAndSubcommandEdgeCases(t *testing.T) {
	t.Run("devices list json output and invalid json", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		setAdminEnv(t, fixture)
		var stdout, stderr bytes.Buffer
		if code := run(context.Background(), []string{"devices", "list", "--json"}, &stdout, &stderr); code != 0 {
			t.Fatalf("code = %d stderr=%s", code, stderr.String())
		}
		var decoded map[string]any
		if err := json.Unmarshal(stdout.Bytes(), &decoded); err != nil {
			t.Fatalf("devices list json = %q err=%v", stdout.String(), err)
		}

		fixture.responses["GET /v1/standalone/devices"] = adminCLIResponse{http.StatusOK, "not-json"}
		stdout.Reset()
		stderr.Reset()
		if code := run(context.Background(), []string{"devices", "list", "--json"}, &stdout, &stderr); code != 1 {
			t.Fatalf("invalid json code = %d stderr=%s", code, stderr.String())
		}
	})

	t.Run("revoke flag and missing credential errors", func(t *testing.T) {
		t.Setenv(adminURLEnv, "http://127.0.0.1:1")
		t.Setenv(adminTokenEnv, "")
		t.Setenv(adminTokenFallback, "")
		for _, command := range [][]string{
			{"hosts", "revoke", "--unknown"},
			{"hosts", "revoke", "host-1"},
			{"devices", "revoke", "--unknown"},
			{"devices", "revoke", "device-1"},
			{"devices", "list"},
			{"hosts", "list"},
		} {
			var stdout, stderr bytes.Buffer
			if code := run(context.Background(), command, &stdout, &stderr); code != 2 {
				t.Fatalf("%v code = %d stderr=%q", command, code, stderr.String())
			}
		}
	})

	t.Run("newAdminClient env-file fallback, bad url and stdin read error", func(t *testing.T) {
		t.Setenv(adminURLEnv, "")
		t.Setenv(adminTokenEnv, "")
		t.Setenv(adminTokenFallback, "")

		// Unreadable env file fails closed.
		if _, err := newAdminClient(adminCLIOptions{envFile: filepath.Join(t.TempDir(), "missing.env")}, nil); err == nil {
			t.Fatal("missing env file accepted")
		}
		// Fallback token in env file with default URL succeeds.
		envPath := filepath.Join(t.TempDir(), "fallback.env")
		if err := os.WriteFile(envPath, []byte("WHALEREIN_ADMIN_TOKEN=fallback-token\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		client, err := newAdminClient(adminCLIOptions{envFile: envPath}, nil)
		if err != nil || client.token != "fallback-token" || client.baseURL != defaultAdminBaseURL {
			t.Fatalf("client = %+v err=%v", client, err)
		}
		// Stdin read error fails closed.
		if _, err := newAdminClient(adminCLIOptions{tokenStdin: true}, failingReader{}); err == nil {
			t.Fatal("failing stdin accepted")
		}
		// Non-http(s) admin URL fails closed.
		t.Setenv(adminURLEnv, "ftp://127.0.0.1:8081")
		t.Setenv(adminTokenEnv, "tok")
		if _, err := newAdminClient(adminCLIOptions{}, nil); err == nil {
			t.Fatal("invalid admin url accepted")
		}
	})

	t.Run("stdout write failures return runtime error", func(t *testing.T) {
		fixture := newAdminCLIFixture(t)
		setAdminEnv(t, fixture)
		for _, command := range [][]string{
			{"enroll-host"},
			{"hosts", "list"},
			{"hosts", "list", "--json"},
			{"hosts", "revoke", "host-1"},
			{"devices", "list"},
			{"devices", "revoke", "device-1"},
		} {
			code, err := runAdminCommand(context.Background(), command, nil, failingWriter{})
			if code != 1 || err == nil {
				t.Fatalf("%v write failure code=%d err=%v", command, code, err)
			}
		}
	})
}
