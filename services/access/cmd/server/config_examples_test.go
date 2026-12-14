package main

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// setExampleEnv supplies the required environment for the shipped example
// configurations. Values are intentionally distinct so token-collision
// validation does not mask a schema problem.
func setExampleEnv(t *testing.T) {
	t.Helper()
	for name, value := range map[string]string{
		"WHALEREIN_DATABASE_PATH":           filepath.Join(t.TempDir(), "access.db"),
		"WHALEREIN_ADMIN_TOKEN":             "admin-example-token",
		"WHALEREIN_HOST_PROVISIONING_TOKEN": "provisioning-example-token",
		"WHALEREIN_INTERNAL_TOKEN":          "internal-example-token",
		"WHALEREIN_CLIENT_REF_KEY":          "",
		"WHALEREIN_STORAGE_BACKEND":         "access-http",
	} {
		t.Setenv(name, value)
	}
}

func runCheckConfig(t *testing.T, path string) (int, string, string) {
	t.Helper()
	var stdout, stderr bytes.Buffer
	code := run(context.Background(), []string{"-config", path, "-check-config"}, &stdout, &stderr)
	return code, stdout.String(), stderr.String()
}

// TestExampleConfigValidates proves the shipped example keeps parsing against
// the real schema, so the documented copy-and-run path cannot drift again.
func TestExampleConfigValidates(t *testing.T) {
	setExampleEnv(t)
	code, _, stderr := runCheckConfig(t, "../../config.example.yaml")
	if code != 0 {
		t.Fatalf("config.example.yaml rejected: code=%d stderr=%s", code, stderr)
	}
}

// TestDevComposeConfigValidates proves the development Compose configuration
// parses; storage is enabled there, so the payload root is redirected to a
// temporary directory before validation.
func TestDevComposeConfigValidates(t *testing.T) {
	setExampleEnv(t)
	raw, err := os.ReadFile("../../../../deploy/compose/access.yaml")
	if err != nil {
		t.Fatalf("read dev config: %v", err)
	}
	root := filepath.Join(t.TempDir(), "payloads")
	text := strings.ReplaceAll(string(raw), "/var/lib/whalerein/payloads", root)
	path := filepath.Join(t.TempDir(), "access.yaml")
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatalf("write dev config: %v", err)
	}
	code, _, stderr := runCheckConfig(t, path)
	if code != 0 {
		t.Fatalf("deploy/compose/access.yaml rejected: code=%d stderr=%s", code, stderr)
	}
}
