// Admin CLI for the Standalone management plane.
//
// The server invocation (no subcommand) keeps its existing flag surface. These
// subcommands talk to the loopback admin listener over HTTP with the existing
// admin bearer token; there is deliberately no plaintext --admin-token flag, so
// the token cannot leak through shell history or a process listing.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"
)

const (
	// Environment names for the admin CLI. The URL defaults to the documented
	// loopback admin listener; the token falls back to the older name so an
	// existing deployment environment keeps working.
	adminURLEnv         = "WHALEREIN_ACCESS_ADMIN_URL"
	adminTokenEnv       = "WHALEREIN_ACCESS_ADMIN_TOKEN"
	adminTokenFallback  = "WHALEREIN_ADMIN_TOKEN"
	defaultAdminBaseURL = "http://127.0.0.1:8081"
	adminCLITimeout     = 30 * time.Second
)

// isAdminSubcommand reports whether args begins with one of the admin CLI
// subcommands. Anything else keeps the server flag parsing behavior, so a
// mistyped positional argument is still an error.
func isAdminSubcommand(args []string) bool {
	if len(args) == 0 {
		return false
	}
	switch args[0] {
	case "enroll-host", "hosts", "devices":
		return true
	default:
		return false
	}
}

// runAdminCLI dispatches one admin subcommand. stdin is only read when
// --admin-token-stdin is selected.
func runAdminCLI(ctx context.Context, args []string, stdin io.Reader, stdout, stderr io.Writer) int {
	code, err := runAdminCommand(ctx, args, stdin, stdout)
	if err != nil {
		fmt.Fprintf(stderr, "access: %v\n", err)
	}
	return code
}

// adminCLIOptions are the credential flags shared by every subcommand.
type adminCLIOptions struct {
	envFile    string
	tokenStdin bool
}

// registerAdminCredentialFlags installs the credential flags on one subcommand.
func registerAdminCredentialFlags(fs *flag.FlagSet, opts *adminCLIOptions) {
	fs.StringVar(&opts.envFile, "env-file", "", "read the admin URL/token from this KEY=VALUE file")
	fs.BoolVar(&opts.tokenStdin, "admin-token-stdin", false, "read the admin token from stdin")
}

func runAdminCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	switch args[0] {
	case "enroll-host":
		return runEnrollHostCommand(ctx, args[1:], stdin, stdout)
	case "hosts":
		return runHostsCommand(ctx, args[1:], stdin, stdout)
	case "devices":
		return runDevicesCommand(ctx, args[1:], stdin, stdout)
	default:
		return 2, fmt.Errorf("unknown subcommand %q", args[0])
	}
}

// runEnrollHostCommand mints one enrollment token and prints its URI. The
// default output is exactly one line so a script can capture it verbatim.
func runEnrollHostCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	fs := flag.NewFlagSet("whalerein-access enroll-host", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var opts adminCLIOptions
	registerAdminCredentialFlags(fs, &opts)
	uses := fs.Int("uses", 0, "maximum Hosts that may redeem this token (default 1, cap 20)")
	ttl := fs.Duration("ttl", 0, "token lifetime (default 10m, cap 24h)")
	asJSON := fs.Bool("json", false, "print the full JSON response")
	if err := fs.Parse(args); err != nil {
		return 2, err
	}
	if fs.NArg() != 0 {
		return 2, fmt.Errorf("enroll-host takes no positional arguments: %v", fs.Args())
	}
	client, err := newAdminClient(opts, stdin)
	if err != nil {
		return 2, err
	}
	request := map[string]any{}
	if *uses != 0 {
		request["maxUses"] = *uses
	}
	if *ttl != 0 {
		if *ttl < time.Second {
			return 2, errors.New("--ttl must be at least 1s")
		}
		request["ttlSeconds"] = int(ttl.Seconds())
	}
	status, body, err := client.do(ctx, http.MethodPost, "/v1/standalone/host-enrollment-tokens", request)
	if err != nil {
		return 1, err
	}
	if status != http.StatusOK {
		return 1, adminResponseError(status, body)
	}
	var token struct {
		EnrollURI string `json:"enrollUri"`
	}
	if err := json.Unmarshal(body, &token); err != nil || token.EnrollURI == "" {
		return 1, errors.New("admin server returned an invalid enrollment response")
	}
	if *asJSON {
		err = writeCompactAdminJSON(stdout, body)
	} else {
		_, err = fmt.Fprintln(stdout, token.EnrollURI)
	}
	if err != nil {
		return 1, err
	}
	return 0, nil
}

