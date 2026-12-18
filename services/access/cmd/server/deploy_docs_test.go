package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"
)

type deployStackConfig struct {
	Services struct {
		Access struct {
			Ports []string `yaml:"ports"`
		} `yaml:"access"`
	} `yaml:"services"`
}

type deployAccessConfig struct {
	Listen    string `yaml:"listen"`
	PublicURL string `yaml:"public_url"`
	WS        struct {
		PublicURL string `yaml:"public_url"`
		Listen    string `yaml:"listen"`
		TLSCert   string `yaml:"tls_cert"`
		TLSKey    string `yaml:"tls_key"`
	} `yaml:"ws"`
}

func deployFile(t *testing.T, name string) string {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "..", name))
	if err != nil {
		t.Fatalf("read %s: %v", name, err)
	}
	return string(raw)
}

func markdownSection(t *testing.T, document, heading string) string {
	t.Helper()
	start := strings.Index(document, heading)
	if start < 0 {
		t.Fatalf("document has no %q section", heading)
	}
	rest := document[start+len(heading):]
	if end := strings.Index(rest, "\n## "); end >= 0 {
		rest = rest[:end]
	}
	return rest
}

// TestComposeStackAndAccessConfigArePlaintextLoopback pins the shape the public
// quickstart documents: the Compose stack publishes Access on loopback only and
// serves plaintext HTTP and /v1/ws without a dedicated ws listener.
func TestComposeStackAndAccessConfigArePlaintextLoopback(t *testing.T) {
	root := filepath.Join("..", "..", "..", "..")
	stackRaw, err := os.ReadFile(filepath.Join(root, "deploy", "compose", "stack.yaml"))
	if err != nil {
		t.Fatalf("read deploy/compose/stack.yaml: %v", err)
	}
	var stack deployStackConfig
	if err := yaml.Unmarshal(stackRaw, &stack); err != nil {
		t.Fatalf("decode deploy/compose/stack.yaml: %v", err)
	}
	wantPort := "127.0.0.1:8080:8080"
	if ports := stack.Services.Access.Ports; len(ports) != 1 || ports[0] != wantPort {
		t.Fatalf("deploy/compose/stack.yaml publishes %v, want only loopback %s", ports, wantPort)
	}

	accessRaw, err := os.ReadFile(filepath.Join(root, "deploy", "compose", "access.yaml"))
	if err != nil {
		t.Fatalf("read deploy/compose/access.yaml: %v", err)
	}
	var access deployAccessConfig
	if err := yaml.Unmarshal(accessRaw, &access); err != nil {
		t.Fatalf("decode deploy/compose/access.yaml: %v", err)
	}
	if access.Listen != "0.0.0.0:8080" {
		t.Errorf("Access listen = %q, want the container listener 0.0.0.0:8080", access.Listen)
	}
	if access.PublicURL != "http://127.0.0.1:8080" {
		t.Errorf("Access public_url = %q, want plaintext http://127.0.0.1:8080", access.PublicURL)
	}
	if access.WS.PublicURL != "ws://127.0.0.1:8080/v1/ws" {
		t.Errorf("Access ws.public_url = %q, want ws://127.0.0.1:8080/v1/ws", access.WS.PublicURL)
	}
	if access.WS.Listen != "" || access.WS.TLSCert != "" || access.WS.TLSKey != "" {
		t.Errorf("Access config unexpectedly separates or terminates WebSocket TLS: %+v", access.WS)
	}
}

// TestReadmeQuickstartMatchesComposeStack keeps the public quickstart and the
// security notes aligned with the shipped Compose ports and Access schema.
func TestReadmeQuickstartMatchesComposeStack(t *testing.T) {
	readme := deployFile(t, "README.md")
	quickstart := markdownSection(t, readme, "## Quickstart (self-hosted)")
	for _, want := range []string{
		"docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build",
		"curl -sS http://127.0.0.1:8080/readyz",
		"mode 0600",
	} {
		if !strings.Contains(quickstart, want) {
			t.Errorf("README quickstart is missing %q", want)
		}
	}
	if strings.Contains(quickstart, "serving HTTPS") {
		t.Error("README quickstart still describes the loopback Compose stack as HTTPS")
	}

	security := markdownSection(t, readme, "## Security notes")
	for _, want := range []string{
		"TLS is mandatory for public HTTPS and WebSocket",
		"plaintext HTTP and `/v1/ws`",
		"ws.tls_cert",
		"mkcert",
	} {
		if !strings.Contains(security, want) {
			t.Errorf("README security notes are missing %q", want)
		}
	}
	for _, retired := range []string{"bind = 0", ".data/certs"} {
		if strings.Contains(readme, retired) {
			t.Errorf("README still advertises retired setting %q", retired)
		}
	}
}

// TestDeployDocsMatchPlaintextComposeStack checks the deployment guide describes
// the same loopback endpoints and secret-file handling as the Compose stack.
func TestDeployDocsMatchPlaintextComposeStack(t *testing.T) {
	deployReadme := deployFile(t, "deploy/README.md")
	for _, want := range []string{
		"Access HTTP      http://127.0.0.1:8080",
		"Access WebSocket ws://127.0.0.1:8080/v1/ws",
		"chmod 600 deploy/.env",
	} {
		if !strings.Contains(deployReadme, want) {
			t.Errorf("deploy/README.md is missing %q", want)
		}
	}
	if strings.Contains(deployReadme, "serves the HTTPS API") {
		t.Error("deploy/README.md still describes the Compose stack as serving HTTPS directly")
	}

	operations := deployFile(t, "docs/deploy.md")
	if !strings.Contains(operations, "there is no separate plaintext `ws.listen`") {
		t.Error("docs/deploy.md no longer records that Compose serves /v1/ws on the public listener")
	}
}

// TestPublicDeployDocsOmitRetiredSettings prevents the retired internal token,
// bind switch and generated dev-certificate directory from returning to the
// public quickstart surfaces.
func TestPublicDeployDocsOmitRetiredSettings(t *testing.T) {
	for _, name := range []string{"README.md", "deploy/README.md", "docs/deploy.md", "deploy/.env.example"} {
		document := deployFile(t, name)
		for _, retired := range []string{
			"bind = 0",
			"WHALEREIN_INTERNAL_TOKEN",
			"internal token",
			".data/certs",
		} {
			if strings.Contains(document, retired) {
				t.Errorf("%s still mentions retired %q", name, retired)
			}
		}
	}
}
