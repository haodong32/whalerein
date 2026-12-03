package routeproof

import (
	"crypto/ed25519"
	"crypto/rand"
	"strings"
	"testing"
	"time"
)

func TestCanonicalAndVerify(t *testing.T) {
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	noise := make([]byte, 32)
	now := time.UnixMilli(1760000000000).UTC()
	summary := Summary{AuthorityID: "authority", AtUnixMs: now.UnixMilli()}
	canonical := Canonical("svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary)
	if !strings.Contains(canonical, "|9|") || !strings.HasSuffix(canonical, "|1760000000000") {
		t.Fatalf("canonical = %q", canonical)
	}
	signature := ed25519.Sign(private, []byte(canonical))
	if !Verify(public, "svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("valid proof rejected")
	}
	if Verify(public, "svc", "env", "host", "other", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("proof did not bind the node")
	}
	if Verify(nil, "svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("empty key accepted")
	}
	if Verify(public, "svc", "env", "host", "node", "inc", "challenge", 0, noise, now, summary, signature) {
		t.Fatal("zero generation accepted")
	}
}

func TestCanonicalSummaryEscapesDisplayAndAuthorityDelimiters(t *testing.T) {
	summary := Summary{
		AuthorityID: "scope|delimited", DisplayName: "A|B", AgentCount: 2, ConnectedClients: 1, AtUnixMs: 400,
	}
	stamp := time.UnixMilli(401)
	got := Canonical("service", "env", "host", "node", "incarnation", "challenge", 2, make([]byte, 32), stamp, summary)
	const want = "whalerein/v1/host-route|attach|service|env|host|node|incarnation|challenge|2|AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA|401|c2NvcGV8ZGVsaW1pdGVk|QXxC|2|1|400"
	if got != want || !summary.Valid() {
		t.Fatalf("canonical = %q", got)
	}
	summary.DisplayName = "A\nB"
	if summary.Valid() {
		t.Fatal("unbounded display text accepted")
	}
}