// runHostsCommand implements `hosts list` and `hosts revoke <host-id>`.
func runHostsCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	if len(args) == 0 {
		return 2, errors.New("usage: whalerein-access hosts list|revoke")
	}
	switch args[0] {
	case "list":
		return runHostsListCommand(ctx, args[1:], stdin, stdout)
	case "revoke":
		return runHostsRevokeCommand(ctx, args[1:], stdin, stdout)
	default:
		return 2, fmt.Errorf("unknown hosts subcommand %q", args[0])
	}
}

func runHostsListCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	fs := flag.NewFlagSet("whalerein-access hosts list", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var opts adminCLIOptions
	registerAdminCredentialFlags(fs, &opts)
	asJSON := fs.Bool("json", false, "print the full JSON response")
	if err := fs.Parse(args); err != nil {
		return 2, err
	}
	if fs.NArg() != 0 {
		return 2, fmt.Errorf("hosts list takes no positional arguments: %v", fs.Args())
	}
	client, err := newAdminClient(opts, stdin)
	if err != nil {
		return 2, err
	}
	status, body, err := client.do(ctx, http.MethodGet, "/v1/standalone/hosts", nil)
	if err != nil {
		return 1, err
	}
	if status != http.StatusOK {
		return 1, adminResponseError(status, body)
	}
	if *asJSON {
		if err := writeCompactAdminJSON(stdout, body); err != nil {
			return 1, err
		}
		return 0, nil
	}
	var response struct {
		Hosts []struct {
			HostID           string `json:"hostId"`
			DisplayName      string `json:"displayName"`
			Fingerprint      string `json:"fingerprint"`
			Online           bool   `json:"online"`
			DeviceCount      int    `json:"deviceCount"`
			DisabledAtUnixMs *int64 `json:"disabledAtUnixMs"`
		} `json:"hosts"`
	}
	if err := json.Unmarshal(body, &response); err != nil {
		return 1, errors.New("admin server returned an invalid host list")
	}
	for _, host := range response.Hosts {
		state := "active"
		if host.DisabledAtUnixMs != nil {
			state = "disabled"
		}
		if _, err := fmt.Fprintf(stdout, "%s\t%s\t%s\tonline=%t\tdevices=%d\t%s\n",
			host.HostID, state, host.DisplayName, host.Online, host.DeviceCount, host.Fingerprint); err != nil {
			return 1, err
		}
	}
	return 0, nil
}

func runHostsRevokeCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	fs := flag.NewFlagSet("whalerein-access hosts revoke", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var opts adminCLIOptions
	registerAdminCredentialFlags(fs, &opts)
	if err := fs.Parse(args); err != nil {
		return 2, err
	}
	if fs.NArg() != 1 {
		return 2, errors.New("usage: whalerein-access hosts revoke <host-id>")
	}
	hostID := fs.Arg(0)
	client, err := newAdminClient(opts, stdin)
	if err != nil {
		return 2, err
	}
	status, body, err := client.do(ctx, http.MethodPost,
		"/v1/standalone/hosts/"+url.PathEscape(hostID)+"/revoke", map[string]any{})
	if err != nil {
		return 1, err
	}
	if status != http.StatusOK {
		return 1, adminResponseError(status, body)
	}
	var response struct {
		HostID           string `json:"hostId"`
		DisabledAtUnixMs int64  `json:"disabledAtUnixMs"`
	}
	if err := json.Unmarshal(body, &response); err != nil {
		return 1, errors.New("admin server returned an invalid revoke response")
	}
	if _, err := fmt.Fprintf(stdout, "%s\tdisabled_at_unix_ms=%d\n", response.HostID, response.DisabledAtUnixMs); err != nil {
		return 1, err
	}
	return 0, nil
}

