package main

import (
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"
)

var composeEnvReference = regexp.MustCompile(`\$\{([A-Za-z_][A-Za-z0-9_]*)`)

type composeStack struct {
	Services struct {
		Access struct {
			Environment map[string]string `yaml:"environment"`
		} `yaml:"access"`
	} `yaml:"services"`
}

// TestDevComposeForwardsAccessConfigEnvironment proves every ${NAME} reference
// in the tracked Compose Access config is passed into the container by the
// Compose stack, so an operator variable documented for Compose cannot be
// silently ignored.
func TestDevComposeForwardsAccessConfigEnvironment(t *testing.T) {
	root := filepath.Join("..", "..", "..", "..")
	raw, err := os.ReadFile(filepath.Join(root, "deploy", "compose", "access.yaml"))
	if err != nil {
		t.Fatalf("read dev compose config: %v", err)
	}
	stackRaw, err := os.ReadFile(filepath.Join(root, "deploy", "compose", "stack.yaml"))
	if err != nil {
		t.Fatalf("read compose stack: %v", err)
	}
	var stack composeStack
	if err := yaml.Unmarshal(stackRaw, &stack); err != nil {
		t.Fatalf("decode compose stack: %v", err)
	}
	environment := stack.Services.Access.Environment
	if len(environment) == 0 {
		t.Fatal("compose stack has no Access environment")
	}
	references := map[string]bool{}
	for _, match := range composeEnvReference.FindAllStringSubmatch(string(raw), -1) {
		references[match[1]] = true
	}
	if !references["WHALEREIN_CLIENT_REF_KEY"] {
		t.Fatal("deploy/compose/access.yaml does not reference WHALEREIN_CLIENT_REF_KEY")
	}
	for name := range references {
		if _, ok := environment[name]; !ok {
			t.Errorf("deploy/compose/access.yaml references ${%s} but stack.yaml does not forward %s", name, name)
		}
	}
	if forwarded := environment["WHALEREIN_CLIENT_REF_KEY"]; !strings.Contains(forwarded, "${WHALEREIN_CLIENT_REF_KEY") {
		t.Errorf("stack.yaml does not forward WHALEREIN_CLIENT_REF_KEY from the environment: %q", forwarded)
	}
	envRaw, err := os.ReadFile(filepath.Join(root, "deploy", ".env.example"))
	if err != nil {
		t.Fatalf("read deploy env example: %v", err)
	}
	if !regexp.MustCompile(`(?m)^WHALEREIN_CLIENT_REF_KEY=`).Match(envRaw) {
		t.Error("deploy/.env.example does not list WHALEREIN_CLIENT_REF_KEY")
	}
}

func writeDevComposeConfig(t *testing.T) string {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "..", "deploy", "compose", "access.yaml"))
	if err != nil {
		t.Fatalf("read dev compose config: %v", err)
	}
	root := filepath.Join(t.TempDir(), "payloads")
	text := strings.ReplaceAll(string(raw), "/var/lib/whalerein/payloads", root)
	path := filepath.Join(t.TempDir(), "access.yaml")
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatalf("write dev compose config: %v", err)
	}
	return path
}

// TestDevComposeConfigValidatesClientReference proves the Compose Access
// config reads the forwarded WHALEREIN_CLIENT_REF_KEY and rejects a malformed
// key before any listener opens.
func TestDevComposeConfigValidatesClientReference(t *testing.T) {
	cases := []struct {
		name    string
		key     string
		wantOK  bool
		wantErr string
	}{
		{name: "empty key leaves pseudonyms disabled", key: "", wantOK: true},
		{name: "valid 256-bit key is accepted", key: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", wantOK: true},
		{name: "malformed key fails before serving", key: "not-base64!", wantOK: false, wantErr: "client_reference.key"},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			setExampleEnv(t)
			t.Setenv("WHALEREIN_CLIENT_REF_KEY", test.key)
			code, _, stderr := runCheckConfig(t, writeDevComposeConfig(t))
			if test.wantOK {
				if code != 0 {
					t.Fatalf("check-config code=%d stderr=%s", code, stderr)
				}
				return
			}
			if code == 0 {
				t.Fatal("check-config accepted a malformed client reference key")
			}
			if !strings.Contains(stderr, test.wantErr) {
				t.Fatalf("stderr = %q, want %q", stderr, test.wantErr)
			}
		})
	}
}