// runDevicesCommand implements `devices list` and `devices revoke <device-id>`.
func runDevicesCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	if len(args) == 0 {
		return 2, errors.New("usage: whalerein-access devices list|revoke")
	}
	switch args[0] {
	case "list":
		return runDevicesListCommand(ctx, args[1:], stdin, stdout)
	case "revoke":
		return runDevicesRevokeCommand(ctx, args[1:], stdin, stdout)
	default:
		return 2, fmt.Errorf("unknown devices subcommand %q", args[0])
	}
}

func runDevicesListCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	fs := flag.NewFlagSet("whalerein-access devices list", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var opts adminCLIOptions
	registerAdminCredentialFlags(fs, &opts)
	hostID := fs.String("host", "", "only list devices paired to this Host")
	asJSON := fs.Bool("json", false, "print the full JSON response")
	if err := fs.Parse(args); err != nil {
		return 2, err
	}
	if fs.NArg() != 0 {
		return 2, fmt.Errorf("devices list takes no positional arguments: %v", fs.Args())
	}
	path := "/v1/standalone/devices"
	if strings.TrimSpace(*hostID) != "" {
		path += "?hostId=" + url.QueryEscape(*hostID)
	}
	client, err := newAdminClient(opts, stdin)
	if err != nil {
		return 2, err
	}
	status, body, err := client.do(ctx, http.MethodGet, path, nil)
	if err != nil {
		return 1, err
	}
	if status != http.StatusOK {
		return 1, adminResponseError(status, body)
	}
	if *asJSON {
		if err := writeCompactAdminJSON(stdout, body); err != nil {
			return 1, err
		}
		return 0, nil
	}
	var response struct {
		Devices []struct {
			DeviceID string `json:"deviceId"`
			HostID   string `json:"hostId"`
			Revoked  bool   `json:"revoked"`
			Online   bool   `json:"online"`
		} `json:"devices"`
	}
	if err := json.Unmarshal(body, &response); err != nil {
		return 1, errors.New("admin server returned an invalid device list")
	}
	for _, device := range response.Devices {
		if _, err := fmt.Fprintf(stdout, "%s\t%s\trevoked=%t\tonline=%t\n",
			device.DeviceID, device.HostID, device.Revoked, device.Online); err != nil {
			return 1, err
		}
	}
	return 0, nil
}

func runDevicesRevokeCommand(ctx context.Context, args []string, stdin io.Reader, stdout io.Writer) (int, error) {
	fs := flag.NewFlagSet("whalerein-access devices revoke", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var opts adminCLIOptions
	registerAdminCredentialFlags(fs, &opts)
	if err := fs.Parse(args); err != nil {
		return 2, err
	}
	if fs.NArg() != 1 {
		return 2, errors.New("usage: whalerein-access devices revoke <device-id>")
	}
	deviceID := fs.Arg(0)
	client, err := newAdminClient(opts, stdin)
	if err != nil {
		return 2, err
	}
	status, body, err := client.do(ctx, http.MethodDelete,
		"/v1/devices/"+url.PathEscape(deviceID), nil)
	if err != nil {
		return 1, err
	}
	if status != http.StatusNoContent {
		return 1, adminResponseError(status, body)
	}
	if _, err := fmt.Fprintf(stdout, "%s\tdevice_revoked\n", deviceID); err != nil {
		return 1, err
	}
	return 0, nil
}

// writeCompactAdminJSON prints one JSON document on exactly one line, so a
// script can capture the admin response verbatim.
func writeCompactAdminJSON(w io.Writer, body []byte) error {
	var compact bytes.Buffer
	if err := json.Compact(&compact, body); err != nil {
		return errors.New("admin server returned invalid JSON")
	}
	_, err := fmt.Fprintln(w, compact.String())
	return err
}

// adminClient is the loopback admin HTTP client.
type adminClient struct {
	baseURL string
	token   string
	http    *http.Client
}

// newAdminClient resolves the admin credential order (environment, then
// --env-file, then --admin-token-stdin) and validates the base URL.
func newAdminClient(opts adminCLIOptions, stdin io.Reader) (*adminClient, error) {
	baseURL := strings.TrimSpace(os.Getenv(adminURLEnv))
	token := adminTokenFromEnvironment()
	if opts.envFile != "" {
		values, err := readAdminEnvFile(opts.envFile)
		if err != nil {
			return nil, err
		}
		if baseURL == "" {
			baseURL = values[adminURLEnv]
		}
		if token == "" {
			token = values[adminTokenEnv]
			if token == "" {
				token = values[adminTokenFallback]
			}
		}
	}
	if token == "" && opts.tokenStdin {
		if stdin == nil {
			return nil, errors.New("--admin-token-stdin needs readable stdin")
		}
		raw, err := io.ReadAll(io.LimitReader(stdin, 1<<20))
		if err != nil {
			return nil, fmt.Errorf("read admin token from stdin: %w", err)
		}
		token = strings.TrimSpace(string(raw))
	}
	if token == "" {
		return nil, fmt.Errorf("admin token is required: set %s (or %s), pass --env-file, or use --admin-token-stdin",
			adminTokenEnv, adminTokenFallback)
	}
	if baseURL == "" {
		baseURL = defaultAdminBaseURL
	}
	parsed, err := url.Parse(baseURL)
	if err != nil || parsed.Host == "" || (parsed.Scheme != "http" && parsed.Scheme != "https") {
		return nil, fmt.Errorf("%s must be an absolute http(s) URL", adminURLEnv)
	}
	return &adminClient{
		baseURL: strings.TrimRight(baseURL, "/"),
		token:   token,
		http:    &http.Client{Timeout: adminCLITimeout},
	}, nil
}

// adminTokenFromEnvironment returns the environment-provided admin token.
func adminTokenFromEnvironment() string {
	if token := strings.TrimSpace(os.Getenv(adminTokenEnv)); token != "" {
		return token
	}
	return strings.TrimSpace(os.Getenv(adminTokenFallback))
}

// readAdminEnvFile parses a small KEY=VALUE file. Blank lines, comments and an
// optional `export ` prefix are ignored; values are taken verbatim.
func readAdminEnvFile(path string) (map[string]string, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read env file: %w", err)
	}
	values := make(map[string]string)
	for _, line := range strings.Split(string(raw), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		line = strings.TrimPrefix(line, "export ")
		key, value, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		key = strings.TrimSpace(key)
		value = strings.TrimSpace(value)
		if len(value) >= 2 && (value[0] == '"' && value[len(value)-1] == '"' ||
			value[0] == '\'' && value[len(value)-1] == '\'') {
			value = value[1 : len(value)-1]
		}
		values[key] = value
	}
	return values, nil
}

// do performs one admin request and returns the status and body. The token is
// sent only in the Authorization header and never echoed in errors.
func (c *adminClient) do(ctx context.Context, method, path string, payload any) (int, []byte, error) {
	var body io.Reader
	if payload != nil {
		raw, err := json.Marshal(payload)
		if err != nil {
			return 0, nil, fmt.Errorf("encode admin request: %w", err)
		}
		body = bytes.NewReader(raw)
	}
	request, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, body)
	if err != nil {
		return 0, nil, fmt.Errorf("build admin request: %w", err)
	}
	request.Header.Set("Authorization", "Bearer "+c.token)
	if payload != nil {
		request.Header.Set("Content-Type", "application/json")
	}
	response, err := c.http.Do(request)
	if err != nil {
		return 0, nil, fmt.Errorf("admin request failed: %w", err)
	}
	defer func() { _ = response.Body.Close() }()
	raw, err := io.ReadAll(io.LimitReader(response.Body, 4<<20))
	if err != nil {
		return 0, nil, fmt.Errorf("read admin response: %w", err)
	}
	return response.StatusCode, raw, nil
}

// adminResponseError renders a non-success admin response without echoing
// secrets. The server body only carries a stable code and a fixed message.
func adminResponseError(status int, body []byte) error {
	var payload struct {
		Error   string `json:"error"`
		Message string `json:"message"`
	}
	if err := json.Unmarshal(body, &payload); err == nil && payload.Error != "" {
		if payload.Message != "" {
			return fmt.Errorf("admin request failed: status=%s error=%s message=%s",
				statusText(status), payload.Error, payload.Message)
		}
		return fmt.Errorf("admin request failed: status=%s error=%s", statusText(status), payload.Error)
	}
	return fmt.Errorf("admin request failed: status=%s", statusText(status))
}

// statusText renders the status code with its standard name.
func statusText(status int) string {
	return strconv.Itoa(status) + " " + http.StatusText(status)
}
